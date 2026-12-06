//! Speech-to-text providers. Adding one takes a module here and an entry in [`ALL`]; Settings and
//! the controller work from that list.

mod gemini;

use futures_util::future::BoxFuture;
use tokio::sync::mpsc::{self, UnboundedReceiver};

use crate::audio::Chunk;
use crate::keys::ApiKey;

/// Every provider, in the order Settings lists them. The first is the default.
pub static ALL: &[&dyn Provider] = &[&gemini::Gemini];

pub trait Provider: Sync {
    /// Stable id, used in the settings file and as the keychain account.
    fn id(&self) -> &'static str;
    fn name(&self) -> &'static str;
    /// Where to get a key, shown under the key field.
    fn key_hint(&self) -> &'static str;
    /// Where first-run setup sends someone who has no key yet.
    fn key_source(&self) -> KeySource;
    /// The models Settings offers. The first is the default.
    fn models(&self) -> &'static [Model];
    /// Translation models Settings offers for live captions. Empty if unsupported.
    fn translate_models(&self) -> &'static [Model] {
        &[]
    }
    /// Asks the provider whether it accepts `key`, without sending any audio.
    fn check_key(&self, key: ApiKey) -> BoxFuture<'static, Result<(), Error>>;
    /// Streams `audio` until its sender is dropped and returns the final transcript.
    /// `on_interim` receives live, not-yet-final text.
    fn transcribe(
        &self,
        request: Request,
        audio: UnboundedReceiver<Chunk>,
        on_interim: OnInterim,
    ) -> BoxFuture<'static, Result<String, Error>>;
    /// Streams `audio` continuously for live captions or live translation until `audio` closes.
    fn stream_captions(
        &self,
        _request: CaptionRequest,
        _audio: UnboundedReceiver<CaptionAudio>,
        _on_update: OnCaptionUpdate,
    ) -> BoxFuture<'static, Result<(), Error>> {
        let name = self.name();
        Box::pin(std::future::ready(Err(Error::Refused(format!(
            "{name} doesn't support live captions"
        )))))
    }
}

impl dyn Provider {
    /// The model with this id, or the default for an empty or unknown id.
    pub fn model(&self, id: &str) -> &'static Model {
        let models = self.models();
        models.iter().find(|m| m.id == id).unwrap_or(&models[0])
    }

    /// The translation model with this id, or the default for an empty or unknown id.
    pub fn translate_model(&self, id: &str) -> Option<&'static Model> {
        let models = self.translate_models();
        models
            .iter()
            .find(|m| m.id == id)
            .or_else(|| models.first())
    }
}

#[derive(Clone, Copy)]
pub struct KeySource {
    /// The link's text.
    pub label: &'static str,
    pub url: &'static str,
    /// What to do on that page.
    pub steps: &'static str,
}

pub struct Model {
    pub id: &'static str,
    pub name: &'static str,
    /// Streams text while the user speaks; otherwise the whole recording is sent at the end.
    pub live: bool,
}

impl Model {
    /// What sets the model apart, shown on hover where it's picked.
    pub fn note(&self) -> Option<&'static str> {
        self.live.then_some("Streams words as you speak.")
    }
}

pub type OnInterim = Box<dyn Fn(String) + Send + Sync>;
pub type OnCaptionUpdate = Box<dyn Fn(CaptionUpdate) + Send + Sync>;

/// How a provider cleans up dictated text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Formatting {
    /// Verbatim: keep every word as spoken.
    Off,
    /// Built-in smart cleanup (e.g. Gemini `SMART` mode).
    Auto,
    /// Transcribe verbatim and apply the user's non-empty formatting rules.
    Custom(String),
}

impl Formatting {
    /// Static tag for structured logs; never includes user rules.
    pub fn tag(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::Custom(_) => "custom",
        }
    }
}

pub struct Request {
    pub key: ApiKey,
    pub model: &'static str,
    pub formatting: Formatting,
    pub languages: Vec<String>,
    pub vocabulary: Vec<String>,
}

