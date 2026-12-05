//! Past dictations, their recordings, and usage totals, kept in the app's data folder.
//!
//! `history.json` holds the entries and totals; `audio/<id>.wav` holds the recordings that the
//! "Save recordings" setting keeps. Removing an entry removes its recording too, and recordings
//! without an entry are deleted on load. Totals are numbers only, so they are kept either way.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::{fs, io};

use directories::ProjectDirs;
use gpui_kit::{App, BorrowAppContext as _, Global};
use jiff::civil::Date;
use jiff::{SignedDuration, Timestamp, ZonedDateTime};
use serde::{Deserialize, Serialize};

use crate::audio;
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    #[default]
    Dictation,
    Captions,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    /// Unique, and the name of the recording file.
    pub id: u64,
    pub at: Timestamp,
    /// Length of the recording.
    pub seconds: f64,
    #[serde(default)]
    pub kind: EntryKind,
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
    pub fn load_or_recover() -> Result<(Self, Option<String>), Error> {
        Self::load_or_recover_from(&data_dir()?)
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

    fn load_or_recover_from(dir: &Path) -> Result<(Self, Option<String>), Error> {
        match Self::load_from(dir) {
            Ok(history) => Ok((history, None)),
            Err(Error::Json(err)) => {
                let path = dir.join("history.json");
                let rename_result = fs::rename(&path, path.with_added_extension("corrupt"));
                let backup_ok = rename_result.is_ok();
                match &rename_result {
                    Ok(()) => tracing::warn!(
                        category = ?err.classify(),
                        line = err.line(),
                        column = err.column(),
                        backup_ok,
                        "history file was invalid and reset"
                    ),
                    Err(rename_err) => tracing::warn!(
                        category = ?err.classify(),
                        line = err.line(),
                        column = err.column(),
                        backup_ok,
                        backup_error = %rename_err,
                        "history file was invalid and reset"
                    ),
                }
                let history = Self {
                    dir: dir.into(),
                    ..Self::default()
                };
                Ok((
                    history,
                    Some(format!("History file was invalid and reset ({err})")),
                ))
            }
            Err(err) => Err(err),
        }
    }

    pub fn ensure_dir(&self) -> io::Result<()> {
        fs::create_dir_all(&self.dir)
    }

    fn save(&self) -> Result<(), Error> {
        self.ensure_dir()?;
        let path = self.dir.join("history.json");
        let tmp = path.with_added_extension("tmp");
        fs::write(&tmp, serde_json::to_vec(self)?)?;
        if let Err(err) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(err.into());
        }
        Ok(())
    }

    /// Newest first.
    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().rev()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The newest dictation, when it failed: it's waiting for a retry.
    pub fn waiting(&self) -> Option<&Entry> {
        self.entries()
            .find(|entry| entry.kind == EntryKind::Dictation)
            .filter(|entry| matches!(entry.transcript, Transcript::Failed(_)))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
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
        Ok(wav.split_off(audio::WAV_HEADER.min(wav.len())))
    }

    fn audio_dir(&self) -> PathBuf {
        self.dir.join("audio")
    }

    fn audio_path(&self, id: u64) -> PathBuf {
        self.audio_dir().join(format!("{id}.wav"))
    }

    fn count(&mut self, entry: &Entry) {
        if entry.kind != EntryKind::Dictation || !matches!(entry.transcript, Transcript::Text(_)) {
            return;
        }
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
            fs::write(self.audio_path(entry.id), audio::wav(pcm))?;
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
        if !was_failed && !succeeded {
            return Ok(());
        }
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

    fn remove(&mut self, keep: impl Fn(&Entry) -> bool) -> io::Result<usize> {
        let (kept, removed): (Vec<_>, Vec<_>) = self.entries.drain(..).partition(|e| keep(e));
        self.entries = kept;
        for entry in removed.iter().filter(|e| e.has_audio) {
            remove_file(&self.audio_path(entry.id))?;
        }
        Ok(removed.len())
    }

    fn prune_changed(&mut self, retention: Retention) -> io::Result<bool> {
        let Some(days) = retention.days() else {
            return Ok(false);
        };
        let cutoff = Timestamp::now() - SignedDuration::from_hours(days * 24);
        let removed = self.remove(|entry| entry.at >= cutoff)?;
        if removed > 0 {
            tracing::debug!(removed, "pruned expired history entries");
        }
        Ok(removed > 0)
    }

    /// Drops entries older than `retention`, with their recordings.
    fn prune(&mut self, retention: Retention) -> io::Result<()> {
        self.prune_changed(retention).map(|_| ())
    }

    /// Drops entries older than `retention` and writes `history.json` if anything was removed.
    pub fn prune_and_save(&mut self, retention: Retention) -> Result<(), Error> {
        if self.prune_changed(retention)? {
            self.save()?;
        }
        Ok(())
    }

    /// Deletes recordings no entry refers to, left by a crash or an older version.
    fn remove_orphans(&self) -> io::Result<()> {
        let files = match fs::read_dir(self.audio_dir()) {
            Ok(files) => files,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        let mut removed = 0usize;
        for entry in files {
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type()?.is_file() || path.extension() != Some(OsStr::new("wav")) {
                continue;
            }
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
                removed += 1;
            }
        }
        if removed > 0 {
            tracing::debug!(removed, "removed orphan history recordings");
        }
        Ok(())
    }
}

