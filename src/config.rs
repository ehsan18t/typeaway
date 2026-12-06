use std::path::{Path, PathBuf};
use std::time::Duration;
use std::{fs, io};

use directories::ProjectDirs;
use gpui_kit::{App, BorrowAppContext as _, Global};
use keytap::Key;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::history::{Retention, SaveAudio, StatsRange};
use crate::hotkeys::Shortcut;
use crate::keys::ApiKey;
use crate::provider;

/// Live captions capture system audio via WASAPI loopback on Windows and `PipeWire` sink monitors
/// on Linux.
pub const LIVE_CAPTIONS_SUPPORTED: bool = cfg!(any(windows, target_os = "linux"));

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

/// How Typeaway cleans up dictated text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Formatting {
    Off,
    #[default]
    Auto,
    Custom,
}

impl Formatting {
    pub const ALL: [Self; 3] = [Self::Off, Self::Auto, Self::Custom];

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Auto => "Auto",
            Self::Custom => "Custom",
        }
    }
}

/// Colour theme preference for the window, tray menu, and overlays.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }
}

/// Surface palette family; each has paired Light and Dark themes in `assets/theme.json` and a
/// preset accent colour applied when switching palettes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Palette {
    #[default]
    #[serde(alias = "soft_graphite")]
    Graphite,
    #[serde(alias = "warm_charcoal")]
    WarmStone,
    #[serde(alias = "obsidian_neutral")]
    Neutral,
    #[serde(alias = "midnight_slate")]
    Slate,
    #[serde(alias = "deep_mineral")]
    Mineral,
}

impl Palette {
    pub const ALL: [Self; 5] = [
        Self::Graphite,
        Self::WarmStone,
        Self::Neutral,
        Self::Slate,
        Self::Mineral,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Graphite => "Graphite",
            Self::WarmStone => "Warm Stone",
            Self::Neutral => "Neutral",
            Self::Slate => "Slate",
            Self::Mineral => "Mineral",
        }
    }

    /// Name of this palette's Light or Dark entry in `assets/theme.json`.
    pub fn theme_name(self, dark: bool) -> &'static str {
        match (self, dark) {
            (Self::Graphite, true) => "Graphite Dark",
            (Self::Graphite, false) => "Graphite Light",
            (Self::WarmStone, true) => "Warm Stone Dark",
            (Self::WarmStone, false) => "Warm Stone Light",
            (Self::Neutral, true) => "Neutral Dark",
            (Self::Neutral, false) => "Neutral Light",
            (Self::Slate, true) => "Slate Dark",
            (Self::Slate, false) => "Slate Light",
            (Self::Mineral, true) => "Mineral Dark",
            (Self::Mineral, false) => "Mineral Light",
        }
    }

    /// Signature accent colour applied when switching to this palette.
    pub fn default_accent(self) -> AccentColor {
        match self {
            Self::Graphite => AccentColor::Ember,
            Self::WarmStone => AccentColor::Amber,
            Self::Neutral => AccentColor::Coral,
            Self::Slate => AccentColor::Indigo,
            Self::Mineral => AccentColor::Emerald,
        }
    }
}

/// Accent colour applied across both light and dark themes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccentColor {
    #[default]
    Ember,
    Amber,
    Coral,
    Indigo,
    Sky,
    Emerald,
}

