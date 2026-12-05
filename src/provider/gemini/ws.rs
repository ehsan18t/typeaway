use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::{SinkExt as _, StreamExt as _};
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use super::errors::{
    close_error, header_retry_after, http_error, protocol_error, ws_network_error,
};
use super::{CONNECT_TIMEOUT, Transcription, api_key_header, elapsed_ms};
use crate::keys::ApiKey;
use crate::provider::Error;

pub(super) const URL: &str = "wss://generativelanguage.googleapis.com/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ServerMessage {
    pub(super) setup_complete: Option<IgnoredAny>,
    pub(super) server_content: Option<ServerContent>,
    pub(super) voice_activity: Option<VoiceActivity>,
    pub(super) go_away: Option<GoAway>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GoAway {
    pub(super) time_left: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ServerContent {
    pub(super) input_transcription: Option<Transcription>,
    pub(super) interim_input_transcription: Option<Transcription>,
    pub(super) output_transcription: Option<Transcription>,
    pub(super) turn_complete: Option<bool>,
    pub(super) generation_complete: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub(super) struct VoiceActivity {
    #[serde(rename = "type")]
    pub(super) kind: ActivityKind,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(super) enum ActivityKind {
    ActivityStart,
    ActivityEnd,
    #[serde(other)]
    Other,
}

pub(super) async fn connect_socket(url: &str, key: &ApiKey) -> Result<Socket, Error> {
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

pub(super) async fn send_audio(
    socket: &mut Socket,
    chunk: &[u8],
    stage: &'static str,
) -> Result<(), Error> {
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

pub(super) async fn send(
    socket: &mut Socket,
    message: &Value,
    stage: &'static str,
) -> Result<(), Error> {
    tokio::time::timeout(
        SEND_TIMEOUT,
        socket.send(Message::text(message.to_string())),
    )
    .await
    .map_err(|_| {
        tracing::warn!(stage, "Gemini WebSocket send timed out");
        Error::Network("Gemini".into())
    })?
    .map_err(|err| ws_network_error(stage, &err))
}

pub(super) async fn receive(
    socket: &mut Socket,
    stage: &'static str,
) -> Result<ServerMessage, Error> {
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
