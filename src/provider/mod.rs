//! Speech-to-text providers. Adding one takes a module here and an entry in [`ALL`]; Settings and
//! the controller work from that list.

mod gemini;

use futures_util::future::BoxFuture;
use tokio::sync::mpsc::{self, UnboundedReceiver};

use crate::audio::Chunk;
use crate::keys::ApiKey;

/// Built-in smart formatting rules. Immutable: always used by general batch models in `Auto` mode
/// and copied into `Config::formatting_rules` as a starting template when first switching to
/// `Custom`.
pub const DEFAULT_FORMATTING_RULES: &str = r#"Rewrite spoken dictation into the clean, natural message the speaker would have typed by hand.

CORE REWRITE RULES
1. Keep 100% of the substance and tone: preserve every requirement, detail, edge case, reason, condition, number, name, hedge ("I think", "probably", "not sure"), question, and the speaker's natural voice (whether casual or formal). Never formalize into corporate or robotic language.
2. Cut spoken noise and scaffolding: remove fillers (um, uh, like, you know, I mean, basically, actually, right?), stutters, false starts, and empty verbal framing ("the thing is", "here's the thing", "and stuff like that", "and things like that", "so yeah, that's about it", "you know what I'm trying to say"). Drop trailing "Okay, so" or "Yeah, so" noise unless it carries meaning ("Okay, let's do it", "No, don't touch that").
3. Fix grammar errors: fix subject-verb agreement, tense and modal slips, question word order, missing articles and prepositions, awkward verb patterns, and uncountable plurals while keeping the speaker's natural tone.
4. Tighten and deduplicate: when the speaker thinks out loud and repeats the same point in slightly different words, merge it into one clear, crisp statement that keeps every distinct detail. Rewrite clunky spoken sentences into natural, idiomatic typed prose without changing meaning or adding ideas.
5. Resolve self-corrections cleanly: whenever the speaker backtracks ("sorry, I mean...", "not X, I mean Y", "X, no, Y", "two, actually three", "scratch that"), delete the discarded phrase and the correction words, keeping only what they intended.
6. Multilingual speech: if the speaker mixes languages, keep words in the languages spoken without translating them.

FORMATTING AND OUTPUT HYGIENE
- Punctuation (English and Latin text): use regular hyphen "-", straight quotes "'" and '"', and normal spaces. Avoid em dashes, en dashes, semicolons, and curly quotes; split clauses with periods, commas, parentheses, or colons instead. Keep native punctuation (such as ।, 。, or ؟) in non-Latin scripts.
- Normal paragraphs: group related sentences into regular paragraphs rather than putting every sentence on a new line. Start a new paragraph only on a clear topic shift.
- Lists: use a flat markdown list ("1." when ordered or counted, "-" otherwise) when the speaker enumerates ("first... second...", "three things") or gives 3 or more separate items in a row. Keep lead-in text above and closing text below as prose, without inventing bold labels or headings.
- Minimal Markdown: use only list markers, plus backticks for explicit filenames, CLI flags, or commands (or when dictated). No bold, italics, headings, or tables unless requested.
- Numbers: use digits for counts, quantities, sizes, percentages, ports, versions, and durations (5 minutes, 3 items, 10%, $5, port 3000). Keep natural idioms as words ("one by one", "first").
- Spoken formatting commands ("new paragraph", "as a list", "in backticks", "comma", "question mark") become their effect and the command words disappear.

EXAMPLES

<example>
Spoken: yeah that's fine but i would suggest you to not start with it i would suggest you to create a detailed plan about what we want to do i want to review it you don't have to like add the code changes and stuff like that because doing that is basically you know like doing the changes itself but that's not what i'm looking for i want a pretty detailed plan but not exactly the code level you can add code chunk if needed only if needed not something mandatory yeah we don't need that but the plan should be like all the business rules and things like that why we're even trying to do it what's the point stuff like that
Output:
That's fine, but don't start implementing yet. Create a detailed plan of what we want to do so I can review it first. Keep it out of the code level since adding code changes is basically doing the work itself. Only include code snippets if strictly necessary. Cover all the business rules, goals, and why we're doing this.
</example>

<example>
Spoken: okay so there are two type of okay not exactly two i'd say maybe three things first one is update the header logo not exactly logo i mean the button second is check the dialog that is getting cropped and third remove the backup branches from the repo can you fix all of these
Output:
There are 3 things to handle:
1. Update the header button.
2. Check the dialog that is getting cropped.
3. Remove the backup branches from the repo.

Can you fix all of these?
</example>"#;

/// Result of a completed transcription, plus an optional non-fatal notice (e.g. when a secondary
/// formatting pass failed and raw verbatim text was kept).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcribed {
    pub text: String,
    pub notice: Option<String>,
}

impl From<String> for Transcribed {
    fn from(text: String) -> Self {
        Self { text, notice: None }
    }
}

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
    /// Secondary model used to apply `Formatting::Custom` rules for `model_id`, if any.
    /// Returns `None` when `model_id` applies custom rules directly in its own prompt.
    fn format_model_for(&self, _model_id: &str) -> Option<&'static Model> {
        None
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
    ) -> BoxFuture<'static, Result<Transcribed, Error>>;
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
    /// Approximate free-tier rate limits shown in model pickers and tooltips.
    pub free_limit: Option<&'static str>,
}

impl Model {
    /// Summary shown under Settings' model picker and on hover in Home's footer.
    pub fn note(&self) -> Option<String> {
        match (self.live, self.free_limit) {
            (true, Some(limit)) => Some(format!("Streams as you speak · Free tier: {limit}")),
            (true, None) => Some("Streams words as you speak.".into()),
            (false, Some(limit)) => Some(format!("Free tier: {limit}")),
            (false, None) => None,
        }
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
    pub result: Result<Transcribed, Error>,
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

    use super::{
        Error, Formatting, KeySource, Model, OnInterim, Provider, Request, Transcribed, transcribe,
    };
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
        ) -> BoxFuture<'static, Result<Transcribed, Error>> {
            let fail = self.fail;
            async move {
                if fail {
                    return Err(Error::Closed("down".into()));
                }
                let mut bytes = 0;
                while let Some(chunk) = audio.recv().await {
                    bytes += chunk.len();
                }
                Ok(Transcribed::from(bytes.to_string()))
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
        assert_eq!(
            outcome.result.expect("transcribed"),
            Transcribed::from("3".to_owned())
        );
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
