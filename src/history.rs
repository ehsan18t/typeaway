//! Past dictations, their recordings, and usage totals, kept in the app's data folder.
//!
//! `history.json` holds the entries and totals; `audio/<id>.wav` holds the recordings that the
//! "Save recordings" setting keeps. Removing an entry removes its recording too, and recordings
//! without an entry are deleted on load. Totals are numbers only, so they are kept either way.

use std::path::{Path, PathBuf};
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
    #[error("can't access the history files: {0}")]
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

/// Which recordings are saved with their dictation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SaveAudio {
    Never,
    /// Only dictations that failed, so they can be retried.
    #[default]
    Failed,
    Always,
}

impl SaveAudio {
    pub const ALL: [Self; 3] = [Self::Never, Self::Failed, Self::Always];

    pub fn label(self) -> &'static str {
        match self {
            Self::Never => "Never",
            Self::Failed => "Only when it fails",
            Self::Always => "Always",
        }
    }

    fn keeps(self, transcript: &Transcript) -> bool {
        match self {
            Self::Never => false,
            Self::Failed => matches!(transcript, Transcript::Failed(_)),
            Self::Always => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transcript {
    Text(String),
    /// Why transcription failed.
    Failed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    /// Unique, and the name of the recording file.
    pub id: u64,
    pub at: Timestamp,
    /// Length of the recording.
    pub seconds: f64,
    pub transcript: Transcript,
    /// Whether `audio/<id>.wav` exists.
    pub has_audio: bool,
}

impl Entry {
    pub fn words(&self) -> u64 {
        match &self.transcript {
            Transcript::Text(text) => text.split_whitespace().count() as u64,
            Transcript::Failed(_) => 0,
        }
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
    #[serde(skip)]
    dir: PathBuf,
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
        let dirs = ProjectDirs::from("", "", "stt-typer").ok_or(Error::NoHome)?;
        Self::load_from(dirs.data_dir())
    }

    fn load_from(dir: &Path) -> Result<Self, Error> {
        let mut history: Self = match fs::read(dir.join("history.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(err) => return Err(err.into()),
        };
        history.dir = dir.into();
        history.remove_orphans()?;
        Ok(history)
    }

    fn save(&self) -> Result<(), Error> {
        fs::create_dir_all(&self.dir)?;
        fs::write(self.dir.join("history.json"), serde_json::to_vec(self)?)?;
        Ok(())
    }

    /// Newest first.
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().rev()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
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

    /// The recording of entry `id`, as 16 kHz mono PCM.
    pub fn audio(&self, id: u64) -> io::Result<Vec<u8>> {
        let mut wav = fs::read(self.audio_path(id))?;
        Ok(wav.split_off(WAV_HEADER.min(wav.len())))
    }

    fn audio_dir(&self) -> PathBuf {
        self.dir.join("audio")
    }

    fn audio_path(&self, id: u64) -> PathBuf {
        self.audio_dir().join(format!("{id}.wav"))
    }

    fn count(&mut self, entry: &Entry) {
        let today = ZonedDateTime::now().date();
        if self.day != Some(today) {
            self.day = Some(today);
            self.today = Totals::default();
        }
        self.today.add(entry);
        self.total.add(entry);
    }

    /// Returns the entry's id.
    fn add(&mut self, mut entry: Entry, pcm: &[u8], save_audio: SaveAudio) -> io::Result<u64> {
        // Ids are creation times in ms; two dictations can't finish in the same one, but a
        // clock set backwards could reuse an id.
        if let Some(last) = self.entries.last() {
            entry.id = entry.id.max(last.id + 1);
        }
        if save_audio.keeps(&entry.transcript) && !pcm.is_empty() {
            fs::create_dir_all(self.audio_dir())?;
            fs::write(self.audio_path(entry.id), wav(pcm))?;
            entry.has_audio = true;
        }
        let id = entry.id;
        self.entries.push(entry);
        Ok(id)
    }

    /// Records the result of retrying entry `id`.
    fn retried(
        &mut self,
        id: u64,
        transcript: Transcript,
        save_audio: SaveAudio,
    ) -> io::Result<()> {
        let Some(ix) = self.entries.iter().position(|e| e.id == id) else {
            return Ok(()); // removed while it was being retried
        };
        let succeeded = matches!(transcript, Transcript::Text(_));
        let was_failed = matches!(self.entries[ix].transcript, Transcript::Failed(_));
        self.entries[ix].transcript = transcript;
        if succeeded && was_failed {
            let entry = self.entries[ix].clone();
            self.count(&entry);
        }
        if self.entries[ix].has_audio && !save_audio.keeps(&self.entries[ix].transcript) {
            self.entries[ix].has_audio = false;
            remove_file(&self.audio_path(id))?;
        }
        Ok(())
    }

    fn remove(&mut self, keep: impl Fn(&Entry) -> bool) -> io::Result<()> {
        let (kept, removed): (Vec<_>, Vec<_>) = self.entries.drain(..).partition(|e| keep(e));
        self.entries = kept;
        for entry in removed.iter().filter(|e| e.has_audio) {
            remove_file(&self.audio_path(entry.id))?;
        }
        Ok(())
    }

    /// Drops entries older than `retention`, with their recordings.
    pub fn prune(&mut self, retention: Retention) -> io::Result<()> {
        let Some(days) = retention.days() else {
            return Ok(());
        };
        let cutoff = Timestamp::now() - SignedDuration::from_hours(days * 24);
        self.remove(|entry| entry.at >= cutoff)
    }

    /// Deletes recordings no entry refers to, left by a crash or an older version.
    fn remove_orphans(&self) -> io::Result<()> {
        let files = match fs::read_dir(self.audio_dir()) {
            Ok(files) => files,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        for file in files {
            let path = file?.path();
            let id = path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .and_then(|stem| stem.parse::<u64>().ok());
            let referenced = id.is_some_and(|id| {
                self.entries
                    .iter()
                    .any(|entry| entry.id == id && entry.has_audio)
            });
            if !referenced {
                remove_file(&path)?;
            }
        }
        Ok(())
    }
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

const WAV_HEADER: usize = 44;

/// Wraps 16 kHz mono 16-bit PCM in a WAV header, so recordings open in any player.
fn wav(pcm: &[u8]) -> Vec<u8> {
    const RATE: u32 = 16_000;
    let len = u32::try_from(pcm.len()).expect("recordings are capped well below 4 GB");
    let mut out = Vec::with_capacity(WAV_HEADER + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&1_u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1_u16.to_le_bytes()); // mono
    out.extend_from_slice(&RATE.to_le_bytes());
    out.extend_from_slice(&(RATE * 2).to_le_bytes()); // bytes per second
    out.extend_from_slice(&2_u16.to_le_bytes()); // bytes per frame
    out.extend_from_slice(&16_u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// Records a finished dictation: counts it if it succeeded, and keeps it (and maybe its
/// recording) if history is on. Returns the id of the kept entry.
pub fn record(cx: &mut App, transcript: Transcript, pcm: &[u8], seconds: f64) -> Option<u64> {
    let config = cx.global::<Config>();
    let (keep, save_audio, retention) = (
        config.keep_history,
        config.save_audio,
        config.history_retention,
    );
    let now = Timestamp::now();
    let entry = Entry {
        id: u64::try_from(now.as_millisecond()).unwrap_or_default(),
        at: now,
        seconds,
        transcript,
        has_audio: false,
    };
    let mut kept = None;
    update(cx, |history| {
        if matches!(entry.transcript, Transcript::Text(_)) {
            history.count(&entry);
        }
        if keep {
            kept = Some(history.add(entry, pcm, save_audio)?);
            history.prune(retention)?;
        }
        Ok(())
    });
    kept
}

pub fn retried(cx: &mut App, id: u64, transcript: Transcript) {
    let save_audio = cx.global::<Config>().save_audio;
    update(cx, |history| history.retried(id, transcript, save_audio));
}

pub fn delete(cx: &mut App, id: u64) {
    update(cx, |history| history.remove(|entry| entry.id != id));
}

pub fn clear(cx: &mut App) {
    update(cx, |history| history.remove(|_| false));
}

pub fn prune(cx: &mut App, retention: Retention) {
    update(cx, |history| history.prune(retention));
}

/// Applies `change` to the global history and writes it to disk.
fn update(cx: &mut App, change: impl FnOnce(&mut History) -> io::Result<()>) {
    cx.update_global::<History, _>(|history, _| {
        if let Err(err) = change(history) {
            tracing::error!("updating history files failed: {err}");
        }
        if let Err(err) = history.save() {
            tracing::error!("saving history failed: {err}");
        }
    });
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use jiff::{SignedDuration, Timestamp};

    use super::{Entry, History, Retention, SaveAudio, Transcript, WAV_HEADER, wav};

    /// A fresh history in its own temporary folder.
    fn history(name: &str) -> History {
        let dir: PathBuf = std::env::temp_dir().join(format!("stt-typer-test-{name}"));
        fs::remove_dir_all(&dir).ok();
        History::load_from(&dir).expect("empty history loads")
    }

    fn entry(id: u64, transcript: Transcript, days_ago: i64) -> Entry {
        Entry {
            id,
            at: Timestamp::now() - SignedDuration::from_hours(days_ago * 24),
            seconds: 2.,
            transcript,
            has_audio: false,
        }
    }

    fn text(text: &str) -> Transcript {
        Transcript::Text(text.into())
    }

    fn failed() -> Transcript {
        Transcript::Failed("network".into())
    }

    #[test]
    fn wav_header_describes_the_pcm() {
        let file = wav(&[1, 2, 3, 4]);
        assert_eq!(file.len(), WAV_HEADER + 4);
        assert_eq!(&file[..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(file[4..8].try_into().expect("4 bytes")),
            40
        );
        assert_eq!(
            u32::from_le_bytes(file[24..28].try_into().expect("4 bytes")),
            16_000
        );
        assert_eq!(&file[WAV_HEADER..], [1, 2, 3, 4]);
    }

    #[test]
    fn saves_only_the_recordings_the_setting_asks_for() {
        let mut history = history("save-audio");
        history
            .add(entry(1, text("ok"), 0), &[1, 2], SaveAudio::Failed)
            .expect("added");
        history
            .add(entry(2, failed(), 0), &[3, 4], SaveAudio::Failed)
            .expect("added");
        history
            .add(entry(3, text("ok"), 0), &[5, 6], SaveAudio::Always)
            .expect("added");
        let saved: Vec<u64> = history
            .entries()
            .filter(|e| e.has_audio)
            .map(|e| e.id)
            .collect();
        assert_eq!(saved, [3, 2]);
        assert_eq!(history.audio(2).expect("saved"), [3, 4]);
        assert!(history.audio(1).is_err());
    }

    #[test]
    fn successful_retry_counts_and_drops_a_failure_only_recording() {
        let mut history = history("retry");
        history
            .add(entry(1, failed(), 0), &[1, 2], SaveAudio::Failed)
            .expect("added");
        history
            .retried(1, text("hello there"), SaveAudio::Failed)
            .expect("retried");
        let entry = history.entries().next().expect("kept");
        assert_eq!(entry.transcript, text("hello there"));
        assert!(!entry.has_audio);
        assert!(history.audio(1).is_err());
        assert_eq!(history.total().words, 2);
    }

    #[test]
    fn removing_entries_deletes_their_recordings() {
        let mut history = history("remove");
        history
            .add(entry(1, failed(), 40), &[1], SaveAudio::Always)
            .expect("added");
        history
            .add(entry(2, failed(), 0), &[2], SaveAudio::Always)
            .expect("added");
        history
            .add(entry(3, failed(), 0), &[3], SaveAudio::Always)
            .expect("added");
        history.prune(Retention::Week).expect("pruned");
        assert!(history.audio(1).is_err());
        history.remove(|e| e.id != 2).expect("removed");
        assert!(history.audio(2).is_err());
        assert_eq!(history.audio(3).expect("kept"), [3]);
        history.remove(|_| false).expect("cleared");
        assert!(history.is_empty());
        assert!(history.audio(3).is_err());
    }

    #[test]
    fn load_deletes_recordings_without_an_entry() {
        let history = history("orphans");
        let orphan = history.audio_path(9);
        fs::create_dir_all(orphan.parent().expect("audio dir")).expect("created");
        fs::write(&orphan, wav(&[1])).expect("written");
        History::load_from(history.dir()).expect("loads");
        assert!(!orphan.exists());
    }

    #[test]
    fn totals_count_successes_only() {
        let mut history = history("totals");
        for transcript in [text("one two three"), failed()] {
            let entry = entry(1, transcript, 0);
            if matches!(entry.transcript, Transcript::Text(_)) {
                history.count(&entry);
            }
        }
        assert_eq!(history.total().dictations, 1);
        assert_eq!(history.today().words, 3);
    }
}