fn data_dir() -> Result<PathBuf, Error> {
    let dirs = ProjectDirs::from("", "", "typeaway").ok_or(Error::NoHome)?;
    Ok(dirs.data_dir().into())
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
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
    if !keep && matches!(transcript, Transcript::Failed(_)) {
        return None;
    }
    let now = Timestamp::now();
    let entry = Entry {
        id: u64::try_from(now.as_millisecond()).unwrap_or_default(),
        at: now,
        seconds,
        kind: EntryKind::Dictation,
        transcript,
        has_audio: false,
    };
    let mut kept = None;
    update(cx, |history| {
        history.count(&entry);
        if keep {
            kept = Some(history.add(entry, pcm, save_audio)?);
            history.prune(retention)?;
        }
        Ok(())
    });
    kept
}

/// Saves a live captions transcript when history is enabled, without saving audio or updating
/// dictation totals.
pub fn record_captions(cx: &mut App, text: &str, seconds: f64) {
    let text = text.trim();
    let config = cx.global::<Config>();
    if !config.keep_history || text.is_empty() {
        return;
    }
    let retention = config.history_retention;
    let now = Timestamp::now();
    let entry = Entry {
        id: u64::try_from(now.as_millisecond()).unwrap_or_default(),
        at: now,
        seconds,
        kind: EntryKind::Captions,
        transcript: Transcript::Text(text.to_owned()),
        has_audio: false,
    };
    update(cx, |history| {
        history.add(entry, &[], SaveAudio::Never)?;
        history.prune(retention)?;
        Ok(())
    });
}

pub fn retried(cx: &mut App, id: u64, transcript: Transcript) {
    let save_audio = cx.global::<Config>().save_audio;
    update(cx, |history| history.retried(id, transcript, save_audio));
}

pub fn delete(cx: &mut App, id: u64) {
    update(cx, |history| {
        history.remove(|entry| entry.id != id).map(|_| ())
    });
}

