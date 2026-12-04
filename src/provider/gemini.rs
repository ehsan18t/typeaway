//! Gemini: the Live API for text while you speak (push-to-talk activity signals), and
//! `generateContent` for transcribing the whole recording once you stop.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::future::BoxFuture;
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use super::{Model, OnInterim, Provider, Request};
use crate::audio::{self, Chunk};

const LIVE_MODEL: &str = "gemini-3.5-transcribe-live";

/// The first is the default: it transcribes the whole recording once the user stops. A 7 s clip
/// took about 5 s with Transcribe and 4 s with Flash-Lite, but 45-50 s with the Flash models even
/// at their lowest thinking level (free tier, 2026-12-04), hence their labels.
static MODELS: &[Model] = &[
    model("gemini-3.5-transcribe", "Gemini 3.5 Transcribe", false),
    model("gemini-3.5-flash-lite", "Gemini 3.5 Flash-Lite", false),
    model("gemini-3.6-flash", "Gemini 3.6 Flash (slow)", false),
    model("gemini-3.8-flash", "Gemini 3.8 Flash (slow)", false),
    model(
        LIVE_MODEL,
        "Gemini 3.5 Transcribe Live (text as you speak)",
        true,
    ),
];

const fn model(id: &'static str, name: &'static str, live: bool) -> Model {
    Model { id, name, live }
}
/// The dedicated transcription model; other non-live models are general and get a prompt.
const TRANSCRIBE_MODEL: &str = "gemini-3.5-transcribe";

const REST_URL: &str = "https://generativelanguage.googleapis.com/v1beta/models";
const URL: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";

pub struct Gemini;

impl Provider for Gemini {
    fn id(&self) -> &'static str {
        "gemini"
    }

    fn name(&self) -> &'static str {
        "Google Gemini"
    }

    fn key_hint(&self) -> &'static str {
        "Create one at aistudio.google.com."
    }

    fn models(&self) -> &'static [Model] {
        MODELS
    }

    fn transcribe(
        &self,
        request: Request,
        audio: UnboundedReceiver<Chunk>,
        on_interim: OnInterim,
    ) -> BoxFuture<'static, Result<String, super::Error>> {
        async move {
            Ok(if request.model == LIVE_MODEL {
                run(&request, audio, &on_interim).await?
            } else {
                batch(&request, audio).await?
            })
        }
        .boxed()
    }
}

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
    #[error("can't reach Gemini: {0}")]
    Http(#[from] reqwest::Error),
}

