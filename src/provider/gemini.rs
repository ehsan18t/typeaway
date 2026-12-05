//! Gemini: the Live API for text while you speak (push-to-talk activity signals), and
//! `generateContent` for transcribing the whole recording once you stop.

use std::error::Error as _;
use std::fmt::Write as _;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::future::BoxFuture;
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use super::{Error, KeySource, Model, OnInterim, Provider, Request};
use crate::audio::{self, Chunk};
use crate::keys::ApiKey;
use crate::languages;

const LIVE_MODEL: &str = "gemini-3.5-transcribe-live";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
const ACTIVITY_END_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("reqwest client builder configuration is valid")
});

/// The first is the default: it transcribes the whole recording once the user stops. A 7 s clip
/// took about 5 s with Transcribe and 4 s with Flash-Lite, but 45-50 s with the Flash models even
/// at their lowest thinking level (free tier, 2026-12-04), hence their labels.
static MODELS: &[Model] = &[
    model("gemini-3.5-transcribe", "Gemini 3.5 Transcribe", false),
    model("gemini-3.5-flash-lite", "Gemini 3.5 Flash-Lite", false),
    model("gemini-3.6-flash", "Gemini 3.6 Flash (slow)", false),
    model("gemini-3.8-flash", "Gemini 3.8 Flash (slow)", false),
    model(LIVE_MODEL, "Gemini 3.5 Transcribe Live", true),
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

    fn key_source(&self) -> KeySource {
        KeySource {
            label: "Get a free key from Google AI Studio",
            url: "https://aistudio.google.com/apikey",
            steps: "Sign in, choose Create API key, and paste it here.",
        }
    }

    fn models(&self) -> &'static [Model] {
        MODELS
    }

    fn check_key(&self, key: ApiKey) -> BoxFuture<'static, Result<(), Error>> {
        check_key_at(REST_URL, key).boxed()
    }

    fn transcribe(
        &self,
        request: Request,
        audio: UnboundedReceiver<Chunk>,
        on_interim: OnInterim,
    ) -> BoxFuture<'static, Result<String, Error>> {
        async move {
            if request.model == LIVE_MODEL {
                run(&request, audio, &on_interim).await
            } else {
                batch(&request, audio).await
            }
        }
        .boxed()
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

async fn run(
    request: &Request,
    audio: UnboundedReceiver<Chunk>,
    on_interim: &impl Fn(String),
) -> Result<String, Error> {
    run_at(URL, request, audio, on_interim, ACTIVITY_END_TIMEOUT).await
}

async fn run_at(
    url: &str,
    request: &Request,
    mut audio: UnboundedReceiver<Chunk>,
    on_interim: &impl Fn(String),
    activity_end_timeout: Duration,
) -> Result<String, Error> {
    let first = loop {
        match audio.recv().await {
            Some(chunk) if chunk.is_empty() => {}
            Some(chunk) => break chunk,
            None => return Ok(String::new()),
        }
    };

    let mut socket = connect_socket(url, &request.key).await?;

    let setup_start = Instant::now();
    send(&mut socket, &setup(request), "setup").await?;
    tokio::time::timeout(SETUP_TIMEOUT, async {
        while receive(&mut socket, "setup")
            .await?
            .setup_complete
            .is_none()
        {}
        Ok::<_, Error>(())
    })
    .await
    .map_err(|_| {
        tracing::warn!(stage = "setup", "Gemini request timed out");
        Error::Closed("Gemini timed out starting the session".into())
    })??;
    tracing::debug!(setup_ms = elapsed_ms(setup_start), "Gemini setup complete");

    send(
        &mut socket,
        &json!({ "realtimeInput": { "activityStart": {} } }),
        "stream",
    )
    .await?;
    let mut chunks = 1usize;
    let mut audio_bytes = first.len();
    let mut speech = audio::SpeechDetector::default();
    speech.push(&first);
    send_audio(&mut socket, &first, "stream").await?;

    let mut transcript = Transcript::new(request.smart);
    loop {
        tokio::select! {
            chunk = audio.recv() => match chunk {
                Some(chunk) if !chunk.is_empty() => {
                    chunks += 1;
                    audio_bytes += chunk.len();
                    speech.push(&chunk);
                    send_audio(&mut socket, &chunk, "stream").await?;
                }
                Some(_) => {}
                None => break,
            },
            message = receive(&mut socket, "stream") => {
                transcript.apply(message?, on_interim);
            }
        }
    }

    send(
        &mut socket,
        &json!({ "realtimeInput": { "activityEnd": {} } }),
        "finish",
    )
    .await?;
    tracing::debug!(chunks, audio_bytes, "Gemini activityEnd sent");
    tokio::time::timeout(activity_end_timeout, async {
        while !transcript.apply(receive(&mut socket, "finish").await?, on_interim) {}
        Ok::<_, Error>(())
    })
    .await
    .map_err(|_| {
        tracing::warn!(stage = "finish", "Gemini request timed out");
        Error::Closed("Gemini timed out finishing the transcription".into())
    })??;
    socket.close(None).await.ok();
    Ok(transcript.into_text(speech.detected()))
}

