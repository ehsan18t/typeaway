use std::path::PathBuf;
use std::{fs, io};

use directories::ProjectDirs;
use gpui_kit::{App, BorrowAppContext as _, Global};
use serde::{Deserialize, Serialize};

use crate::keys::ApiKey;

/// Hotkeys offered in settings. A fixed list means a half-typed shortcut is never registered.
pub const HOTKEY_CHOICES: [&str; 6] = [
    "Ctrl+Alt+K",
    "Ctrl+Alt+J",
    "Ctrl+Alt+Space",
    "Ctrl+Shift+Space",
    "Alt+Shift+D",
    "F9",
];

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

#[derive(Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub hold_hotkey: String,
    pub toggle_hotkey: String,
    pub smart: bool,
    /// BCP-47 code, or empty for automatic detection.
    pub language: String,
    /// Comma-separated terms Gemini should recognise.
    pub vocabulary: String,
    pub free_tier: bool,
    /// Device id from `audio::microphones`, or empty for the system default.
    pub microphone: String,
    /// Loaded from the OS keychain, never written to the settings file.
    #[serde(skip)]
    pub key: Option<ApiKey>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hold_hotkey: HOTKEY_CHOICES[0].into(),
            toggle_hotkey: HOTKEY_CHOICES[1].into(),
            smart: true,
            language: String::new(),
            vocabulary: String::new(),
            free_tier: true,
            microphone: String::new(),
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