pub fn clear(cx: &mut App) {
    update(cx, |history| history.remove(|_| false).map(|_| ()));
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

    use super::{Entry, EntryKind, History, Retention, SaveAudio, Transcript};
    use crate::audio::wav;

    /// A fresh history in its own temporary folder.
    fn history(name: &str) -> History {
        let dir: PathBuf = std::env::temp_dir().join(format!("typeaway-test-{name}"));
        fs::remove_dir_all(&dir).ok();
        History::load_from(&dir).expect("empty history loads")
    }

    fn entry(id: u64, transcript: Transcript, days_ago: i64) -> Entry {
        Entry {
            id,
            at: Timestamp::now() - SignedDuration::from_hours(days_ago * 24),
            seconds: 2.,
            kind: EntryKind::Dictation,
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
        assert_eq!(history.total.words, 2);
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
        history.count(&entry(1, failed(), 0));
        assert_eq!(history.total.dictations, 0);
        assert_eq!(history.total.words, 0);
        assert_eq!(history.today().dictations, 0);
        assert_eq!(history.today().words, 0);

        history.count(&entry(2, text("one two three"), 0));
        assert_eq!(history.total.dictations, 1);
        assert_eq!(history.total.words, 3);
        assert_eq!(history.today().dictations, 1);
        assert_eq!(history.today().words, 3);
    }

    #[test]
    fn saves_atomically_and_load_or_recover_backs_up_corrupt_file() {
        let mut history = history("corrupt-recover");
        history
            .add(entry(1, text("kept"), 0), &[], SaveAudio::Never)
            .expect("added");
        history.save().expect("saved");
        let path = history.dir().join("history.json");
        assert!(path.exists());
        assert!(!path.with_added_extension("tmp").exists());

        fs::write(&path, b"{corrupt").expect("corrupted");
        let (recovered, warning) = History::load_or_recover_from(history.dir()).expect("recovers");
        assert!(warning.is_some());
        assert!(recovered.is_empty());
        assert_eq!(recovered.dir(), history.dir());
        assert!(!path.exists());
        assert_eq!(
            fs::read(path.with_added_extension("corrupt")).expect("backup exists"),
            b"{corrupt"
        );
    }

    #[test]
    fn startup_prune_and_save_persists_removal() {
        let mut history = history("prune-and-save");
        history
            .add(entry(1, failed(), 40), &[1, 2], SaveAudio::Always)
            .expect("added old");
        history
            .add(entry(2, text("recent"), 0), &[3, 4], SaveAudio::Always)
            .expect("added recent");
        history.save().expect("saved");

        let mut reloaded = History::load_from(history.dir()).expect("reloaded");
        reloaded
            .prune_and_save(Retention::Week)
            .expect("pruned and saved");
        assert!(reloaded.audio(1).is_err());

        let persisted = History::load_from(history.dir()).expect("reloaded after prune");
        let ids: Vec<u64> = persisted.entries().map(|e| e.id).collect();
        assert_eq!(ids, [2]);
    }

    #[test]
    fn load_ignores_subdirectories_and_non_wav_files_in_audio_dir() {
        let history = history("non-wav-and-dirs");
        let audio_dir = history.audio_dir();
        let subdir = audio_dir.join("subdir");
        let wav_named_dir = audio_dir.join("99.wav");
        let text_file = audio_dir.join("notes.txt");
        let orphan_wav = history.audio_path(7);
        fs::create_dir_all(&subdir).expect("subdir");
        fs::create_dir_all(&wav_named_dir).expect("wav dir");
        fs::write(&text_file, b"keep me").expect("text file");
        fs::write(&orphan_wav, wav(&[1])).expect("orphan wav");

        History::load_from(history.dir()).expect("loads");
        assert!(subdir.is_dir());
        assert!(wav_named_dir.is_dir());
        assert!(text_file.is_file());
        assert!(!orphan_wav.exists());
    }

    #[test]
    fn failed_retry_preserves_good_transcript_and_never_double_counts() {
        let mut history = history("retry-preserve");
        history
            .add(entry(1, failed(), 0), &[1, 2], SaveAudio::Always)
            .expect("added");
        history
            .retried(1, text("hello there"), SaveAudio::Always)
            .expect("first retry succeeds");
        assert_eq!(history.total.dictations, 1);
        assert_eq!(history.today().dictations, 1);
        assert_eq!(history.total.words, 2);
        assert_eq!(history.today().words, 2);

        history
            .retried(1, failed(), SaveAudio::Always)
            .expect("failed retry ignored");
        let entry = history.entries().next().expect("entry");
        assert_eq!(entry.transcript, text("hello there"));
        assert!(entry.has_audio);
        assert_eq!(history.total.dictations, 1);
        assert_eq!(history.today().dictations, 1);

        history
            .retried(1, text("hello again world"), SaveAudio::Always)
            .expect("second retry succeeds");
        assert_eq!(history.total.dictations, 1);
        assert_eq!(history.today().dictations, 1);
    }

    #[test]
    fn loads_legacy_m1_history_without_kind_and_isolates_captions() {
        let history = history("m1-legacy-and-captions");
        let legacy_json = r#"{
            "entries": [{
                "id": 100,
                "at": "2026-12-05T10:00:00Z",
                "seconds": 3.0,
                "transcript": {"failed": "network"},
                "has_audio": true
            }],
            "total": {"dictations": 0, "words": 0, "seconds": 0.0}
        }"#;
        history.ensure_dir().expect("dir");
        fs::write(history.dir().join("history.json"), legacy_json).expect("wrote legacy");
        let (mut loaded, warning) = History::load_or_recover_from(history.dir()).expect("loads");
        assert!(warning.is_none());
        assert_eq!(loaded.waiting().map(|e| e.id), Some(100));

        // Adding a Captions entry must not hide the failed dictation or inflate dictation totals.
        let caption = Entry {
            id: 200,
            at: Timestamp::now(),
            seconds: 3600.,
            kind: super::EntryKind::Captions,
            transcript: text("a very long meeting transcript"),
            has_audio: false,
        };
        loaded.count(&caption);
        loaded
            .add(caption, &[1, 2, 3], SaveAudio::Never)
            .expect("added caption");
        assert_eq!(loaded.waiting().map(|e| e.id), Some(100));
        assert_eq!(loaded.total.dictations, 0);
        assert_eq!(loaded.today().words, 0);
        assert!(!loaded.entries().next().expect("newest").has_audio);
    }
}
