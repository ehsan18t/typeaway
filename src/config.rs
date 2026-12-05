use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

use directories::ProjectDirs;
use gpui_kit::{App, BorrowAppContext as _, Global};
use keytap::Key;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::history::{Retention, SaveAudio};
use crate::hotkeys::Shortcut;
use crate::keys::ApiKey;
use crate::provider;

/// Live captions ship on Windows first (WASAPI loopback); Linux loopback is M2.
pub const LIVE_CAPTIONS_SUPPORTED: bool = cfg!(windows);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no home directory to store settings in")]
    NoHome,
    #[error("can't access the settings file: {0}")]
    Io(#[from] io::Error),
    #[error("the settings file is invalid: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("can't write settings: {0}")]
    Serialize(#[from] toml::ser::Error),
}

/// What the overlay shows while the user speaks. It hides once they stop; errors show either way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Overlay {
    Off,
    /// "Listening…" only.
    Status,
    /// The words as they are recognised, with a live model; otherwise like `Status`.
    #[default]
    Live,
}

impl Overlay {
    pub const ALL: [Self; 3] = [Self::Off, Self::Status, Self::Live];

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Nothing",
            Self::Status => "Just the status",
            Self::Live => "Your words as you speak",
        }
    }
}

/// Maximum duration a live captions session can run before stopping automatically.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptionsMaxDuration {
    Minutes30,
    #[default]
    Hour1,
    Hours2,
    Hours4,
}

impl CaptionsMaxDuration {
    pub const ALL: [Self; 4] = [Self::Minutes30, Self::Hour1, Self::Hours2, Self::Hours4];

    pub fn label(self) -> &'static str {
        match self {
            Self::Minutes30 => "30 minutes",
            Self::Hour1 => "1 hour",
            Self::Hours2 => "2 hours",
            Self::Hours4 => "4 hours",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Minutes30 => "30m",
            Self::Hour1 => "1h",
            Self::Hours2 => "2h",
            Self::Hours4 => "4h",
        }
    }

    pub fn duration(self) -> Duration {
        match self {
            Self::Minutes30 => Duration::from_mins(30),
            Self::Hour1 => Duration::from_hours(1),
            Self::Hours2 => Duration::from_hours(2),
            Self::Hours4 => Duration::from_hours(4),
        }
    }
}

/// How long system audio can stay silent before live captions automatically stop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SilenceTimeout {
    #[default]
    Minutes5,
    Minutes15,
    Off,
}

impl SilenceTimeout {
    pub const ALL: [Self; 3] = [Self::Minutes5, Self::Minutes15, Self::Off];

    pub fn label(self) -> &'static str {
        match self {
            Self::Minutes5 => "5 minutes",
            Self::Minutes15 => "15 minutes",
            Self::Off => "Never",
        }
    }

    pub fn duration(self) -> Option<Duration> {
        match self {
            Self::Minutes5 => Some(Duration::from_mins(5)),
            Self::Minutes15 => Some(Duration::from_mins(15)),
            Self::Off => None,
        }
    }
}

mod optional_shortcut {
    use super::{Deserialize, Deserializer, Key, Serialize, Serializer, Shortcut};