async fn run(
    request: &Request,
    mut audio: UnboundedReceiver<Chunk>,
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

/// Sends the whole recording once the user stops talking.
async fn batch(request: &Request, mut audio: UnboundedReceiver<Chunk>) -> Result<String, Error> {
    let mut pcm = Vec::new();
    while let Some(chunk) = audio.recv().await {
        pcm.extend_from_slice(&chunk);
    }
    if pcm.is_empty() {
        return Ok(String::new());
    }
    let response = reqwest::Client::new()
        .post(format!("{REST_URL}/{}:generateContent", request.model))
        .header("x-goog-api-key", request.key.expose())
        .json(&batch_body(request, &pcm))
        .send()
        .await?;
    let status = response.status();
    let body = response.bytes().await?;
    if !status.is_success() {
        let message = serde_json::from_slice::<ErrorReply>(&body)
            .map_or_else(|_| status.to_string(), |reply| reply.error.message);
        return Err(Error::Refused(message));
    }
    Ok(serde_json::from_slice::<GenerateReply>(&body)?.into_text())
}

fn batch_body(request: &Request, pcm: &[u8]) -> Value {
    let recording = json!({
        "inlineData": { "mimeType": "audio/wav", "data": BASE64.encode(audio::wav(pcm)) }
    });
    if request.model == TRANSCRIBE_MODEL {
        json!({
            "contents": [{ "parts": [recording] }],
            "generationConfig": { "audioTranscriptionConfig": transcription_config(request) },
        })
    } else {
        // General models think by default, which only adds seconds to a transcription.
        let thinking = if request.model == "gemini-3.8-flash" {
            "low"
        } else {
            "minimal"
        };
        json!({
            "contents": [{ "parts": [{ "text": prompt(request) }, recording] }],
            "generationConfig": {
                "temperature": 0,
                "thinkingConfig": { "thinkingLevel": thinking },
            },
        })
    }
}

/// The dedicated transcription models take these settings as config; general models get a prompt.
fn transcription_config(request: &Request) -> Value {
    json!({
        "mode": if request.smart { "SMART" } else { "VERBATIM" },
        "languageCodes": request.language.as_slice(),
        "customVocabulary": request.vocabulary,
    })
}

fn prompt(request: &Request) -> String {
    let mut prompt = String::from(
        "Transcribe the speech in this recording. Reply with the transcript only, with no introduction or commentary. If nobody speaks, reply with nothing.",
    );
    prompt.push_str(if request.smart {
        " Clean it up: drop filler words and false starts, apply the speaker's self-corrections, and punctuate and capitalise it properly."
    } else {
        " Keep every word as spoken, including filler words."
    });
    if let Some(language) = &request.language {
        prompt += &[" The speech is in ", language, "."].concat();
    }
    if !request.vocabulary.is_empty() {
        let terms = request.vocabulary.join(", ");
        prompt += &[" These names and terms may come up: ", &terms, "."].concat();
    }
    prompt
}

#[derive(Debug, Deserialize)]
struct ErrorReply {
    error: ErrorDetail,
}

#[derive(Debug, Deserialize)]
struct ErrorDetail {
    message: String,
}

#[derive(Debug, Deserialize)]
struct GenerateReply {
    #[serde(default)]
    candidates: Vec<Candidate>,
}

#[derive(Debug, Deserialize)]
struct Candidate {
    /// Missing when the model returns nothing, e.g. for silence.
    content: Option<CandidateContent>,
}

#[derive(Debug, Deserialize)]
struct CandidateContent {
    #[serde(default)]
    parts: Vec<Part>,
}

/// General models answer with `text`; the transcription model with `audioTranscription`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Part {
    text: Option<String>,
    audio_transcription: Option<Transcription>,
}

impl GenerateReply {
    fn into_text(self) -> String {
        let parts = self
            .candidates
            .into_iter()
            .next()
            .and_then(|candidate| candidate.content)
            .map(|content| content.parts)
            .unwrap_or_default();
        let text: String = parts
            .into_iter()
            .filter_map(|part| part.audio_transcription.map(|t| t.text).or(part.text))
            .collect();
        text.trim().to_owned()
    }
}

fn setup(request: &Request) -> Value {
    json!({
        "setup": {
            "model": format!("models/{}", request.model),
            "generationConfig": { "responseModalities": ["TEXT"] },
            "realtimeInputConfig": { "automaticActivityDetection": { "disabled": true } },
            "inputAudioTranscription": transcription_config(request),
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
    use super::{GenerateReply, ServerMessage, Transcript, prompt};
    use crate::keys::ApiKey;
    use crate::provider::Request;

    fn reply(json: &str) -> String {
        serde_json::from_str::<GenerateReply>(json)
            .expect("valid test reply")
            .into_text()
    }

    #[test]
    fn reads_both_reply_shapes_and_empty_replies() {
        let general = r#"{"candidates":[{"content":{"parts":[{"text":" Hello there. "}]}}]}"#;
        let transcribe =
            r#"{"candidates":[{"content":{"parts":[{"audioTranscription":{"text":"Hi."}}]}}]}"#;
        assert_eq!(reply(general), "Hello there.");
        assert_eq!(reply(transcribe), "Hi.");
        assert_eq!(reply(r#"{"candidates":[{"finishReason":"STOP"}]}"#), "");
    }

    #[test]
    fn prompt_carries_language_and_vocabulary() {
        let request = Request {
            key: ApiKey::new(String::new()),
            model: "gemini-3.8-flash",
            smart: false,
            language: Some("de-DE".into()),
            vocabulary: vec!["Alice".into(), "GPUI".into()],
        };
        let prompt = prompt(&request);
        assert!(prompt.contains("including filler words"));
        assert!(prompt.contains("The speech is in de-DE."));
        assert!(prompt.contains("may come up: Alice, GPUI."));
    }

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