async fn connect_socket(url: &str, key: &ApiKey) -> Result<Socket, Error> {
    let mut ws_request = url
        .into_client_request()
        .map_err(|err| Error::Refused(format!("Gemini rejected the request: {err}")))?;
    ws_request
        .headers_mut()
        .insert("x-goog-api-key", api_key_header(key)?);

    let connect_start = Instant::now();
    let (socket, _) = tokio::time::timeout(CONNECT_TIMEOUT, connect_async(ws_request))
        .await
        .map_err(|_| {
            tracing::warn!(stage = "connect", "Gemini request timed out");
            Error::Network("Gemini".into())
        })?
        .map_err(|err| match err {
            tungstenite::Error::Http(response) => {
                let status = response.status();
                let retry_after = header_retry_after(
                    response
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok()),
                );
                let body = response.body().as_deref().unwrap_or_default();
                http_error(
                    "connect",
                    status.as_u16(),
                    &status.to_string(),
                    retry_after,
                    body,
                )
            }
            err => ws_network_error("connect", &err),
        })?;
    tracing::debug!(
        connect_ms = elapsed_ms(connect_start),
        "Gemini WebSocket connected"
    );
    Ok(socket)
}

/// Reads the transcription model's details, which needs a valid key and costs nothing.
async fn check_key_at(base_url: &str, key: ApiKey) -> Result<(), Error> {
    let response = CLIENT
        .get(format!("{base_url}/{TRANSCRIBE_MODEL}"))
        .header("x-goog-api-key", api_key_header(&key)?)
        .send()
        .await
        .map_err(|err| reqwest_network_error("check", err))?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let body = response
        .bytes()
        .await
        .map_err(|err| reqwest_network_error("check", err))?;
    Err(http_error(
        "check",
        status.as_u16(),
        &status.to_string(),
        None,
        &body,
    ))
}

/// Sends the whole recording once the user stops talking.
async fn batch(request: &Request, audio: UnboundedReceiver<Chunk>) -> Result<String, Error> {
    batch_at(REST_URL, request, audio).await
}

async fn batch_at(
    base_url: &str,
    request: &Request,
    mut audio: UnboundedReceiver<Chunk>,
) -> Result<String, Error> {
    let mut pcm = Vec::new();
    while let Some(chunk) = audio.recv().await {
        pcm.extend_from_slice(&chunk);
    }
    if pcm.is_empty() {
        return Ok(String::new());
    }
    let api_key = api_key_header(&request.key)?;
    let wav = audio::wav(&pcm);
    let wav_bytes = wav.len();
    let payload = batch_body(request, &wav);
    tracing::debug!(
        model = request.model,
        audio_bytes = pcm.len(),
        wav_bytes,
        "sending Gemini batch request"
    );
    let start = Instant::now();
    let response = CLIENT
        .post(format!("{base_url}/{}:generateContent", request.model))
        .header("x-goog-api-key", api_key)
        .json(&payload)
        .send()
        .await
        .map_err(|err| reqwest_network_error("request", err))?;
    let status = response.status();
    let retry_after = header_retry_after(
        response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
    );
    let body = response
        .bytes()
        .await
        .map_err(|err| reqwest_network_error("response", err))?;
    tracing::debug!(
        http_status = status.as_u16(),
        elapsed_ms = elapsed_ms(start),
        "received Gemini batch response"
    );
    if !status.is_success() {
        return Err(http_error(
            "response",
            status.as_u16(),
            &status.to_string(),
            retry_after,
            &body,
        ));
    }
    serde_json::from_slice::<GenerateReply>(&body)
        .map(GenerateReply::into_text)
        .map_err(|err| protocol_error("response", &err))
}