    /// Serializes `None` explicitly as `[]` so clearing the shortcut survives restarts in TOML.
    #[allow(
        clippy::ref_option,
        reason = "serde serialize_with passes &FieldType, which is &Option<Shortcut>"
    )]
    pub fn serialize<S: Serializer>(
        shortcut: &Option<Shortcut>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match shortcut {
            Some(shortcut) => shortcut.serialize(serializer),
            None => Vec::<Key>::new().serialize(serializer),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Shortcut>, D::Error> {
        let keys = Vec::<Key>::deserialize(deserializer)?;
        if keys.is_empty() {
            Ok(None)
        } else {
            Ok(Some(Shortcut::from(keys)))
        }
    }
}

fn default_captions_keys() -> Option<Shortcut> {
    LIVE_CAPTIONS_SUPPORTED.then(|| {
        Shortcut::new([Key::ControlLeft, Key::AltLeft, Key::K])
            .expect("Ctrl+Alt+K is a valid shortcut")
    })
}

#[allow(
    clippy::ref_option,
    reason = "serde skip_serializing_if passes &FieldType, which is &Option<Shortcut>"
)]
fn skip_captions_keys(_: &Option<Shortcut>) -> bool {
    // On platforms without live captions, don't write `captions_keys = []` so M2 can supply the default.
    !LIVE_CAPTIONS_SUPPORTED
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(from = "RawConfig")]
#[allow(clippy::struct_excessive_bools, reason = "flat TOML settings toggles")]
pub struct Config {
    /// A `provider::Provider` id.
    pub provider: String,
    /// A model id of that provider, or empty for its default.
    pub model: String,
    pub hold_keys: Shortcut,
    pub toggle_keys: Shortcut,
    #[serde(with = "optional_shortcut", skip_serializing_if = "skip_captions_keys")]
    pub captions_keys: Option<Shortcut>,
    pub smart: bool,
    /// BCP-47 language codes, or empty for automatic detection.
    pub languages: Vec<String>,
    /// Comma-separated terms Gemini should recognise.
    pub vocabulary: String,
    pub free_tier: bool,
    /// Target language code for translated live captions, or `None` for original language.
    pub captions_translate_to: Option<String>,
    /// Translation model id, or empty for the provider's default.
    pub translate_model: String,
    pub captions_max_duration: CaptionsMaxDuration,
    pub captions_silence_timeout: SilenceTimeout,
    /// Saved physical screen position `(x, y)` of the live captions window.
    pub captions_position: Option<(i32, i32)>,
    /// Whether the user confirmed sending meeting audio on a free-tier key.
    pub captions_free_tier_acknowledged: bool,
    /// Device id from `audio::microphones`, or empty for the system default.
    pub microphone: String,
    pub overlay: Overlay,
    /// Whether dictations are written to the history file.
    pub keep_history: bool,
    pub save_audio: SaveAudio,
    pub history_retention: Retention,
    pub debug_logging: bool,
    /// The current provider's key, loaded from the OS keychain and never written to the settings file.
    #[serde(skip)]
    pub key: Option<ApiKey>,
}

/// Deserialization helper so an explicit `languages = []` is distinguishable from a legacy config
/// that only wrote `language = "..."`.
#[derive(Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools, reason = "matches Config fields")]
struct RawConfig {
    provider: String,
    model: String,
    hold_keys: Shortcut,
    toggle_keys: Shortcut,
    #[serde(with = "optional_shortcut")]
    captions_keys: Option<Shortcut>,
    smart: bool,
    languages: Option<Vec<String>>,
    language: Option<String>,
    vocabulary: String,
    free_tier: bool,
    captions_translate_to: Option<String>,
    translate_model: String,
    captions_max_duration: CaptionsMaxDuration,
    captions_silence_timeout: SilenceTimeout,
    captions_position: Option<(i32, i32)>,
    captions_free_tier_acknowledged: bool,
    microphone: String,
    overlay: Overlay,
    keep_history: bool,
    save_audio: SaveAudio,
    history_retention: Retention,
    debug_logging: bool,
}

impl Default for RawConfig {
    fn default() -> Self {
        let d = Config::default();
        Self {
            provider: d.provider,
            model: d.model,
            hold_keys: d.hold_keys,
            toggle_keys: d.toggle_keys,
            captions_keys: d.captions_keys,
            smart: d.smart,
            languages: None,
            language: None,
            vocabulary: d.vocabulary,
            free_tier: d.free_tier,
            captions_translate_to: d.captions_translate_to,
            translate_model: d.translate_model,
            captions_max_duration: d.captions_max_duration,
            captions_silence_timeout: d.captions_silence_timeout,
            captions_position: d.captions_position,
            captions_free_tier_acknowledged: d.captions_free_tier_acknowledged,
            microphone: d.microphone,
            overlay: d.overlay,
            keep_history: d.keep_history,
            save_audio: d.save_audio,
            history_retention: d.history_retention,
            debug_logging: d.debug_logging,
        }
    }
}