impl AccentColor {
    pub const ALL: [Self; 6] = [
        Self::Ember,
        Self::Amber,
        Self::Coral,
        Self::Indigo,
        Self::Sky,
        Self::Emerald,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Ember => "Ember",
            Self::Amber => "Amber",
            Self::Coral => "Coral",
            Self::Indigo => "Indigo",
            Self::Sky => "Sky",
            Self::Emerald => "Emerald",
        }
    }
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
            Self::Off => "Off",
            Self::Status => "Status only",
            Self::Live => "Live text",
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
#[serde(default)]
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
    pub formatting: Formatting,
    /// User-written rules applied when `formatting` is `Formatting::Custom`.
    pub formatting_rules: String,
    /// BCP-47 language codes, or empty for automatic detection.
    pub languages: Vec<String>,
    /// Comma-separated terms Gemini should recognise.
    pub vocabulary: String,
    /// Target language code for translated live captions, or `None` for original language.
    pub captions_translate_to: Option<String>,
    /// The dictation languages picked lately, newest first; `""` is Auto-detect.
    pub recent_languages: Vec<String>,
    /// The caption translations picked lately, newest first; `""` is Off.
    pub recent_translations: Vec<String>,
    /// Translation model id, or empty for the provider's default.
    pub translate_model: String,
    pub captions_max_duration: CaptionsMaxDuration,
    pub captions_silence_timeout: SilenceTimeout,
    /// Saved physical screen position `(x, y)` of the live captions window.
    pub captions_position: Option<(i32, i32)>,
    /// Saved physical size `(width, height)` of the live captions window.
    pub captions_size: Option<(i32, i32)>,
    /// Whether clicks pass through the live captions window to the app underneath.
    pub captions_click_through: bool,
    /// Output playback device id from `audio::output_devices`, or empty to follow the system default.
    pub captions_output_device: String,
    /// Last-known human-readable name for `captions_output_device`, used when disconnected.
    pub captions_output_device_name: String,
    /// Device id from `audio::microphones`, or empty for the system default.
    pub microphone: String,
    pub theme: ThemePreference,
    #[serde(alias = "dark_palette")]
    pub palette: Palette,
    pub accent: AccentColor,
    pub overlay: Overlay,
    /// Whether dictations are written to the history file.
    pub keep_history: bool,
    pub save_audio: SaveAudio,
    pub history_retention: Retention,
    /// Time window shown for Home's usage totals.
    pub stats_range: StatsRange,
    pub debug_logging: bool,
    /// The current provider's key, loaded from the OS keychain and never written to the settings file.
    #[serde(skip)]
    pub key: Option<ApiKey>,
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
            formatting: Formatting::default(),
            formatting_rules: String::new(),
            languages: Vec::new(),
            vocabulary: String::new(),
            captions_translate_to: None,
            recent_languages: Vec::new(),
            recent_translations: Vec::new(),
            translate_model: String::new(),
            captions_max_duration: CaptionsMaxDuration::default(),
            captions_silence_timeout: SilenceTimeout::default(),
            captions_position: None,
            captions_size: None,
            captions_click_through: false,
            captions_output_device: String::new(),
            captions_output_device_name: String::new(),
            microphone: String::new(),
            theme: ThemePreference::default(),
            palette: Palette::default(),
            accent: Palette::default().default_accent(),
            overlay: Overlay::default(),
            keep_history: true,
            save_audio: SaveAudio::default(),
            history_retention: Retention::default(),
            stats_range: StatsRange::default(),
            debug_logging: false,
            key: None,
        }
    }
}

impl Global for Config {}

impl Config {
    /// Sets the dictation languages, remembering the ones just added as recent picks.
    pub fn set_languages(&mut self, languages: Vec<String>) {
        if languages.is_empty() {
            remember(&mut self.recent_languages, "");
        }
        for code in languages.iter().filter(|c| !self.languages.contains(c)) {
            remember(&mut self.recent_languages, code);
        }
        self.languages = languages;
    }

    /// Sets the caption translation, remembering it as a recent pick.
    pub fn set_translate_to(&mut self, to: Option<String>) {
        remember(&mut self.recent_translations, to.as_deref().unwrap_or(""));
        self.captions_translate_to = to;
    }

    /// Sets the smart formatting mode, seeding default rules the first time Custom is picked
    /// while empty.
    pub fn set_formatting(&mut self, next: Formatting) {
        self.formatting = next;
        if next == Formatting::Custom && self.formatting_rules.trim().is_empty() {
            self.formatting_rules = provider::DEFAULT_FORMATTING_RULES.into();
        }
    }

    /// Switches to `palette` and applies its preset accent; re-picking the active palette leaves
    /// any custom accent intact.
    pub fn set_palette(&mut self, palette: Palette) {
        if self.palette != palette {
            self.palette = palette;
            self.accent = palette.default_accent();
        }
    }

    pub fn load_or_recover() -> Result<(Self, Option<String>), Error> {
        Self::load_or_recover_from(&path()?)
    }

    fn parse(text: &str) -> Result<Self, toml::de::Error> {
        let mut table: toml::Table = toml::from_str(text)?;
        // Migrate the legacy single `language` key only when `languages` is absent so an explicit
        // `languages = []` (Auto-detect) is never overridden.
        if !table.contains_key("languages")
            && let Some(code) = table
                .remove("language")
                .and_then(|v| v.as_str().map(str::trim).map(str::to_owned))
                .filter(|s| !s.is_empty())
        {
            table.insert(
                "languages".into(),
                toml::Value::Array(vec![toml::Value::String(code)]),
            );
        }
        // Migrate the legacy boolean `smart` key only when `formatting` is absent.
        if !table.contains_key("formatting")
            && let Some(smart) = table.remove("smart").and_then(|v| v.as_bool())
        {
            let value = if smart { "auto" } else { "off" };
            table.insert("formatting".into(), toml::Value::String(value.into()));
        }
        let mut config: Self = table.try_into()?;
        config.captions_keys = if LIVE_CAPTIONS_SUPPORTED {
            config
                .captions_keys
                .filter(|k| *k != config.hold_keys && *k != config.toggle_keys)
        } else {
            None
        };
        config.captions_translate_to = config
            .captions_translate_to
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        // Recent picks start with what's picked already, so the lists show them from the start.
        if config.recent_languages.is_empty() {
            config.recent_languages = config
                .languages
                .iter()
                .take(RECENT_PICKS)
                .cloned()
                .collect();
        }
        if config.recent_translations.is_empty()
            && let Some(to) = &config.captions_translate_to
        {
            config.recent_translations.push(to.clone());
        }
        Ok(config)
    }