fn batch_body(request: &Request, wav: &[u8]) -> Value {
    let recording = json!({
        "inlineData": { "mimeType": "audio/wav", "data": BASE64.encode(wav) }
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
        "languageCodes": request.languages,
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
    match request.languages.as_slice() {
        [] => {}
        [single] => {
            let name = languages::name(single).unwrap_or(single);
            let _ = write!(prompt, " The speech is in {name}.");
        }
        many => {
            let names: Vec<_> = many
                .iter()
                .map(|code| languages::name(code).unwrap_or(code.as_str()))
                .collect();
            let _ = write!(
                prompt,
                " The speech may mix these languages: {}. Transcribe each word in the language spoken.",
                names.join(", ")
            );
        }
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
    #[serde(default)]
    message: String,
    #[serde(default)]
    details: Vec<ErrorDetailItem>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ErrorDetailItem {
    #[serde(rename = "@type", default)]
    kind: String,
    retry_delay: Option<String>,
    #[serde(default)]
    violations: Vec<QuotaViolation>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QuotaViolation {
    #[serde(default)]
    quota_id: String,
}

fn api_key_header(key: &ApiKey) -> Result<HeaderValue, Error> {
    let mut header = HeaderValue::from_str(key.expose()).map_err(|_| {
        tracing::warn!(
            stage = "request",
            reason = "invalid_key_header",
            "Gemini API key is not a valid HTTP header value"
        );
        Error::AuthRejected("Gemini".into())
    })?;
    header.set_sensitive(true);
    Ok(header)
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn http_error(
    stage: &'static str,
    status: u16,
    status_display: &str,
    retry_after_header: Option<u64>,
    body: &[u8],
) -> Error {
    let err = classify_http_error(status, status_display, retry_after_header, body);
    let retry_after_secs = match &err {
        Error::RateLimited { retry_after } => *retry_after,
        _ => None,
    };
    tracing::warn!(
        stage,
        category = err.category(),
        http_status = status,
        retry_after_secs = ?retry_after_secs,
        "Gemini HTTP error"
    );
    err
}

fn classify_http_error(
    status: u16,
    status_display: &str,
    retry_after_header: Option<u64>,
    body: &[u8],
) -> Error {
    if matches!(status, 401 | 403) {
        return Error::AuthRejected("Gemini".into());
    }
    let reply = (!body.is_empty())
        .then(|| serde_json::from_slice::<ErrorReply>(body).ok())
        .flatten();

    if status == 429 {
        let mut retry_after = retry_after_header;
        if let Some(reply) = &reply {
            for detail in &reply.error.details {
                if detail.kind.ends_with("google.rpc.QuotaFailure")
                    && detail
                        .violations
                        .iter()
                        .any(|v| v.quota_id.contains("PerDay") || v.quota_id.contains("RPD"))
                {
                    return Error::QuotaExceeded;
                }
                if detail.kind.ends_with("google.rpc.RetryInfo")
                    && let Some(delay) = detail.retry_delay.as_deref().and_then(parse_retry_delay)
                {
                    retry_after = Some(delay);
                }
            }
        }
        return Error::RateLimited { retry_after };
    }

    let message = reply
        .map(|r| r.error.message)
        .filter(|m| !m.trim().is_empty())
        .or_else(|| {
            let text = String::from_utf8_lossy(body);
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
        .unwrap_or_else(|| status_display.to_owned());
    // Gemini answers an unknown key with 400 rather than 401.
    if message.starts_with("API key not valid") {
        return Error::AuthRejected("Gemini".into());
    }
    Error::Refused(format!("Gemini refused the connection: {message}"))
}

fn header_retry_after(value: Option<&str>) -> Option<u64> {
    value
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&s| s > 0)
}

fn parse_retry_delay(delay: &str) -> Option<u64> {
    let secs = delay.trim().strip_suffix('s')?;
    if let Some((whole, frac)) = secs.split_once('.') {
        let whole: u64 = whole.parse().ok()?;
        let has_frac = frac.bytes().any(|b| b != b'0');
        Some(if has_frac {
            whole.saturating_add(1)
        } else {
            whole
        })
        .filter(|&s| s > 0)
    } else {
        secs.parse::<u64>().ok().filter(|&s| s > 0)
    }
}

fn format_reqwest_error(err: &reqwest::Error) -> String {
    let mut out = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let _ = write!(out, ": {cause}");
        source = cause.source();
    }
    out
}

fn reqwest_network_error(stage: &'static str, err: reqwest::Error) -> Error {
    let err = err.without_url();
    tracing::warn!(
        stage,
        is_timeout = err.is_timeout(),
        is_connect = err.is_connect(),
        error = %format_reqwest_error(&err),
        "Gemini network error"
    );
    Error::Network("Gemini".into())
}

fn ws_network_error(stage: &'static str, err: &tungstenite::Error) -> Error {
    tracing::warn!(stage, error = %err, "Gemini network error");
    Error::Network("Gemini".into())
}

fn protocol_error(stage: &'static str, err: &serde_json::Error) -> Error {
    tracing::warn!(
        stage,
        category = ?err.classify(),
        line = err.line(),
        column = err.column(),
        "unexpected reply from Gemini"
    );
    Error::Protocol("Gemini".into())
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

async fn send_audio(socket: &mut Socket, chunk: &[u8], stage: &'static str) -> Result<(), Error> {
    let data = BASE64.encode(chunk);
    send(
        socket,
        &json!({
            "realtimeInput": { "audio": { "data": data, "mimeType": "audio/pcm;rate=16000" } }
        }),
        stage,
    )
    .await
}

async fn send(socket: &mut Socket, message: &Value, stage: &'static str) -> Result<(), Error> {
    socket
        .send(Message::text(message.to_string()))
        .await
        .map_err(|err| ws_network_error(stage, &err))
}

async fn receive(socket: &mut Socket, stage: &'static str) -> Result<ServerMessage, Error> {
    loop {
        let message = match socket.next().await {
            Some(Ok(message)) => message,
            Some(Err(err)) => return Err(ws_network_error(stage, &err)),
            None => {
                tracing::warn!(stage, reason = "eof", "Gemini WebSocket dropped");
                return Err(Error::Closed(
                    "Gemini ended the session: connection dropped".into(),
                ));
            }
        };
        match message {
            Message::Text(text) => {
                return serde_json::from_str(&text).map_err(|err| protocol_error(stage, &err));
            }
            Message::Binary(bytes) => {
                return serde_json::from_slice(&bytes).map_err(|err| protocol_error(stage, &err));
            }
            Message::Close(frame) => return Err(close_error(stage, frame)),
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
        }
    }
}

fn close_error(stage: &'static str, frame: Option<CloseFrame>) -> Error {
    let Some(frame) = frame else {
        tracing::warn!(stage, category = "closed", "Gemini WebSocket closed");
        return Error::Closed("Gemini ended the session: no reason given".into());
    };
    let code = u16::from(frame.code);
    let err = classify_close_frame(&frame, code);
    tracing::warn!(
        stage,
        category = err.category(),
        close_code = ?code,
        "Gemini WebSocket closed"
    );
    err
}

fn classify_close_frame(frame: &CloseFrame, code: u16) -> Error {
    let reason = frame.reason.trim();
    if frame.code == CloseCode::Policy {
        let lower = reason.to_ascii_lowercase();
        if contains_any(
            &lower,
            &[
                "key",
                "auth",
                "permission",
                "credential",
                "unauthorized",
                "forbidden",
            ],
        ) {
            return Error::AuthRejected("Gemini".into());
        }
        if contains_any(&lower, &["quota", "billing"]) {
            return Error::QuotaExceeded;
        }
        if contains_any(&lower, &["rate", "too many requests", "resource_exhausted"]) {
            return Error::RateLimited { retry_after: None };
        }
    }
    if reason.is_empty() {
        Error::Closed(format!("Gemini ended the session (code {code})"))
    } else {
        Error::Closed(format!("Gemini ended the session (code {code}): {reason}"))
    }
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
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

    fn into_text(self, heard_speech: bool) -> String {
        if !self.cumulative || self.heard || heard_speech {
            self.text
        } else {
            if !self.text.is_empty() {
                tracing::debug!(
                    had_interim = false,
                    heard_speech = false,
                    dropped_chars = self.text.len(),
                    "dropped Gemini SMART silence reply"
                );
            }
            String::new()
        }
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
        let single = Request {
            key: ApiKey::new(String::new()),
            model: "gemini-3.8-flash",
            smart: false,
            languages: vec!["de-DE".into()],
            vocabulary: vec!["Alice".into(), "GPUI".into()],
        };
        let single_prompt = prompt(&single);
        assert!(single_prompt.contains("including filler words"));
        assert!(single_prompt.contains("The speech is in German."));
        assert!(single_prompt.contains("may come up: Alice, GPUI."));

        let mixed = Request {
            languages: vec!["bn-BD".into(), "en-US".into()],
            ..single
        };
        let mixed_prompt = prompt(&mixed);
        assert!(mixed_prompt.contains(
            "The speech may mix these languages: Bengali (Bangladesh), English (US). \
             Transcribe each word in the language spoken."
        ));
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
        assert_eq!(t.into_text(false), "Hello, world.");
    }

    #[test]
    fn verbatim_mode_appends_segments() {
        let mut t = Transcript::new(false);
        apply(&mut t, INTERIM);
        apply(&mut t, &final_text("hello "));
        apply(&mut t, &final_text("world"));
        assert_eq!(t.into_text(false), "hello world");
    }

    #[test]
    fn cleared_smart_text_becomes_empty() {
        let mut t = Transcript::new(true);
        apply(&mut t, INTERIM);
        apply(&mut t, &final_text("scratch"));
        apply(&mut t, r#"{"serverContent":{"inputTranscription":{}}}"#);
        assert_eq!(t.into_text(false), "");
    }

    #[test]
    fn reply_to_silence_is_dropped() {
        let mut t = Transcript::new(true);
        apply(&mut t, &final_text("I'm ready to help!"));
        assert_eq!(t.into_text(false), "");
    }

    #[test]
    fn short_speech_without_interim_is_kept_in_smart_mode() {
        let mut t = Transcript::new(true);
        apply(&mut t, &final_text("Ship it now."));
        assert_eq!(t.into_text(true), "Ship it now.");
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

    #[test]
    fn verbatim_without_interim_keeps_text() {
        let mut t = Transcript::new(false);
        apply(&mut t, &final_text("hi"));
        assert_eq!(t.into_text(false), "hi");
    }

    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    use super::{Error, LIVE_MODEL, TRANSCRIBE_MODEL, batch_at, check_key_at, run_at};

    fn test_request(model: &'static str, key: &str, smart: bool) -> Request {
        #[allow(
            deprecated,
            reason = "ring lacks post-quantum key exchange; matches main.rs"
        )]
        let _ = rustls::crypto::ring::default_provider().install_default();
        Request {
            key: ApiKey::new(key.into()),
            model,
            smart,
            languages: Vec::new(),
            vocabulary: Vec::new(),
        }
    }

    fn audio_channel(chunks: Vec<Vec<u8>>) -> mpsc::UnboundedReceiver<Vec<u8>> {
        let (tx, rx) = mpsc::unbounded_channel();
        for chunk in chunks {
            tx.send(chunk).expect("channel open");
        }
        rx
    }

    async fn read_http_request(stream: &TcpStream) -> String {
        let mut buf = Vec::new();
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            stream.readable().await.expect("readable");
            let mut tmp = [0u8; 4096];
            match stream.try_read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => continue,
                Err(err) => panic!("read failed: {err}"),
            }
            if header_end.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let end = pos + 4;
                header_end = Some(end);
                let headers = String::from_utf8_lossy(&buf[..end]);
                content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
            }
            if let Some(end) = header_end
                && buf.len() >= end + content_len
            {
                break;
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    async fn write_all(stream: &TcpStream, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            stream.writable().await.expect("writable");
            match stream.try_write(bytes) {
                Ok(n) => bytes = &bytes[n..],
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(err) => panic!("write failed: {err}"),
            }
        }
    }

    async fn spawn_http_once(
        status: &str,
        body: &str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let req = read_http_request(&stream).await;
            write_all(&stream, response.as_bytes()).await;
            req
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn live_happy_path_sends_key_header_and_receives_transcript() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let seen_uri = Arc::new(Mutex::new(String::new()));
        let seen_key = Arc::new(Mutex::new(String::new()));
        let uri_clone = Arc::clone(&seen_uri);
        let key_clone = Arc::clone(&seen_key);

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_hdr_async(
                stream,
                |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    *uri_clone.lock().expect("lock") = req.uri().to_string();
                    if let Some(val) = req.headers().get("x-goog-api-key") {
                        *key_clone.lock().expect("lock") =
                            val.to_str().expect("header utf8").to_owned();
                    }
                    Ok(resp)
                },
            )
            .await
            .expect("handshake");

            let _setup = ws.next().await.expect("setup").expect("msg");
            ws.send(Message::text(r#"{"setupComplete":{}}"#))
                .await
                .expect("send setupComplete");

            let _activity_start = ws.next().await.expect("activityStart").expect("msg");
            let _audio = ws.next().await.expect("audio").expect("msg");
            ws.send(Message::text(INTERIM)).await.expect("send interim");
            let _activity_end = ws.next().await.expect("activityEnd").expect("msg");
            ws.send(Message::text(final_text("Hello world.")))
                .await
                .expect("send final");
            ws.send(Message::text(END)).await.expect("send end");
            let _close = ws.next().await;
        });

        let interims = Arc::new(Mutex::new(Vec::new()));
        let interims_cb = Arc::clone(&interims);
        let text = run_at(
            &format!("ws://{addr}/ws"),
            &test_request(LIVE_MODEL, "secret-live-key", true),
            audio_channel(vec![vec![1, 2, 3, 4]]),
            &move |s| interims_cb.lock().expect("lock").push(s),
            Duration::from_secs(2),
        )
        .await
        .expect("live transcription");

        server.await.expect("server");
        assert_eq!(text, "Hello world.");
        assert_eq!(interims.lock().expect("lock").as_slice(), ["Hel"]);
        assert_eq!(seen_key.lock().expect("lock").as_str(), "secret-live-key");
        assert!(!seen_uri.lock().expect("lock").contains("key="));
    }

    #[tokio::test]
    async fn live_zero_byte_audio_short_circuits_without_connecting() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let text = run_at(
            &format!("ws://{addr}/ws"),
            &test_request(LIVE_MODEL, "secret", true),
            audio_channel(vec![vec![]]),
            &|_| {},
            Duration::from_secs(1),
        )
        .await
        .expect("zero-byte short-circuit");
        assert_eq!(text, "");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "zero-byte audio must not open a WebSocket connection"
        );
    }

    #[tokio::test]
    async fn live_invalid_header_key_returns_auth_rejected() {
        let err = run_at(
            "ws://127.0.0.1:1/ws",
            &test_request(LIVE_MODEL, "bad\nkey", true),
            audio_channel(vec![vec![1, 2]]),
            &|_| {},
            Duration::from_secs(1),
        )
        .await
        .expect_err("invalid header must fail");
        assert!(matches!(err, Error::AuthRejected(ref p) if p == "Gemini"));
    }

    #[tokio::test]
    async fn live_activity_end_timeout_returns_closed() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("handshake");
            let _setup = ws.next().await.expect("setup").expect("msg");
            ws.send(Message::text(r#"{"setupComplete":{}}"#))
                .await
                .expect("send setupComplete");
            let _start = ws.next().await.expect("start").expect("msg");
            let _audio = ws.next().await.expect("audio").expect("msg");
            let _end = ws.next().await.expect("end").expect("msg");
            tokio::time::sleep(Duration::from_millis(250)).await;
        });

        let err = run_at(
            &format!("ws://{addr}/ws"),
            &test_request(LIVE_MODEL, "secret", true),
            audio_channel(vec![vec![1, 2]]),
            &|_| {},
            Duration::from_millis(50),
        )
        .await
        .expect_err("activityEnd timeout must fail");
        assert!(matches!(err, Error::Closed(_)));
        server.await.expect("server");
    }

    #[tokio::test]
    async fn live_close_1008_empty_reason_and_policy_hints() {
        async fn run_close_case(
            code: CloseCode,
            reason: &'static str,
        ) -> (Error, tokio::task::JoinHandle<()>) {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.expect("accept");
                let mut ws = tokio_tungstenite::accept_async(stream)
                    .await
                    .expect("handshake");
                let _setup = ws.next().await.expect("setup").expect("msg");
                ws.send(Message::Close(Some(CloseFrame {
                    code,
                    reason: reason.into(),
                })))
                .await
                .expect("send close");
            });
            let err = run_at(
                &format!("ws://{addr}/ws"),
                &test_request(LIVE_MODEL, "secret", true),
                audio_channel(vec![vec![1, 2]]),
                &|_| {},
                Duration::from_secs(1),
            )
            .await
            .expect_err("close frame must fail");
            (err, server)
        }

        let (empty_1008, server) = run_close_case(CloseCode::Policy, "").await;
        assert!(
            matches!(empty_1008, Error::Closed(ref msg) if msg.contains("1008")),
            "got {empty_1008:?}"
        );
        server.await.expect("server");

        let (auth_1008, server) = run_close_case(CloseCode::Policy, "API key not valid.").await;
        assert!(
            matches!(auth_1008, Error::AuthRejected(_)),
            "got {auth_1008:?}"
        );
        server.await.expect("server");

        let (quota_1008, server) = run_close_case(CloseCode::Policy, "Quota exceeded.").await;
        assert!(
            matches!(quota_1008, Error::QuotaExceeded),
            "got {quota_1008:?}"
        );
        server.await.expect("server");
    }

    #[tokio::test]
    async fn live_ws_http_refusal_empty_body_and_json() {
        let (http_url, _server) = spawn_http_once("503 Service Unavailable", "").await;
        let ws_url = http_url.replacen("http://", "ws://", 1);
        let err = run_at(
            &ws_url,
            &test_request(LIVE_MODEL, "secret", true),
            audio_channel(vec![vec![1, 2]]),
            &|_| {},
            Duration::from_secs(1),
        )
        .await
        .expect_err("503 must fail");
        assert!(
            matches!(err, Error::Refused(ref msg) if msg.contains("503")),
            "got {err:?}"
        );

        let (http_url, _server) =
            spawn_http_once("400 Bad Request", r#"{"error":{"message":"Bad model"}}"#).await;
        let ws_url = http_url.replacen("http://", "ws://", 1);
        let err = run_at(
            &ws_url,
            &test_request(LIVE_MODEL, "secret", true),
            audio_channel(vec![vec![1, 2]]),
            &|_| {},
            Duration::from_secs(1),
        )
        .await
        .expect_err("400 must fail");
        assert!(
            matches!(err, Error::Refused(ref msg) if msg.contains("Bad model")),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn check_key_sends_the_key_and_reports_a_bad_one() {
        #[allow(
            deprecated,
            reason = "ring lacks post-quantum key exchange; matches main.rs"
        )]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (url, handle) = spawn_http_once("200 OK", r#"{"name":"models/x"}"#).await;
        check_key_at(&url, ApiKey::new("good-key".into()))
            .await
            .expect("an accepted key checks out");
        let raw_req = handle.await.expect("server");
        assert!(raw_req.starts_with(&format!("GET /{TRANSCRIBE_MODEL} ")));
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("x-goog-api-key: good-key")
        );

        let (url, handle) = spawn_http_once(
            "400 Bad Request",
            r#"{"error":{"message":"API key not valid. Please pass a valid API key."}}"#,
        )
        .await;
        let err = check_key_at(&url, ApiKey::new("bad-key".into()))
            .await
            .expect_err("a rejected key fails");
        assert!(
            matches!(err, Error::AuthRejected(ref p) if p == "Gemini"),
            "got {err:?}"
        );
        handle.await.expect("server");
    }

    #[tokio::test]
    async fn batch_happy_path() {
        let (url, handle) = spawn_http_once(
            "200 OK",
            r#"{"candidates":[{"content":{"parts":[{"audioTranscription":{"text":" Batch hello. "}}]}}]}"#,
        )
        .await;
        let text = batch_at(
            &url,
            &test_request(TRANSCRIBE_MODEL, "batch-key", true),
            audio_channel(vec![vec![1, 2, 3, 4]]),
        )
        .await
        .expect("batch happy path");
        let raw_req = handle.await.expect("server");
        assert_eq!(text, "Batch hello.");
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("x-goog-api-key: batch-key")
        );
    }

    #[tokio::test]
    async fn batch_401_and_403_return_auth_rejected() {
        for status in ["401 Unauthorized", "403 Forbidden"] {
            let (url, handle) =
                spawn_http_once(status, r#"{"error":{"message":"API key rejected"}}"#).await;
            let err = batch_at(
                &url,
                &test_request(TRANSCRIBE_MODEL, "bad-key", true),
                audio_channel(vec![vec![1, 2]]),
            )
            .await
            .expect_err("401/403 must fail");
            assert!(
                matches!(err, Error::AuthRejected(ref p) if p == "Gemini"),
                "got {err:?}"
            );
            handle.await.expect("server");
        }
    }

    #[tokio::test]
    async fn batch_429_retry_info_returns_rate_limited() {
        let body = r#"{
            "error": {
                "message": "Rate limit exceeded",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                        "violations": [{"quotaId": "GenerateRequestsPerMinutePerProjectPerModel-FreeTier"}]
                    },
                    {
                        "@type": "type.googleapis.com/google.rpc.RetryInfo",
                        "retryDelay": "16s"
                    }
                ]
            }
        }"#;
        let (url, handle) = spawn_http_once("429 Too Many Requests", body).await;
        let err = batch_at(
            &url,
            &test_request(TRANSCRIBE_MODEL, "key", true),
            audio_channel(vec![vec![1, 2]]),
        )
        .await
        .expect_err("429 must fail");
        assert!(
            matches!(
                err,
                Error::RateLimited {
                    retry_after: Some(16)
                }
            ),
            "got {err:?}"
        );
        handle.await.expect("server");
    }

    #[tokio::test]
    async fn batch_429_per_day_quota_failure_returns_quota_exceeded() {
        let body = r#"{
            "error": {
                "message": "Daily quota exceeded",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.QuotaFailure",
                        "violations": [{"quotaId": "GenerateRequestsPerDayPerProjectPerModel-FreeTier"}]
                    },
                    {
                        "@type": "type.googleapis.com/google.rpc.RetryInfo",
                        "retryDelay": "16s"
                    }
                ]
            }
        }"#;
        let (url, handle) = spawn_http_once("429 Too Many Requests", body).await;
        let err = batch_at(
            &url,
            &test_request(TRANSCRIBE_MODEL, "key", true),
            audio_channel(vec![vec![1, 2]]),
        )
        .await
        .expect_err("429 per-day must fail");
        assert!(matches!(err, Error::QuotaExceeded), "got {err:?}");
        handle.await.expect("server");
    }

    #[tokio::test]
    async fn reqwest_error_strips_url_and_keeps_cause() {
        let _ = test_request(TRANSCRIBE_MODEL, "", false);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);
        let url = format!("http://{addr}/v1beta/secret-path?key=do-not-leak");
        let err = super::CLIENT
            .post(url)
            .send()
            .await
            .expect_err("closed port must fail");
        let sanitized = err.without_url();
        let formatted = super::format_reqwest_error(&sanitized);
        assert!(!formatted.contains("secret-path"), "got {formatted}");
        assert!(!formatted.contains("do-not-leak"), "got {formatted}");
        assert!(
            formatted.contains(':'),
            "expected source chain in {formatted}"
        );
    }
}
