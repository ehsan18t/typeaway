//! Gemini: the Live API for text while you speak (push-to-talk activity signals), and
//! `generateContent` for transcribing the whole recording once you stop.

mod batch;
#[cfg(test)]
mod calibration;
mod captions;
mod errors;
mod live;
mod ws;

use std::time::{Duration, Instant};

use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_tungstenite::tungstenite::http::HeaderValue;

use super::{
    CaptionAudio, CaptionRequest, Error, Formatting, KeySource, Model, OnCaptionUpdate, OnInterim,
    Provider, Request, Transcribed,
};
use crate::audio::Chunk;
use crate::keys::ApiKey;

const LIVE_MODEL: &str = "gemini-3.5-transcribe-live";
const TRANSLATE_MODEL: &str = "gemini-4-live-translate";
/// The dedicated transcription model; other non-live models are general and get a prompt.
const TRANSCRIBE_MODEL: &str = "gemini-3.5-transcribe";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const SETUP_TIMEOUT: Duration = Duration::from_secs(15);

/// The first is the default: it streams text live with unlimited requests on the free tier. The
/// first non-live model (`gemini-3.5-transcribe`) is used for History Retry. A 7 s clip took about
/// 5 s with Transcribe and 4 s with Flash-Lite, but 45-50 s with the Flash models even at their
/// lowest thinking level (free tier, 2026-12-04), hence their labels. Free-tier limits reflect
/// Google AI Studio's rate-limit dashboard on 2026-12-06.
static MODELS: &[Model] = &[
    model(
        LIVE_MODEL,
        "Gemini 3.5 Transcribe Live",
        true,
        Some("Unlimited · 20K TPM"),
    ),
    model(
        "gemini-3.5-transcribe",
        "Gemini 3.5 Transcribe",
        false,
        Some("3 RPM · 25/day"),
    ),
    model(
        "gemini-3.5-flash-lite",
        "Gemini 3.5 Flash-Lite",
        false,
        Some("15 RPM · 500/day"),
    ),
    model(
        "gemini-3.6-flash",
        "Gemini 3.6 Flash (slow)",
        false,
        Some("5 RPM · 20/day"),
    ),
    model(
        "gemini-3.8-flash",
        "Gemini 3.8 Flash (slow)",
        false,
        Some("5 RPM · 20/day"),
    ),
    model(
        "gemini-4-hydrogen",
        "Gemini 4 Hydrogen",
        false,
        Some("5 RPM · 20/day"),
    ),
];

static TRANSLATE_MODELS: &[Model] = &[model(
    TRANSLATE_MODEL,
    "Gemini 4 Live Translate",
    true,
    Some("Unlimited · 20K TPM"),
)];

const fn model(
    id: &'static str,
    name: &'static str,
    live: bool,
    free_limit: Option<&'static str>,
) -> Model {
    Model {
        id,
        name,
        live,
        free_limit,
    }
}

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

    fn translate_models(&self) -> &'static [Model] {
        TRANSLATE_MODELS
    }

    fn format_model_for(&self, model_id: &str) -> Option<&'static Model> {
        let id = (self as &dyn Provider).model(model_id).id;
        (id == LIVE_MODEL || id == TRANSCRIBE_MODEL)
            .then(|| (self as &dyn Provider).model(batch::FORMAT_MODEL))
    }

    fn check_key(&self, key: ApiKey) -> BoxFuture<'static, Result<(), Error>> {
        batch::check_key(key).boxed()
    }

    fn transcribe(
        &self,
        request: Request,
        audio: UnboundedReceiver<Chunk>,
        on_interim: OnInterim,
    ) -> BoxFuture<'static, Result<Transcribed, Error>> {
        async move {
            let text = if request.model == LIVE_MODEL {
                live::run(&request, audio, &on_interim).await?
            } else {
                batch::transcribe(&request, audio).await?
            };
            Ok(finish_formatting(batch::REST_URL, &request, text).await)
        }
        .boxed()
    }

    fn stream_captions(
        &self,
        request: CaptionRequest,
        audio: UnboundedReceiver<CaptionAudio>,
        on_update: OnCaptionUpdate,
    ) -> BoxFuture<'static, Result<(), Error>> {
        async move { captions::stream(&request, audio, &on_update).await }.boxed()
    }
}

/// Runs the secondary custom formatting pass for dedicated transcribe models, falling back to the
/// already-succeeded verbatim text with a user-visible notice if formatting fails.
async fn finish_formatting(rest_url: &str, request: &Request, text: String) -> Transcribed {
    if (request.model == LIVE_MODEL || request.model == TRANSCRIBE_MODEL)
        && let Formatting::Custom(rules) = &request.formatting
        && !text.trim().is_empty()
    {
        return match batch::format_transcript_at(
            rest_url,
            &request.key,
            &text,
            rules,
            &request.vocabulary,
        )
        .await
        {
            Ok(formatted) if formatted.trim().is_empty() => {
                tracing::warn!(
                    reason = "empty_response",
                    "custom formatting returned empty text; keeping verbatim transcript"
                );
                Transcribed {
                    text,
                    notice: Some("Formatting skipped · Used verbatim (empty response)".into()),
                }
            }
            Ok(formatted) => Transcribed::from(formatted),
            Err(err) => {
                tracing::warn!(
                    category = err.category(),
                    "custom formatting failed; keeping verbatim transcript"
                );
                Transcribed {
                    text,
                    notice: Some(format!("Formatting skipped · Used verbatim ({err})")),
                }
            }
        };
    }
    Transcribed::from(text)
}

