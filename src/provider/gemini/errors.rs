use std::error::Error as _;
use std::fmt::Write as _;

use serde::Deserialize;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use crate::provider::Error;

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

pub(super) fn http_error(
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

pub(super) fn header_retry_after(value: Option<&str>) -> Option<u64> {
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

pub(super) fn close_error(stage: &'static str, frame: Option<CloseFrame>) -> Error {
    let Some(frame) = frame else {
        tracing::warn!(stage, category = "closed", "Gemini WebSocket closed");
        return Error::Closed("Gemini ended the session: no reason given".into());
    };
    let code = u16::from(frame.code);
    let err = classify_close_frame(&frame, code);
    if matches!(err, Error::Idle) {
        tracing::debug!(stage, "Gemini closed the idle session");
    } else {
        tracing::warn!(
            stage,
            category = err.category(),
            close_code = ?code,
            "Gemini WebSocket closed"
        );
    }
    err
}

fn classify_close_frame(frame: &CloseFrame, code: u16) -> Error {
    let reason = frame.reason.trim();
    if frame.code == CloseCode::Policy {
        let lower = reason.to_ascii_lowercase();
        // Seen live: "Session closed due to client inactivity", two minutes after the last audio.
        if lower.contains("inactivity") {
            return Error::Idle;
        }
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
    let message = if reason.is_empty() {
        format!("Gemini ended the session (code {code})")
    } else {
        format!("Gemini ended the session (code {code}): {reason}")
    };
    if matches!(
        frame.code,
        CloseCode::Policy | CloseCode::Unsupported | CloseCode::Invalid
    ) {
        Error::Refused(message)
    } else {
        Error::Closed(message)
    }
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

pub(super) fn format_reqwest_error(err: reqwest::Error) -> String {
    let err = err.without_url();
    let mut out = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        let _ = write!(out, ": {cause}");
        source = cause.source();
    }
    out
}

pub(super) fn reqwest_network_error(stage: &'static str, err: reqwest::Error) -> Error {
    let is_timeout = err.is_timeout();
    let is_connect = err.is_connect();
    let error = format_reqwest_error(err);
    tracing::warn!(
        stage,
        is_timeout,
        is_connect,
        %error,
        "Gemini network error"
    );
    Error::Network("Gemini".into())
}

pub(super) fn ws_network_error(stage: &'static str, err: &tungstenite::Error) -> Error {
    tracing::warn!(stage, error = %err, "Gemini network error");
    Error::Network("Gemini".into())
}

pub(super) fn protocol_error(stage: &'static str, err: &serde_json::Error) -> Error {
    tracing::warn!(
        stage,
        category = ?err.classify(),
        line = err.line(),
        column = err.column(),
        "unexpected reply from Gemini"
    );
    Error::Protocol("Gemini".into())
}

#[cfg(test)]
mod tests {
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    use super::{close_error, header_retry_after, http_error, parse_retry_delay};
    use crate::provider::Error;

    #[test]
    fn http_429_uses_retry_after_fallback_and_prefers_retry_info() {
        let fallback = http_error("response", 429, "429 Too Many Requests", Some(12), b"{}");
        assert!(
            matches!(
                fallback,
                Error::RateLimited {
                    retry_after: Some(12)
                }
            ),
            "got {fallback:?}"
        );

        let body = br#"{
            "error": {
                "message": "Rate limit exceeded",
                "details": [
                    {
                        "@type": "type.googleapis.com/google.rpc.RetryInfo",
                        "retryDelay": "3.2s"
                    }
                ]
            }
        }"#;
        let preferred = http_error("response", 429, "429 Too Many Requests", Some(12), body);
        assert!(
            matches!(
                preferred,
                Error::RateLimited {
                    retry_after: Some(4)
                }
            ),
            "got {preferred:?}"
        );

        assert_eq!(header_retry_after(Some(" 15 ")), Some(15));
        assert_eq!(header_retry_after(Some("0")), None);
        assert_eq!(header_retry_after(Some("invalid")), None);
        assert_eq!(header_retry_after(None), None);
    }

    #[test]
    fn parse_retry_delay_rounds_up_fractions_and_ignores_zero() {
        assert_eq!(parse_retry_delay("0.4s"), Some(1));
        assert_eq!(parse_retry_delay("1.000s"), Some(1));
        assert_eq!(parse_retry_delay("1.001s"), Some(2));
        assert_eq!(parse_retry_delay("16s"), Some(16));
        assert_eq!(parse_retry_delay("0s"), None);
        assert_eq!(parse_retry_delay("0.0s"), None);
        assert_eq!(parse_retry_delay("0.000s"), None);
        assert_eq!(parse_retry_delay("not-a-duration"), None);
    }

    #[test]
    fn http_5xx_non_json_and_empty_body_fall_back_to_body_or_status() {
        let html = http_error(
            "response",
            502,
            "502 Bad Gateway",
            None,
            b"<html><body>Bad Gateway</body></html>",
        );
        assert!(
            matches!(html, Error::Refused(ref msg) if msg.contains("<html><body>Bad Gateway</body></html>")),
            "got {html:?}"
        );

        let empty = http_error("response", 503, "503 Service Unavailable", None, b"   ");
        assert!(
            matches!(empty, Error::Refused(ref msg) if msg.contains("503 Service Unavailable")),
            "got {empty:?}"
        );
    }

    #[test]
    fn close_1008_maps_billing_and_rate_limit_reasons() {
        let billing = close_error(
            "stream",
            Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "Billing account is not active".into(),
            }),
        );
        assert!(matches!(billing, Error::QuotaExceeded), "got {billing:?}");

        for reason in [
            "Rate limit exceeded",
            "Too many requests",
            "RESOURCE_EXHAUSTED: try later",
        ] {
            let err = close_error(
                "stream",
                Some(CloseFrame {
                    code: CloseCode::Policy,
                    reason: reason.into(),
                }),
            );
            assert!(
                matches!(err, Error::RateLimited { retry_after: None }),
                "reason={reason}, got {err:?}"
            );
        }
    }

    #[test]
    fn close_error_maps_normal_internal_and_abnormal_disconnect_to_closed() {
        let normal = close_error(
            "stream",
            Some(CloseFrame {
                code: CloseCode::Normal,
                reason: "done".into(),
            }),
        );
        assert!(
            matches!(normal, Error::Closed(ref msg) if msg.contains("1000") && msg.contains("done")),
            "got {normal:?}"
        );

        let internal = close_error(
            "stream",
            Some(CloseFrame {
                code: CloseCode::Error,
                reason: "Internal error".into(),
            }),
        );
        assert!(
            matches!(internal, Error::Closed(ref msg) if msg.contains("1011") && msg.contains("Internal error")),
            "got {internal:?}"
        );

        // RFC 6455: abnormal disconnect has no wire close frame (None).
        let abnormal = close_error("stream", None);
        assert!(
            matches!(abnormal, Error::Closed(ref msg) if msg.contains("no reason given")),
            "got {abnormal:?}"
        );
    }
}