/// One chunk of system audio sent to a live-captions provider, paired with whether the
/// pre-gain capture was audible.
#[derive(Debug, Clone)]
pub struct CaptionAudio {
    pub pcm: Chunk,
    pub audible: bool,
}

#[derive(Debug, Clone)]
pub enum CaptionMode {
    Transcribe {
        languages: Vec<String>,
        vocabulary: Vec<String>,
    },
    Translate {
        model: &'static str,
        target_language: String,
    },
}

pub struct CaptionRequest {
    pub key: ApiKey,
    pub mode: CaptionMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptionUpdate {
    /// Current connection's finalized text and in-progress interim text.
    Live { committed: String, interim: String },
    /// Finished text from a connection that rolled over or dropped; appended once to the session.
    SegmentDone(String),
    /// Transient status notice (e.g. reconnecting or skipped audio), or `None` once cleared.
    Notice(Option<String>),
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("key rejected by {0}")]
    AuthRejected(String),
    #[error("{}", rate_limit_message(*retry_after))]
    RateLimited { retry_after: Option<u64> },
    #[error("quota used up")]
    QuotaExceeded,
    #[error("can't reach {0}")]
    Network(String),
    #[error("{0}")]
    Refused(String),
    #[error("{0}")]
    Closed(String),
    /// The provider ended a session that had heard nothing for a while. Nothing is wrong: live
    /// captions reconnect once there's sound again.
    #[error("the session ended after a long silence")]
    Idle,
    #[error("unexpected reply from {0}")]
    Protocol(String),
}

impl Error {
    /// Static tag for structured logs; never includes server-provided text.
    pub fn category(&self) -> &'static str {
        match self {
            Self::AuthRejected(_) => "auth_rejected",
            Self::RateLimited { .. } => "rate_limited",
            Self::QuotaExceeded => "quota_exceeded",
            Self::Network(_) => "network",
            Self::Refused(_) => "refused",
            Self::Closed(_) => "closed",
            Self::Idle => "idle",
            Self::Protocol(_) => "protocol",
        }
    }
}

fn rate_limit_message(retry_after: Option<u64>) -> String {
    match retry_after {
        Some(seconds) => format!("rate limited — try again in {seconds} s"),
        None => "rate limited — try again shortly".into(),
    }
}

/// Every recorded chunk comes back even on failure, so the dictation can be retried.
pub struct Outcome {
    pub audio: Vec<u8>,
    pub result: Result<String, Error>,
}

/// The provider with this id. An id that no longer exists (say, from an older version's settings)
/// gets the default.
pub fn find(id: &str) -> &'static dyn Provider {
    ALL.iter().copied().find(|p| p.id() == id).unwrap_or(ALL[0])
}

