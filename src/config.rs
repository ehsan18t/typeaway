use std::path::PathBuf;
use std::{fs, io};

use directories::ProjectDirs;
use gpui_kit::{App, BorrowAppContext as _, Global};
use keytap::Key;
use serde::{Deserialize, Serialize};

use crate::history::{Retention, SaveAudio};
use crate::hotkeys::Shortcut;
use crate::keys::ApiKey;
use crate::provider;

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
            Self::Off => "Off",
            Self::Status => "Status only",
            Self::Live => "Live text",
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// A `provider::Provider` id.
    pub provider: String,
    /// A model id of that provider, or empty for its default.
    pub model: String,
    pub hold_keys: Shortcut,
    pub toggle_keys: Shortcut,
    pub smart: bool,
    /// BCP-47 code, or empty for automatic detection.
    pub language: String,
    /// Comma-separated terms Gemini should recognise.
    pub vocabulary: String,
    pub free_tier: bool,
    /// Device id from `audio::microphones`, or empty for the system default.
    pub microphone: String,
    pub overlay: Overlay,
    /// Whether dictations are written to the history file.
    pub keep_history: bool,
    pub save_audio: SaveAudio,
    pub history_retention: Retention,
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
            smart: true,
            language: String::new(),
            vocabulary: String::new(),
            free_tier: true,
            microphone: String::new(),
            overlay: Overlay::default(),
            keep_history: true,
            save_audio: SaveAudio::default(),
            history_retention: Retention::default(),
            key: None,
        }
    }
}

impl Global for Config {}

impl Config {
    pub fn load() -> Result<Self, Error> {
        match fs::read_to_string(path()?) {
            Ok(text) => Ok(toml::from_str(&text)?),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err.into()),
        }
    }

    fn save(&self) -> Result<(), Error> {
        let path = path()?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(path, toml::to_string(self)?)?;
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

fn path() -> Result<PathBuf, Error> {
    let dirs = ProjectDirs::from("", "", "stt-typer").ok_or(Error::NoHome)?;
    Ok(dirs.config_dir().join("config.toml"))
}
