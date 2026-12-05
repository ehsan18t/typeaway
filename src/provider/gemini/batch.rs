use std::fmt::Write as _;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

use super::errors::{header_retry_after, http_error, protocol_error, reqwest_network_error};
use super::{
    CONNECT_TIMEOUT, TRANSCRIBE_MODEL, Transcription, api_key_header, elapsed_ms,
    transcription_config,
};
use crate::audio::{self, Chunk};
use crate::keys::ApiKey;
use crate::languages;
use crate::provider::{Error, Request};

const REST_URL: &str = "https://generativelanguage.googleapis.com/v1beta/models";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .expect("reqwest client builder configuration is valid")
});

/// Reads the transcription model's details, which needs a valid key and costs nothing.
pub(super) async fn check_key(key: ApiKey) -> Result<(), Error> {
    check_key_at(REST_URL, key).await
}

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
    let retry_after = header_retry_after(
        response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()),
    );
    let body = response
        .bytes()
        .await
        .map_err(|err| reqwest_network_error("check", err))?;
    Err(http_error(
        "check",
        status.as_u16(),
        &status.to_string(),
        retry_after,
        &body,
    ))
}

/// Sends the whole recording once the user stops talking.
pub(super) async fn transcribe(
    request: &Request,
    audio: UnboundedReceiver<Chunk>,
) -> Result<String, Error> {
    batch_at(REST_URL, request, audio).await
}

async fn batch_at(
    base_url: &str,
    request: &Request,
    mut audio: UnboundedReceiver<Chunk>,
) -> Result<String, Error> {
    // Drop PCM, WAV, and JSON Value before awaiting network I/O.
    let req = {
        let mut pcm = Vec::new();
        while let Some(chunk) = audio.recv().await {
            pcm.extend_from_slice(&chunk);
        }
        if pcm.is_empty() {
            return Ok(String::new());
        }
        let api_key = api_key_header(&request.key)?;
        let audio_bytes = pcm.len();
        let wav = audio::wav(&pcm);
        drop(pcm);
        let wav_bytes = wav.len();
        let payload = batch_body(request, &wav);
        drop(wav);
        tracing::debug!(
            model = request.model,
            audio_bytes,
            wav_bytes,
            "sending Gemini batch request"
        );
        CLIENT
            .post(format!("{base_url}/{}:generateContent", request.model))
            .header("x-goog-api-key", api_key)
            .json(&payload)
            .build()
            .map_err(|err| reqwest_network_error("request", err))?
    };
    let start = Instant::now();
    let response = CLIENT
        .execute(req)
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
        let _ = write!(prompt, " These names and terms may come up: {terms}.");
    }
    prompt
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

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::super::errors::format_reqwest_error;
    use super::super::test_support::{
        audio_channel, install_crypto_provider, spawn_http_once, test_request,
    };
    use super::{CLIENT, GenerateReply, TRANSCRIBE_MODEL, batch_at, check_key_at, prompt};
    use crate::keys::ApiKey;
    use crate::provider::{Error, Request};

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

    #[tokio::test]
    async fn check_key_sends_the_key_and_reports_a_bad_one() {
        install_crypto_provider();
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
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        drop(listener);
        let url = format!("http://{addr}/v1beta/secret-path?key=do-not-leak");
        let err = CLIENT
            .post(url)
            .send()
            .await
            .expect_err("closed port must fail");
        let formatted = format_reqwest_error(err);
        assert!(!formatted.contains("secret-path"), "got {formatted}");
        assert!(!formatted.contains("do-not-leak"), "got {formatted}");
        assert!(
            formatted.contains(':'),
            "expected source chain in {formatted}"
        );
    }

    #[tokio::test]
    async fn batch_flash_models_set_thinking_level_and_prompt() {
        for (model, expected_thinking) in [
            ("gemini-3.8-flash", "low"),
            ("gemini-3.5-flash-lite", "minimal"),
        ] {
            let (url, handle) = spawn_http_once(
                "200 OK",
                r#"{"candidates":[{"content":{"parts":[{"text":" Flash reply. "}]}}]}"#,
            )
            .await;
            let mut req = test_request(model, "flash-key", true);
            req.languages = vec!["en-US".into()];
            req.vocabulary = vec!["Typeaway".into()];

            let text = batch_at(&url, &req, audio_channel(vec![vec![1, 2, 3, 4]]))
                .await
                .expect("flash batch request succeeded");
            assert_eq!(text, "Flash reply.");

            let raw_req = handle.await.expect("server");
            assert!(raw_req.starts_with(&format!("POST /{model}:generateContent ")));
            let (_, body_str) = raw_req.split_once("\r\n\r\n").expect("http request body");
            let body: serde_json::Value =
                serde_json::from_str(body_str).expect("valid JSON request body");
            assert_eq!(
                body.pointer("/generationConfig/thinkingConfig/thinkingLevel")
                    .and_then(serde_json::Value::as_str),
                Some(expected_thinking)
            );
            assert_eq!(
                body.pointer("/generationConfig/temperature"),
                Some(&serde_json::json!(0))
            );
            assert!(
                body.pointer("/generationConfig/audioTranscriptionConfig")
                    .is_none()
            );
            let prompt_text = body
                .pointer("/contents/0/parts/0/text")
                .and_then(serde_json::Value::as_str)
                .expect("prompt text part");
            assert!(prompt_text.contains("Clean it up:"));
            assert!(prompt_text.contains("The speech is in English (US)."));
            assert!(prompt_text.contains("may come up: Typeaway."));
            assert_eq!(
                body.pointer("/contents/0/parts/1/inlineData/mimeType")
                    .and_then(serde_json::Value::as_str),
                Some("audio/wav")
            );
        }
    }

    #[tokio::test]
    async fn batch_malformed_ok_json_returns_protocol_error() {
        let (url, handle) = spawn_http_once("200 OK", "{not valid json").await;
        let err = batch_at(
            &url,
            &test_request(TRANSCRIBE_MODEL, "key", true),
            audio_channel(vec![vec![1, 2]]),
        )
        .await
        .expect_err("malformed 200 OK JSON must fail");
        assert!(
            matches!(err, Error::Protocol(ref p) if p == "Gemini"),
            "got {err:?}"
        );
        handle.await.expect("server");
    }
}
