//! Gemini Live API client for `gemini-3.5-transcribe-live`, using push-to-talk activity signals.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::{SinkExt as _, StreamExt as _};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use crate::audio::Chunk;
use crate::keys::ApiKey;

const URL: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
const MODEL: &str = "models/gemini-3.5-transcribe-live";

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("can't reach Gemini: {0}")]
    Network(#[from] tungstenite::Error),
    #[error("Gemini refused the connection: {0}")]
    Refused(String),
    #[error("Gemini ended the session: {0}")]
    Closed(String),
    #[error("unexpected reply from Gemini: {0}")]
    Protocol(#[from] serde_json::Error),
}

pub struct Request {
    pub key: ApiKey,
    pub smart: bool,
    pub language: Option<String>,
    pub vocabulary: Vec<String>,
}

/// The audio that was sent is returned even on failure, so it can be retried.
pub struct Outcome {
    pub audio: Vec<u8>,
    pub result: Result<String, Error>,
}

/// Streams `audio` until its sender is dropped and returns the transcript.
/// `on_interim` receives the live, not-yet-final text.
pub async fn transcribe(
    request: Request,
    mut audio: UnboundedReceiver<Chunk>,
    on_interim: impl Fn(String),
) -> Outcome {
    let mut sent = Vec::new();
    let result = run(&request, &mut audio, &mut sent, &on_interim).await;
    Outcome {
        audio: sent,
        result,
    }
}

async fn run(
    request: &Request,
    audio: &mut UnboundedReceiver<Chunk>,
    sent: &mut Vec<u8>,
    on_interim: &impl Fn(String),
) -> Result<String, Error> {
    let url = format!("{URL}?key={}", request.key.expose());
    let (mut socket, _) = connect_async(url).await.map_err(|err| match err {
        tungstenite::Error::Http(response) => Error::Refused(
            response
                .body()
                .as_deref()
                .map(String::from_utf8_lossy)
                .map_or_else(|| response.status().to_string(), Into::into),
        ),
        err => err.into(),
    })?;

    send(&mut socket, &setup(request)).await?;
    while receive(&mut socket).await?.setup_complete.is_none() {}
    send(
        &mut socket,
        &json!({ "realtimeInput": { "activityStart": {} } }),
    )
    .await?;

    let mut transcript = Transcript::new(request.smart);
    loop {
        tokio::select! {
            chunk = audio.recv() => match chunk {
                Some(chunk) => {
                    let data = BASE64.encode(&chunk);
                    sent.extend(chunk);
                    send(&mut socket, &json!({
                        "realtimeInput": { "audio": { "data": data, "mimeType": "audio/pcm;rate=16000" } }
                    })).await?;
                }
                None => break,
            },
            message = receive(&mut socket) => {
                transcript.apply(message?, on_interim);
            }
        }
    }

    send(
        &mut socket,
        &json!({ "realtimeInput": { "activityEnd": {} } }),
    )
    .await?;
    while !transcript.apply(receive(&mut socket).await?, on_interim) {}
    socket.close(None).await.ok();
    Ok(transcript.into_text())
}

fn setup(request: &Request) -> Value {
    json!({
        "setup": {
            "model": MODEL,
            "generationConfig": { "responseModalities": ["TEXT"] },
            "realtimeInputConfig": { "automaticActivityDetection": { "disabled": true } },
            "inputAudioTranscription": {
                "mode": if request.smart { "SMART" } else { "VERBATIM" },
                "languageCodes": request.language.as_slice(),
                "customVocabulary": request.vocabulary,
            },
        }
    })
}

async fn send(socket: &mut Socket, message: &Value) -> Result<(), Error> {
    socket.send(Message::text(message.to_string())).await?;
    Ok(())
}

async fn receive(socket: &mut Socket) -> Result<ServerMessage, Error> {
    loop {
        let message = socket
            .next()
            .await
            .ok_or_else(|| Error::Closed("connection dropped".into()))??;
        match message {
            Message::Text(text) => {
                return Ok(serde_json::from_str(&text)?);
            }
            Message::Binary(bytes) => {
                return Ok(serde_json::from_slice(&bytes)?);
            }
            Message::Close(frame) => {
                return Err(Error::Closed(frame.map_or_else(
                    || "no reason given".into(),
                    |f| f.reason.to_string(),
                )));
            }
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerMessage {
    setup_complete: Option<IgnoredAny>,
    server_content: Option<ServerContent>,
    voice_activity: Option<VoiceActivity>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServerContent {
    input_transcription: Option<Transcription>,
    interim_input_transcription: Option<Transcription>,
}

#[derive(Debug, Deserialize)]
struct Transcription {
    #[serde(default)]
    text: String,
}

#[derive(Debug, Deserialize)]
struct VoiceActivity {
    #[serde(rename = "type")]
    kind: ActivityKind,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ActivityKind {
    ActivityEnd,
    #[serde(other)]
    Other,
}

struct Transcript {
    /// SMART mode sends the whole transcript so far each time; VERBATIM sends segments.
    cumulative: bool,
    text: String,
    /// SMART mode answers silence with chatbot-style text that never shows up as an interim
    /// transcript, so the final text only counts once speech was heard.
    heard: bool,
}

impl Transcript {
    fn new(cumulative: bool) -> Self {
        Self {
            cumulative,
            text: String::new(),
            heard: false,
        }
    }

    /// Applies a server message and returns whether it ended the turn. The transcribe model never
    /// sends `turnComplete`; it acknowledges `activityEnd` last, after the final transcript.
    fn apply(&mut self, message: ServerMessage, on_interim: &impl Fn(String)) -> bool {
        if let Some(content) = message.server_content {
            if let Some(interim) = content.interim_input_transcription {
                self.heard |= !interim.text.trim().is_empty();
                on_interim(interim.text);
            }
            if let Some(segment) = content.input_transcription {
                if self.cumulative {
                    self.text = segment.text;
                } else {
                    self.text.push_str(&segment.text);
                }
            }
        }
        message
            .voice_activity
            .is_some_and(|activity| activity.kind == ActivityKind::ActivityEnd)
    }

    fn into_text(self) -> String {
        if self.heard { self.text } else { String::new() }
    }
}

#[cfg(test)]
mod tests {
    use super::{ServerMessage, Transcript};

    const INTERIM: &str = r#"{"serverContent":{"interimInputTranscription":{"text":"Hel"}}}"#;
    const END: &str =
        r#"{"serverContent":{},"voiceActivity":{"type":"ACTIVITY_END","audioOffset":"1s"}}"#;

    fn apply(transcript: &mut Transcript, json: &str) -> bool {
        let message: ServerMessage = serde_json::from_str(json).expect("valid test message");
        transcript.apply(message, &|_| {})
    }

    fn final_text(text: &str) -> String {
        format!(r#"{{"serverContent":{{"inputTranscription":{{"text":"{text}"}}}}}}"#)
    }

    #[test]
    fn smart_mode_replaces_text() {
        let mut t = Transcript::new(true);
        apply(&mut t, INTERIM);
        apply(&mut t, &final_text("Hello"));
        apply(&mut t, &final_text("Hello, world."));
        assert_eq!(t.into_text(), "Hello, world.");
    }

    #[test]
    fn verbatim_mode_appends_segments() {
        let mut t = Transcript::new(false);
        apply(&mut t, INTERIM);
        apply(&mut t, &final_text("hello "));
        apply(&mut t, &final_text("world"));
        assert_eq!(t.into_text(), "hello world");
    }

    #[test]
    fn cleared_smart_text_becomes_empty() {
        let mut t = Transcript::new(true);
        apply(&mut t, INTERIM);
        apply(&mut t, &final_text("scratch"));
        apply(&mut t, r#"{"serverContent":{"inputTranscription":{}}}"#);
        assert_eq!(t.into_text(), "");
    }

    #[test]
    fn reply_to_silence_is_dropped() {
        let mut t = Transcript::new(true);
        apply(&mut t, &final_text("I'm ready to help!"));
        assert_eq!(t.into_text(), "");
    }

    #[test]
    fn activity_end_ends_the_turn() {
        let mut t = Transcript::new(true);
        assert!(!apply(&mut t, r#"{"setupComplete":{}}"#));
        assert!(!apply(
            &mut t,
            r#"{"serverContent":{},"voiceActivity":{"type":"ACTIVITY_START","audioOffset":"0s"}}"#
        ));
        assert!(!apply(
            &mut t,
            r#"{"serverContent":{"generationComplete":true}}"#
        ));
        assert!(apply(&mut t, END));
    }
}