/// The dedicated transcription models take these settings as config; general models get a prompt.
fn transcription_config(request: &Request) -> Value {
    let mode = match request.formatting {
        Formatting::Auto => "SMART",
        Formatting::Off | Formatting::Custom(_) => "VERBATIM",
    };
    json!({
        "mode": mode,
        "languageCodes": request.languages,
        "customVocabulary": request.vocabulary,
    })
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

#[derive(Debug, Deserialize)]
struct Transcription {
    #[serde(default)]
    text: String,
}

#[cfg(test)]
mod test_support {
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc;

    use crate::keys::ApiKey;
    use crate::provider::{Formatting, Request};

    pub(super) const END: &str =
        r#"{"serverContent":{},"voiceActivity":{"type":"ACTIVITY_END","audioOffset":"1s"}}"#;

    pub(super) fn final_text(text: &str) -> String {
        format!(r#"{{"serverContent":{{"inputTranscription":{{"text":"{text}"}}}}}}"#)
    }

    pub(super) fn install_crypto_provider() {
        #[allow(
            deprecated,
            reason = "ring lacks post-quantum key exchange; matches main.rs"
        )]
        let _ = rustls::crypto::ring::default_provider().install_default();
    }

    pub(super) fn test_request(model: &'static str, key: &str, formatting: Formatting) -> Request {
        install_crypto_provider();
        Request {
            key: ApiKey::new(key.into()),
            model,
            formatting,
            languages: Vec::new(),
            vocabulary: Vec::new(),
        }
    }

    pub(super) fn audio_channel(chunks: Vec<Vec<u8>>) -> mpsc::UnboundedReceiver<Vec<u8>> {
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

    pub(super) async fn spawn_http_once(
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
    async fn custom_format_failure_keeps_verbatim_transcript_with_notice() {
        let (url, handle) = spawn_http_once(
            "429 Too Many Requests",
            r#"{"error":{"message":"Quota exceeded"}}"#,
        )
        .await;
        let req = test_request(
            super::LIVE_MODEL,
            "key",
            Formatting::Custom("Clean up.".into()),
        );
        let out = super::finish_formatting(&url, &req, "keep these words".into()).await;
        assert_eq!(out.text, "keep these words");
        let notice = out.notice.expect("non-fatal notice");
        assert!(notice.starts_with("Formatting skipped · Used verbatim ("));
        handle.await.expect("server");
    }

    #[tokio::test]
    async fn custom_format_empty_ok_reply_keeps_verbatim_transcript_with_notice() {
        let (url, handle) =
            spawn_http_once("200 OK", r#"{"candidates":[{"finishReason":"SAFETY"}]}"#).await;
        let req = test_request(
            super::LIVE_MODEL,
            "key",
            Formatting::Custom("Clean up.".into()),
        );
        let out = super::finish_formatting(&url, &req, "keep these words".into()).await;
        assert_eq!(out.text, "keep these words");
        assert_eq!(
            out.notice.as_deref(),
            Some("Formatting skipped · Used verbatim (empty response)")
        );
        handle.await.expect("server");
    }

    #[test]
    fn format_model_and_limits_come_from_model_table() {
        let gemini: &dyn crate::provider::Provider = &super::Gemini;
        // Default empty id resolves to LIVE_MODEL, and the first non-live model (for Retry) is
        // TRANSCRIBE_MODEL. Both use Flash-Lite for Custom formatting.
        assert_eq!(gemini.model("").id, super::LIVE_MODEL);
        assert_eq!(
            gemini.models().iter().find(|m| !m.live).map(|m| m.id),
            Some(super::TRANSCRIBE_MODEL)
        );
        let fmt_default = gemini.format_model_for("").expect("default uses formatter");
        assert_eq!(fmt_default.id, "gemini-3.5-flash-lite");
        assert_eq!(fmt_default.free_limit, Some("15 RPM · 500/day"));
        assert_eq!(
            gemini
                .format_model_for(super::TRANSCRIBE_MODEL)
                .map(|m| m.id),
            Some("gemini-3.5-flash-lite")
        );
        // General batch models apply rules in their own prompt and don't use a secondary formatter.
        assert!(gemini.format_model_for("gemini-3.5-flash-lite").is_none());
        assert!(gemini.format_model_for("gemini-3.8-flash").is_none());
        assert!(gemini.format_model_for("gemini-4-hydrogen").is_none());

        assert_eq!(
            gemini.model(super::LIVE_MODEL).note().as_deref(),
            Some("Streams as you speak · Free tier: Unlimited · 20K TPM")
        );
        assert_eq!(
            gemini.model("gemini-3.8-flash").note().as_deref(),
            Some("Free tier: 5 RPM · 20/day")
        );
        assert_eq!(
            gemini.model("gemini-4-hydrogen").note().as_deref(),
            Some("Free tier: 5 RPM · 20/day")
        );
    }
}
