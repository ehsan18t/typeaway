use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

use super::ws::{self, ActivityKind, ServerMessage, connect_socket, receive, send, send_audio};
use super::{SETUP_TIMEOUT, elapsed_ms, transcription_config};
use crate::audio::{self, Chunk};
use crate::provider::{Error, Formatting, Request};

const ACTIVITY_END_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) async fn run(
    request: &Request,
    audio: UnboundedReceiver<Chunk>,
    on_interim: &impl Fn(String),
) -> Result<String, Error> {
    run_at(ws::URL, request, audio, on_interim, ACTIVITY_END_TIMEOUT).await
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

    let mut transcript = Transcript::new(matches!(request.formatting, Formatting::Auto));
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
                transcript.apply(message?, true, on_interim);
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
        while !transcript.apply(receive(&mut socket, "finish").await?, false, on_interim) {}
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
    fn apply(
        &mut self,
        message: ServerMessage,
        streaming: bool,
        on_interim: &impl Fn(String),
    ) -> bool {
        if let Some(content) = message.server_content {
            let mut showed_interim = false;
            if let Some(interim) = content.interim_input_transcription {
                let nonempty = !interim.text.trim().is_empty();
                self.heard |= nonempty;
                showed_interim = nonempty;
                on_interim(interim.text);
            }
            if let Some(segment) = content.input_transcription {
                if self.cumulative {
                    self.text = segment.text;
                } else {
                    self.text.push_str(&segment.text);
                }
                if streaming && !showed_interim && (!self.cumulative || self.heard) {
                    if self.text.trim().is_empty() {
                        if self.cumulative {
                            on_interim(String::new());
                        }
                    } else {
                        on_interim(self.text.clone());
                    }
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
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    use super::super::LIVE_MODEL;
    use super::super::test_support::{
        END, audio_channel, final_text, spawn_http_once, test_request,
    };
    use super::super::ws::ServerMessage;
    use super::{Transcript, run_at};
    use crate::provider::{Error, Formatting};

    const INTERIM: &str = r#"{"serverContent":{"interimInputTranscription":{"text":"Hel"}}}"#;

    fn apply(transcript: &mut Transcript, json: &str) -> bool {
        let message: ServerMessage = serde_json::from_str(json).expect("valid test message");
        transcript.apply(message, false, &|_| {})
    }

    #[test]
    fn mid_stream_final_replaces_stale_interim_without_exposing_silence_replies() {
        let mut t = Transcript::new(true);
        let seen = Mutex::new(Vec::new());
        let push = |text: String| seen.lock().expect("lock").push(text);

        // A SMART silence reply with no prior interim must not surface in the pill.
        let silence: ServerMessage =
            serde_json::from_str(&final_text("I'm ready to help!")).expect("valid");
        t.apply(silence, true, &push);
        assert!(seen.lock().expect("lock").is_empty());

        // Once speech was heard, a mid-stream SMART final immediately replaces a stale interim.
        let interim: ServerMessage = serde_json::from_str(INTERIM).expect("valid");
        t.apply(interim, true, &push);
        let corrected: ServerMessage =
            serde_json::from_str(&final_text("Hello world.")).expect("valid");
        t.apply(corrected, true, &push);
        assert_eq!(
            seen.lock().expect("lock").as_slice(),
            ["Hel", "Hello world."]
        );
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
    fn cleared_smart_transcript_clears_pill_during_streaming() {
        let seen = Mutex::new(Vec::new());
        let push = |text: String| seen.lock().expect("lock").push(text);
        let parse = |raw: &str| serde_json::from_str::<ServerMessage>(raw).expect("valid");

        // Silence withdrawal before any speech must not touch the pill.
        let mut t = Transcript::new(true);
        t.apply(
            parse(r#"{"serverContent":{"inputTranscription":{}}}"#),
            true,
            &push,
        );
        assert!(seen.lock().expect("lock").is_empty());

        // Withdrawing previously shown cumulative SMART text clears the pill immediately.
        t.apply(parse(INTERIM), true, &push);
        t.apply(parse(&final_text("scratch")), true, &push);
        t.apply(
            parse(r#"{"serverContent":{"inputTranscription":{}}}"#),
            true,
            &push,
        );
        assert_eq!(
            seen.lock().expect("lock").as_slice(),
            ["Hel", "scratch", ""]
        );

        // Whitespace-only SMART withdrawal directly after interim also clears the pill.
        seen.lock().expect("lock").clear();
        let mut direct = Transcript::new(true);
        direct.apply(parse(INTERIM), true, &push);
        direct.apply(
            parse(r#"{"serverContent":{"inputTranscription":{"text":"   "}}}"#),
            true,
            &push,
        );
        assert_eq!(seen.lock().expect("lock").as_slice(), ["Hel", ""]);

        // Empty VERBATIM segments do not emit synthetic empty clears.
        seen.lock().expect("lock").clear();
        let mut verbatim = Transcript::new(false);
        verbatim.apply(
            parse(r#"{"serverContent":{"inputTranscription":{}}}"#),
            true,
            &push,
        );
        assert!(seen.lock().expect("lock").is_empty());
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
            &test_request(LIVE_MODEL, "secret-live-key", Formatting::Auto),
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
            &test_request(LIVE_MODEL, "secret", Formatting::Auto),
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
            &test_request(LIVE_MODEL, "bad\nkey", Formatting::Auto),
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
            &test_request(LIVE_MODEL, "secret", Formatting::Auto),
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
                &test_request(LIVE_MODEL, "secret", Formatting::Auto),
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
            matches!(empty_1008, Error::Refused(ref msg) if msg.contains("1008")),
            "got {empty_1008:?}"
        );
        server.await.expect("server");

        let (unsupported_1003, server) =
            run_close_case(CloseCode::Unsupported, "Unsupported payload").await;
        assert!(
            matches!(unsupported_1003, Error::Refused(ref msg) if msg.contains("1003")),
            "got {unsupported_1003:?}"
        );
        server.await.expect("server");

        let (invalid_1007, server) = run_close_case(CloseCode::Invalid, "Invalid JSON").await;
        assert!(
            matches!(invalid_1007, Error::Refused(ref msg) if msg.contains("1007")),
            "got {invalid_1007:?}"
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
            &test_request(LIVE_MODEL, "secret", Formatting::Auto),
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
            &test_request(LIVE_MODEL, "secret", Formatting::Auto),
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
    async fn live_custom_formatting_streams_verbatim_segments() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("handshake");
            let setup_msg = ws.next().await.expect("setup").expect("msg");
            let setup: serde_json::Value =
                serde_json::from_str(setup_msg.to_text().expect("text")).expect("json");
            assert_eq!(
                setup
                    .pointer("/setup/inputAudioTranscription/mode")
                    .and_then(serde_json::Value::as_str),
                Some("VERBATIM")
            );
            ws.send(Message::Text(r#"{"setupComplete":{}}"#.into()))
                .await
                .expect("setupComplete");
            while let Some(Ok(msg)) = ws.next().await {
                if msg.to_text().is_ok_and(|t| t.contains("activityEnd")) {
                    break;
                }
            }
            ws.send(Message::Text(final_text("um hello ").into()))
                .await
                .expect("seg 1");
            ws.send(Message::Text(final_text("world").into()))
                .await
                .expect("seg 2");
            ws.send(Message::Text(END.into())).await.expect("end");
            ws.close(None).await.ok();
        });

        let text = run_at(
            &format!("ws://{addr}"),
            &test_request(
                LIVE_MODEL,
                "secret",
                Formatting::Custom("Remove fillers.".into()),
            ),
            audio_channel(vec![vec![1, 2]]),
            &|_| {},
            Duration::from_secs(2),
        )
        .await
        .expect("live custom verbatim");
        assert_eq!(text, "um hello world");
        server.await.expect("server");
    }
}