impl From<RawConfig> for Config {
    fn from(raw: RawConfig) -> Self {
        let languages = match raw.languages {
            Some(list) => list,
            None => raw
                .language
                .map(|code| code.trim().to_owned())
                .filter(|code| !code.is_empty())
                .into_iter()
                .collect(),
        };
        let captions_keys = if LIVE_CAPTIONS_SUPPORTED {
            raw.captions_keys
                .filter(|k| *k != raw.hold_keys && *k != raw.toggle_keys)
        } else {
            None
        };
        let captions_translate_to = raw
            .captions_translate_to
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        Self {
            provider: raw.provider,
            model: raw.model,
            hold_keys: raw.hold_keys,
            toggle_keys: raw.toggle_keys,
            captions_keys,
            smart: raw.smart,
            languages,
            vocabulary: raw.vocabulary,
            free_tier: raw.free_tier,
            captions_translate_to,
            translate_model: raw.translate_model,
            captions_max_duration: raw.captions_max_duration,
            captions_silence_timeout: raw.captions_silence_timeout,
            captions_position: raw.captions_position,
            captions_free_tier_acknowledged: raw.captions_free_tier_acknowledged,
            microphone: raw.microphone,
            overlay: raw.overlay,
            keep_history: raw.keep_history,
            save_audio: raw.save_audio,
            history_retention: raw.history_retention,
            debug_logging: raw.debug_logging,
            key: None,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            provider: provider::ALL[0].id().into(),
            model: String::new(),
            hold_keys: Shortcut::new([Key::ControlLeft, Key::MetaLeft])
                .expect("Ctrl+Win is a valid shortcut"),
            toggle_keys: Shortcut::new([Key::ControlLeft, Key::AltLeft, Key::J])
                .expect("Ctrl+Alt+J is a valid shortcut"),
            captions_keys: default_captions_keys(),
            smart: true,
            languages: Vec::new(),
            vocabulary: String::new(),
            free_tier: true,
            captions_translate_to: None,
            translate_model: String::new(),
            captions_max_duration: CaptionsMaxDuration::default(),
            captions_silence_timeout: SilenceTimeout::default(),
            captions_position: None,
            captions_free_tier_acknowledged: false,
            microphone: String::new(),
            overlay: Overlay::default(),
            keep_history: true,
            save_audio: SaveAudio::default(),
            history_retention: Retention::default(),
            debug_logging: false,
            key: None,
        }
    }
}

impl Global for Config {}

impl Config {
    pub fn load_or_recover() -> Result<(Self, Option<String>), Error> {
        Self::load_or_recover_from(&path()?)
    }

    fn load_from(path: &Path) -> Result<Self, Error> {
        match fs::read_to_string(path) {
            Ok(text) => Ok(toml::from_str(&text)?),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err.into()),
        }
    }

    fn load_or_recover_from(path: &Path) -> Result<(Self, Option<String>), Error> {
        match Self::load_from(path) {
            Ok(config) => Ok((config, None)),
            Err(Error::Parse(err)) => {
                let rename_result = fs::rename(path, path.with_added_extension("corrupt"));
                let backup_ok = rename_result.is_ok();
                match &rename_result {
                    Ok(()) => tracing::warn!(
                        span = ?err.span(),
                        backup_ok,
                        "settings file was invalid and reset"
                    ),
                    Err(rename_err) => tracing::warn!(
                        span = ?err.span(),
                        backup_ok,
                        backup_error = %rename_err,
                        "settings file was invalid and reset"
                    ),
                }
                Ok((
                    Self::default(),
                    Some(format!("Settings file was invalid and reset ({err})")),
                ))
            }
            Err(err) => Err(err),
        }
    }

    fn save(&self) -> Result<(), Error> {
        self.save_to(&path()?)
    }

    fn save_to(&self, path: &Path) -> Result<(), Error> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_added_extension("tmp");
        fs::write(&tmp, toml::to_string(self)?)?;
        if let Err(err) = fs::rename(&tmp, path) {
            let _ = fs::remove_file(&tmp);
            return Err(err.into());
        }
        Ok(())
    }

    pub fn provider(&self) -> &'static dyn provider::Provider {
        provider::find(&self.provider)
    }

    pub fn vocabulary(&self) -> Vec<String> {
        self.vocabulary
            .split(',')
            .map(str::trim)
            .filter(|term| !term.is_empty())
            .map(String::from)
            .collect()
    }
}

/// Applies `change` to the global config and writes it to disk.
pub fn update(cx: &mut App, change: impl FnOnce(&mut Config)) {
    cx.update_global::<Config, _>(|config, _| {
        change(config);
        if let Err(err) = config.save() {
            tracing::error!("saving settings failed: {err}");
        }
    });
}

/// Updates the in-memory API key without writing `config.toml`.
pub fn set_key(cx: &mut App, key: Option<ApiKey>) {
    cx.update_global::<Config, _>(|config, _| {
        config.key = key;
    });
}

