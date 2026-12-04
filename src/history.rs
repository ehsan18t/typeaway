//! Past dictations and usage totals, kept in the app's data folder.
//!
//! Transcripts are written only while "Keep history" is on. The totals are numbers only, so they
//! are kept either way and the dashboard never resets.

use std::path::PathBuf;
use std::{fs, io};

use directories::ProjectDirs;
use gpui_kit::{App, BorrowAppContext as _, Global};
use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp, ZonedDateTime};
use serde::{Deserialize, Serialize};

use crate::config::Config;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no home directory to store history in")]
    NoHome,
    #[error("can't access the history file: {0}")]
    Io(#[from] io::Error),
    #[error("the history file is invalid: {0}")]
    Json(#[from] serde_json::Error),
}

/// How long dictations stay in history.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Retention {
    Week,
    #[default]
    Month,
    Quarter,
    Forever,
}

impl Retention {
    pub const ALL: [Self; 4] = [Self::Week, Self::Month, Self::Quarter, Self::Forever];

    pub fn label(self) -> &'static str {
        match self {
            Self::Week => "7 days",
            Self::Month => "30 days",
            Self::Quarter => "90 days",
            Self::Forever => "Forever",
        }
    }

    fn days(self) -> Option<i64> {
        match self {
            Self::Week => Some(7),
            Self::Month => Some(30),
            Self::Quarter => Some(90),
            Self::Forever => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub at: Timestamp,
    pub text: String,
    /// Length of the recording.
    pub seconds: f64,
}

impl Entry {
    pub fn words(&self) -> u64 {
        self.text.split_whitespace().count() as u64
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Totals {
    pub dictations: u64,
    pub words: u64,
    pub seconds: f64,
}

impl Totals {
    fn add(&mut self, entry: &Entry) {
        self.dictations += 1;
        self.words += entry.words();
        self.seconds += entry.seconds;
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct History {
    /// Oldest first.
    entries: Vec<Entry>,
    total: Totals,
    /// The local day `today` counts.
    day: Option<Date>,
    today: Totals,
}

impl Global for History {}

impl History {
    pub fn load() -> Result<Self, Error> {
        match fs::read(path()?) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err.into()),
        }
    }

    fn save(&self) -> Result<(), Error> {
        let path = path()?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(path, serde_json::to_vec(self)?)?;
        Ok(())
    }

    /// Newest first.
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().rev()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn total(&self) -> Totals {
        self.total
    }

    pub fn today(&self) -> Totals {
        if self.day == Some(ZonedDateTime::now().date()) {
            self.today
        } else {
            Totals::default()
        }
    }

    /// Drops entries older than `retention`.
    pub fn prune(&mut self, retention: Retention) {
        if let Some(days) = retention.days() {
            let cutoff = Timestamp::now() - SignedDuration::from_hours(days * 24);
            self.entries.retain(|entry| entry.at >= cutoff);
        }
    }

    fn record(&mut self, entry: Entry, keep: bool) {
        let today = ZonedDateTime::now().date();
        if self.day != Some(today) {
            self.day = Some(today);
            self.today = Totals::default();
        }
        self.today.add(&entry);
        self.total.add(&entry);
        if keep {
            self.entries.push(entry);
        }
    }
}

/// Counts a finished dictation, and keeps its text if history is on.
pub fn record(cx: &mut App, text: &str, seconds: f64) {
    let (keep, retention) = {
        let config = cx.global::<Config>();
        (config.keep_history, config.history_retention)
    };
    let entry = Entry {
        at: Timestamp::now(),
        text: text.into(),
        seconds,
    };
    update(cx, |history| {
        history.record(entry, keep);
        history.prune(retention);
    });
}

pub fn delete(cx: &mut App, at: Timestamp) {
    update(cx, |history| history.entries.retain(|entry| entry.at != at));
}

pub fn clear(cx: &mut App) {
    update(cx, |history| history.entries.clear());
}

/// Applies `change` to the global history and writes it to disk.
pub fn update(cx: &mut App, change: impl FnOnce(&mut History)) {
    cx.update_global::<History, _>(|history, _| {
        change(history);
        if let Err(err) = history.save() {
            tracing::error!("saving history failed: {err}");
        }
    });
}

fn path() -> Result<PathBuf, Error> {
    let dirs = ProjectDirs::from("", "", "stt-typer").ok_or(Error::NoHome)?;
    Ok(dirs.data_dir().join("history.json"))
}

#[cfg(test)]
mod tests {
    use jiff::{SignedDuration, Timestamp};

    use super::{Entry, History, Retention};

    fn entry(text: &str, days_ago: i64) -> Entry {
        Entry {
            at: Timestamp::now() - SignedDuration::from_hours(days_ago * 24),
            text: text.into(),
            seconds: 2.,
        }
    }

    #[test]
    fn totals_count_even_when_text_is_not_kept() {
        let mut history = History::default();
        history.record(entry("one two three", 0), true);
        history.record(entry("four", 0), false);
        assert_eq!(history.entries().count(), 1);
        assert_eq!(history.total().dictations, 2);
        assert_eq!(history.today().words, 4);
        assert!((history.total().seconds - 4.).abs() < f64::EPSILON);
    }

    #[test]
    fn prune_drops_only_entries_past_retention() {
        let mut history = History::default();
        for (text, days_ago) in [("old", 40), ("recent", 3), ("now", 0)] {
            history.record(entry(text, days_ago), true);
        }
        history.prune(Retention::Week);
        let kept: Vec<_> = history.entries().map(|e| e.text.as_str()).collect();
        assert_eq!(kept, ["now", "recent"]);
        history.prune(Retention::Forever);
        assert_eq!(history.entries().count(), 2);
        assert_eq!(history.total().dictations, 3);
    }
}