/// Runs `provider` on `audio`, keeping a copy of the audio for Retry.
pub async fn transcribe(
    provider: &'static dyn Provider,
    request: Request,
    mut audio: UnboundedReceiver<Chunk>,
    on_interim: OnInterim,
) -> Outcome {
    let (forward, forwarded) = mpsc::unbounded_channel();
    let transcription = provider.transcribe(request, forwarded, on_interim);
    tokio::pin!(transcription);
    let mut kept = Vec::new();
    loop {
        tokio::select! {
            chunk = audio.recv() => match chunk {
                Some(chunk) => {
                    kept.extend_from_slice(&chunk);
                    // Fails only once the provider has finished, which the other branch handles.
                    forward.send(chunk).ok();
                }
                None => break,
            },
            result = &mut transcription => return Outcome { audio: kept, result },
        }
    }
    // Closing the provider's audio channel ends its turn.
    drop(forward);
    Outcome {
        audio: kept,
        result: transcription.await,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures_util::FutureExt as _;
    use futures_util::future::BoxFuture;
    use tokio::sync::mpsc::{self, UnboundedReceiver};

    use super::{Error, Formatting, KeySource, Model, OnInterim, Provider, Request, transcribe};
    use crate::audio::Chunk;
    use crate::keys::ApiKey;

    /// Counts the bytes it receives, or fails straight away.
    struct Fake {
        fail: bool,
    }

    impl Provider for Fake {
        fn id(&self) -> &'static str {
            "fake"
        }
        fn name(&self) -> &'static str {
            "Fake"
        }
        fn key_hint(&self) -> &'static str {
            ""
        }
        fn key_source(&self) -> KeySource {
            KeySource {
                label: "",
                url: "",
                steps: "",
            }
        }
        fn models(&self) -> &'static [Model] {
            &[]
        }
        fn check_key(&self, _: ApiKey) -> BoxFuture<'static, Result<(), Error>> {
            async { Ok(()) }.boxed()
        }
        fn transcribe(
            &self,
            _: Request,
            mut audio: UnboundedReceiver<Chunk>,
            _: OnInterim,
        ) -> BoxFuture<'static, Result<String, Error>> {
            let fail = self.fail;
            async move {
                if fail {
                    return Err(Error::Closed("down".into()));
                }
                let mut bytes = 0;
                while let Some(chunk) = audio.recv().await {
                    bytes += chunk.len();
                }
                Ok(bytes.to_string())
            }
            .boxed()
        }
    }

    fn request() -> Request {
        Request {
            key: ApiKey::new(String::new()),
            model: "",
            formatting: Formatting::Off,
            languages: Vec::new(),
            vocabulary: Vec::new(),
        }
    }

    #[tokio::test]
    async fn keeps_all_audio_and_ends_the_turn() {
        static PROVIDER: Fake = Fake { fail: false };
        let (chunks, audio) = mpsc::unbounded_channel();
        for chunk in [vec![1, 2], vec![3]] {
            chunks.send(chunk).expect("open");
        }
        drop(chunks);
        let outcome = transcribe(&PROVIDER, request(), audio, Box::new(|_| {})).await;
        assert_eq!(outcome.audio, [1, 2, 3]);
        assert_eq!(outcome.result.expect("transcribed"), "3");
    }

    #[tokio::test]
    async fn early_failure_does_not_wait_for_recording_to_stop() {
        static PROVIDER: Fake = Fake { fail: true };
        let (_recording, audio) = mpsc::unbounded_channel();
        let outcome = tokio::time::timeout(
            Duration::from_secs(1),
            transcribe(&PROVIDER, request(), audio, Box::new(|_| {})),
        )
        .await
        .expect("returned while still recording");
        assert!(outcome.result.is_err());
    }

    #[test]
    fn error_messages_match_spec() {
        assert_eq!(
            Error::AuthRejected("Gemini".into()).to_string(),
            "key rejected by Gemini"
        );
        assert_eq!(
            Error::RateLimited {
                retry_after: Some(16)
            }
            .to_string(),
            "rate limited — try again in 16 s"
        );
        assert_eq!(
            Error::RateLimited { retry_after: None }.to_string(),
            "rate limited — try again shortly"
        );
        assert_eq!(Error::QuotaExceeded.to_string(), "quota used up");
        assert_eq!(
            Error::Network("Gemini".into()).to_string(),
            "can't reach Gemini"
        );
        assert_eq!(Error::Refused("refused".into()).to_string(), "refused");
        assert_eq!(Error::Closed("closed".into()).to_string(), "closed");
        assert_eq!(
            Error::Protocol("Gemini".into()).to_string(),
            "unexpected reply from Gemini"
        );
    }

    #[test]
    fn error_categories_are_static_tags() {
        let sentinel = "SERVER_SECRET_TEXT";
        let cases = [
            (Error::AuthRejected(sentinel.into()), "auth_rejected"),
            (
                Error::RateLimited {
                    retry_after: Some(10),
                },
                "rate_limited",
            ),
            (Error::RateLimited { retry_after: None }, "rate_limited"),
            (Error::QuotaExceeded, "quota_exceeded"),
            (Error::Network(sentinel.into()), "network"),
            (Error::Refused(sentinel.into()), "refused"),
            (Error::Closed(sentinel.into()), "closed"),
            (Error::Protocol(sentinel.into()), "protocol"),
        ];
        for (err, expected) in cases {
            let category = err.category();
            assert_eq!(category, expected);
            assert!(!category.contains(sentinel));
        }
    }
}