    fn load_from(path: &Path) -> Result<Self, Error> {
        match fs::read_to_string(path) {
            Ok(text) => Ok(Self::parse(&text)?),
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

    /// Resolves the formatting mode passed to providers, treating blank custom rules as verbatim.
    pub fn dictation_formatting(&self) -> provider::Formatting {
        match self.formatting {
            Formatting::Off => provider::Formatting::Off,
            Formatting::Auto => provider::Formatting::Auto,
            Formatting::Custom => {
                let rules = self.formatting_rules.trim();
                if rules.is_empty() {
                    provider::Formatting::Off
                } else {
                    provider::Formatting::Custom(rules.to_owned())
                }
            }
        }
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

/// How many recent picks the language lists show above the rest.
const RECENT_PICKS: usize = 5;

fn remember(recent: &mut Vec<String>, code: &str) {
    recent.retain(|c| c != code);
    recent.insert(0, code.to_owned());
    recent.truncate(RECENT_PICKS);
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
    fn recent_picks_keep_the_newest_few_once_each() {
        let mut config = Config::default();
        config.set_languages(vec!["en-US".into()]);
        config.set_languages(vec!["en-US".into(), "bn-BD".into()]);
        config.set_languages(Vec::new());
        config.set_languages(vec!["en-US".into()]);
        assert_eq!(config.recent_languages, ["en-US", "", "bn-BD"]);

        for code in ["a", "b", "c", "d", "e", "f"] {
            config.set_translate_to(Some(code.into()));
        }
        config.set_translate_to(None);
        assert_eq!(config.recent_translations, ["", "f", "e", "d", "c"]);
    }

    #[test]
    fn recent_picks_start_with_the_current_ones() {
        let config = Config::parse(
            "languages = [\"bn-BD\", \"en-US\"]
captions_translate_to = \"ar\"
",
        )
        .expect("parses");
        assert_eq!(config.recent_languages, ["bn-BD", "en-US"]);
        assert_eq!(config.recent_translations, ["ar"]);
    }

    #[test]
    fn saves_atomically_without_leaving_temp_file() {
        let dir = test_dir("atomic-save");
        let path = dir.join("config.toml");
        let first = Config {
            formatting: super::Formatting::Off,
            languages: vec!["en-US".into(), "bn-BD".into()],
            ..Config::default()
        };
        first.save_to(&path).expect("first save");
        assert!(!path.with_added_extension("tmp").exists());
        let loaded = Config::load_from(&path).expect("loads saved");
        assert_eq!(loaded.formatting, super::Formatting::Off);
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
        let empty = Config::parse("language = \"\"\n").expect("parses empty legacy");
        assert_eq!(empty.languages, Vec::<String>::new());

        let bare = Config::parse("language = \" en \"\n").expect("parses bare legacy");
        assert_eq!(bare.languages, ["en"]);

        let regional = Config::parse("language = \"bn-BD\"\n").expect("parses regional legacy");
        assert_eq!(regional.languages, ["bn-BD"]);

        // Explicit Auto-detect (`languages = []`) must not be overridden by a stale `language` key.
        let explicit_auto =
            Config::parse("languages = []\nlanguage = \"en\"\n").expect("parses explicit auto");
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
        assert_eq!(Config::default().theme, super::ThemePreference::System);
        assert_eq!(Config::default().stats_range, super::StatsRange::Today);

        let legacy = Config::parse("smart = false\n").expect("parses legacy config");
        assert_eq!(legacy.formatting, super::Formatting::Off);
        assert_eq!(legacy.theme, super::ThemePreference::System);
        assert!(!legacy.debug_logging);
        assert_eq!(legacy.stats_range, super::StatsRange::Today);
        assert_eq!(legacy.captions_output_device, "");
        assert_eq!(legacy.captions_output_device_name, "");

        let enabled = Config {
            theme: super::ThemePreference::Light,
            debug_logging: true,
            stats_range: super::StatsRange::AllTime,
            captions_output_device: "wasapi:headset-1".into(),
            captions_output_device_name: "Headphones".into(),
            ..Config::default()
        };
        let encoded = toml::to_string(&enabled).expect("serializes");
        let decoded: Config = toml::from_str(&encoded).expect("deserializes");
        assert_eq!(decoded.theme, super::ThemePreference::Light);
        assert!(decoded.debug_logging);
        assert_eq!(decoded.stats_range, super::StatsRange::AllTime);
        assert_eq!(decoded.captions_output_device, "wasapi:headset-1");
        assert_eq!(decoded.captions_output_device_name, "Headphones");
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
            let reloaded = Config::parse(&encoded).expect("reloads cleared");
            assert_eq!(reloaded.captions_keys, None);
        }

        // Legacy configs with removed free-tier keys still load cleanly.
        let legacy = Config::parse("free_tier = true\ncaptions_free_tier_acknowledged = true\n")
            .expect("ignores removed free-tier keys");
        assert_eq!(legacy.formatting, super::Formatting::Auto);

        // An upgraded config whose dictation toggle already uses Ctrl+Alt+K must not break dictation.
        let clashing = Config::parse("toggle_keys = [\"ControlLeft\", \"AltLeft\", \"K\"]\n")
            .expect("loads clashing upgrade");
        assert_eq!(clashing.captions_keys, None);
    }

    #[test]
    fn legacy_smart_migrates_and_custom_rules_resolve() {
        let off = Config::parse("smart = false\n").expect("parses smart=false");
        assert_eq!(off.formatting, super::Formatting::Off);

        let auto = Config::parse("smart = true\n").expect("parses smart=true");
        assert_eq!(auto.formatting, super::Formatting::Auto);

        // Explicit `formatting` wins over a stale `smart` key.
        let explicit = Config::parse(
            "formatting = \"custom\"\nformatting_rules = \" Keep it literal. \"\nsmart = false\n",
        )
        .expect("parses explicit formatting");
        assert_eq!(explicit.formatting, super::Formatting::Custom);
        assert_eq!(
            explicit.dictation_formatting(),
            crate::provider::Formatting::Custom("Keep it literal.".into())
        );

        // Switching back to Auto ignores saved custom rules without erasing them.
        let switched_to_auto = Config {
            formatting: super::Formatting::Auto,
            ..explicit
        };
        assert_eq!(
            switched_to_auto.dictation_formatting(),
            crate::provider::Formatting::Auto
        );
        assert_eq!(switched_to_auto.formatting_rules, " Keep it literal. ");

        // Blank custom rules fall back to verbatim rather than sending an empty rule pass.
        let blank = Config {
            formatting: super::Formatting::Custom,
            formatting_rules: "   \n ".into(),
            ..Config::default()
        };
        assert_eq!(
            blank.dictation_formatting(),
            crate::provider::Formatting::Off
        );

        let encoded = toml::to_string(&switched_to_auto).expect("serializes");
        assert!(encoded.contains("formatting = \"auto\""));
        assert!(encoded.contains("formatting_rules = \" Keep it literal. \""));
        assert!(!encoded.contains("\nsmart ="));

        let mut seeded = Config::default();
        seeded.set_formatting(super::Formatting::Custom);
        assert_eq!(seeded.formatting, super::Formatting::Custom);
        assert_eq!(
            seeded.formatting_rules,
            crate::provider::DEFAULT_FORMATTING_RULES
        );
        seeded.formatting_rules = "Custom only.".into();
        seeded.set_formatting(super::Formatting::Auto);
        seeded.set_formatting(super::Formatting::Custom);
        assert_eq!(seeded.formatting_rules, "Custom only.");
    }

    #[test]
    fn palette_preset_accent_and_legacy_alias() {
        let mut config = Config::default();
        assert_eq!(config.palette, super::Palette::Graphite);
        assert_eq!(config.accent, super::AccentColor::Ember);

        config.set_palette(super::Palette::Slate);
        assert_eq!(config.palette, super::Palette::Slate);
        assert_eq!(config.accent, super::AccentColor::Indigo);

        // Customizing accent after choosing a palette persists when re-selecting the same palette.
        config.accent = super::AccentColor::Sky;
        config.set_palette(super::Palette::Slate);
        assert_eq!(config.accent, super::AccentColor::Sky);

        // Switching to another palette applies that palette's preset accent.
        config.set_palette(super::Palette::Mineral);
        assert_eq!(config.accent, super::AccentColor::Emerald);

        for (legacy, expected) in [
            ("soft_graphite", super::Palette::Graphite),
            ("warm_charcoal", super::Palette::WarmStone),
            ("obsidian_neutral", super::Palette::Neutral),
            ("midnight_slate", super::Palette::Slate),
            ("deep_mineral", super::Palette::Mineral),
        ] {
            let migrated = Config::parse(&format!("dark_palette = \"{legacy}\"\n"))
                .expect("parses legacy alias");
            assert_eq!(migrated.palette, expected);
        }

        let encoded = toml::to_string(&config).expect("serializes");
        assert!(encoded.contains("palette = \"mineral\""));
        assert!(encoded.contains("accent = \"emerald\""));
        assert!(!encoded.contains("dark_palette"));
    }
}