fn path() -> Result<PathBuf, Error> {
    let dirs = ProjectDirs::from("", "", "typeaway").ok_or(Error::NoHome)?;
    Ok(dirs.config_dir().join("config.toml"))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::Config;

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("typeaway-config-test-{name}"));
        fs::remove_dir_all(&dir).ok();
        dir
    }

    #[test]
    fn saves_atomically_without_leaving_temp_file() {
        let dir = test_dir("atomic-save");
        let path = dir.join("config.toml");
        let first = Config {
            smart: false,
            languages: vec!["en-US".into(), "bn-BD".into()],
            ..Config::default()
        };
        first.save_to(&path).expect("first save");
        assert!(!path.with_added_extension("tmp").exists());
        let loaded = Config::load_from(&path).expect("loads saved");
        assert!(!loaded.smart);
        assert_eq!(loaded.languages, ["en-US", "bn-BD"]);

        let second = Config {
            languages: vec!["fr-FR".into()],
            ..loaded
        };
        second.save_to(&path).expect("second save");
        assert!(!path.with_added_extension("tmp").exists());
        assert_eq!(
            Config::load_from(&path).expect("loads updated").languages,
            ["fr-FR"]
        );
    }

    #[test]
    fn legacy_language_migrates_verbatim_only_when_languages_absent() {
        let empty: Config = toml::from_str("language = \"\"\n").expect("parses empty legacy");
        assert_eq!(empty.languages, Vec::<String>::new());

        let bare: Config = toml::from_str("language = \" en \"\n").expect("parses bare legacy");
        assert_eq!(bare.languages, ["en"]);

        let regional: Config =
            toml::from_str("language = \"bn-BD\"\n").expect("parses regional legacy");
        assert_eq!(regional.languages, ["bn-BD"]);

        // Explicit Auto-detect (`languages = []`) must not be overridden by a stale `language` key.
        let explicit_auto: Config =
            toml::from_str("languages = []\nlanguage = \"en\"\n").expect("parses explicit auto");
        assert_eq!(explicit_auto.languages, Vec::<String>::new());

        // Saving drops the legacy `language` key.
        let encoded = toml::to_string(&bare).expect("serializes");
        assert!(encoded.contains("languages = [\"en\"]"));
        assert!(!encoded.contains("\nlanguage ="));
    }

    #[test]
    fn load_or_recover_backs_up_corrupt_file_and_returns_defaults() {
        let dir = test_dir("corrupt-recover");
        let path = dir.join("config.toml");
        fs::create_dir_all(&dir).expect("created");
        fs::write(&path, "not = [valid").expect("written");

        let (config, warning) = Config::load_or_recover_from(&path).expect("recovers");
        assert!(warning.is_some());
        assert_eq!(config.provider, Config::default().provider);
        assert!(!path.exists());
        assert_eq!(
            fs::read_to_string(path.with_added_extension("corrupt")).expect("backup exists"),
            "not = [valid"
        );
    }

    #[test]
    fn debug_logging_defaults_false_and_round_trips() {
        assert!(!Config::default().debug_logging);

        let legacy: Config = toml::from_str("smart = false\n").expect("parses legacy config");
        assert!(!legacy.debug_logging);

        let enabled = Config {
            debug_logging: true,
            ..Config::default()
        };
        let encoded = toml::to_string(&enabled).expect("serializes");
        let decoded: Config = toml::from_str(&encoded).expect("deserializes");
        assert!(decoded.debug_logging);
    }

    #[test]
    fn cleared_captions_shortcut_persists_and_clash_clears_on_load() {
        let cleared = Config {
            captions_keys: None,
            ..Config::default()
        };
        let encoded = toml::to_string(&cleared).expect("serializes");
        if super::LIVE_CAPTIONS_SUPPORTED {
            assert!(encoded.contains("captions_keys = []"), "got:\n{encoded}");
            let reloaded: Config = toml::from_str(&encoded).expect("reloads cleared");
            assert_eq!(reloaded.captions_keys, None);
        }

        // An upgraded config whose dictation toggle already uses Ctrl+Alt+K must not break dictation.
        let clashing: Config =
            toml::from_str("toggle_keys = [\"ControlLeft\", \"AltLeft\", \"K\"]\n")
                .expect("loads clashing upgrade");
        assert_eq!(clashing.captions_keys, None);
    }
}
