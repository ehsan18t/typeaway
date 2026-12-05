use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

use super::ws::{
    self, ActivityKind, ServerMessage, Socket, connect_socket, receive, send, send_audio,
};
use super::{LIVE_MODEL, SETUP_TIMEOUT, elapsed_ms};
use crate::provider::{CaptionAudio, CaptionMode, CaptionRequest, CaptionUpdate, Error};

const CAPTION_ROLLOVER: Duration = Duration::from_mins(9);
const CAPTION_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const ROLLOVER_MAX_WAIT: Duration = Duration::from_secs(30);
const ROLLOVER_DRAIN_RESERVE: Duration = Duration::from_secs(3);
const TRANSLATE_SILENCE_BOUNDARY: Duration = Duration::from_millis(700);
/// Non-silent 100 ms chunks (~10 s) in Translate mode without any `outputTranscription` before
/// silently refreshing the WebSocket (recovers `gemini-4-live-translate` after instrumental
/// intros). Counting delivered chunks instead of wall-clock time keeps paused loopback streams
/// from ever triggering a refresh.
const TRANSLATE_STALL_CHUNKS: u32 = 100;
/// Consecutive silent chunks (~1.2 s) or wall-clock audio gap that resets the stall counter.
const TRANSLATE_STALL_SILENT_RESET_CHUNKS: u32 = 12;
const TRANSLATE_STALL_GAP_RESET: Duration = Duration::from_secs(2);
/// Recent untranslated audio (~3 s at 100 ms/chunk) replayed on a stall rollover so lyrics that
/// started just before the refresh aren't clipped.
const TRANSLATE_STALL_PREROLL_CHUNKS: usize = 30;
/// Maximum silent WebSocket refreshes per uninterrupted non-speech stretch (`10 s`, `20 s`,
/// `40 s` backed-off thresholds). Covers instrumental intros up to ~70 s while stopping unbounded
/// reconnect churn during long pure-instrumental audio; re-armed on translation output or pause.
const TRANSLATE_STALL_MAX_REFRESHES: u32 = 3;
/// At least 200 ms (two 100 ms chunks) of real audible input authorizes a final-only SMART reply.
const MIN_AUDIBLE_CHUNKS_FOR_FINAL: u32 = 2;
/// How long local audio-only evidence (without server VAD or interim) remains fresh before
/// sustained silence expires it. Exceeds loopback pause padding (1.5 s) and delayed-final latency.
const AUDIBLE_EVIDENCE_WINDOW: Duration = Duration::from_secs(5);
/// How long an ending utterance's evidence stays valid after `ACTIVITY_END` for a delayed final.
const ENDING_UTTERANCE_EVIDENCE_WINDOW: Duration = Duration::from_secs(2);
const RECONNECT_BUFFER_MAX_CHUNKS: usize = 100;
const MAX_CONNECT_FAILURES: usize = 5;
const RECONNECT_BACKOFF_INITIAL: Duration = Duration::from_millis(500);
const RECONNECT_BACKOFF_MAX: Duration = Duration::from_secs(4);

pub(super) async fn stream(
    request: &CaptionRequest,
    audio: UnboundedReceiver<CaptionAudio>,
    on_update: &impl Fn(CaptionUpdate),
) -> Result<(), Error> {
    stream_captions_at(
        ws::URL,
        request,
        audio,
        on_update,
        CAPTION_ROLLOVER,
        CAPTION_DRAIN_TIMEOUT,
    )
    .await
}

fn captions_setup(mode: &CaptionMode) -> Value {
    match mode {
        CaptionMode::Transcribe {
            languages,
            vocabulary,
        } => json!({
            "setup": {
                "model": format!("models/{LIVE_MODEL}"),
                "generationConfig": { "responseModalities": ["TEXT"] },
                "inputAudioTranscription": {
                    "mode": "SMART",
                    "languageCodes": languages,
                    "customVocabulary": vocabulary,
                },
            }
        }),
        CaptionMode::Translate {
            model,
            target_language,
        } => json!({
            "setup": {
                "model": format!("models/{model}"),
                "generationConfig": {
                    "responseModalities": ["AUDIO"],
                    "translationConfig": {
                        "targetLanguageCode": target_language,
                        "echoTargetLanguage": true,
                    },
                },
                "outputAudioTranscription": {},
            }
        }),
    }
}

#[derive(Clone, Copy)]
struct CaptionTimings {
    rollover: Duration,
    drain: Duration,
    translate_stall_chunks: u32,
}

enum SocketExit {
    AudioClosed,
    Rollover,
    StallRollover,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MessageBoundary {
    None,
    GenerationEnd,
    TurnEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinalAcceptance {
    CurrentUtterance,
    LateEndingUtterance,
}

#[derive(Default)]
struct TranscribeEvidence {
    heard_interim: bool,
    activity_started: bool,
    audible_chunks: u32,
    last_audible_at: Option<tokio::time::Instant>,
    received_final: bool,
    ending_evidence_until: Option<tokio::time::Instant>,
}

impl TranscribeEvidence {
    fn has_fresh_audible_chunks(&self, now: tokio::time::Instant) -> bool {
        self.audible_chunks >= MIN_AUDIBLE_CHUNKS_FOR_FINAL
            && self
                .last_audible_at
                .is_some_and(|at| now.saturating_duration_since(at) <= AUDIBLE_EVIDENCE_WINDOW)
    }

    fn has_any_fresh_audible(&self, now: tokio::time::Instant) -> bool {
        self.audible_chunks > 0
            && self
                .last_audible_at
                .is_some_and(|at| now.saturating_duration_since(at) <= AUDIBLE_EVIDENCE_WINDOW)
    }

    fn has_current_evidence(&self, now: tokio::time::Instant) -> bool {
        self.heard_interim || self.activity_started || self.has_fresh_audible_chunks(now)
    }

    fn has_any_current_activity(&self, now: tokio::time::Instant) -> bool {
        self.heard_interim || self.activity_started || self.has_any_fresh_audible(now)
    }

    fn has_ending_evidence(&self, now: tokio::time::Instant) -> bool {
        self.ending_evidence_until.is_some_and(|until| now <= until)
    }

    fn has_pending_final(&self, now: tokio::time::Instant) -> bool {
        (self.has_current_evidence(now) && !self.received_final) || self.has_ending_evidence(now)
    }

    fn on_audio(&mut self, audible: bool, now: tokio::time::Instant) {
        if audible {
            if self
                .last_audible_at
                .is_some_and(|at| now.saturating_duration_since(at) > AUDIBLE_EVIDENCE_WINDOW)
            {
                self.audible_chunks = 0;
            }
            self.last_audible_at = Some(now);
            self.audible_chunks = self.audible_chunks.saturating_add(1);
            if self.audible_chunks >= MIN_AUDIBLE_CHUNKS_FOR_FINAL {
                self.received_final = false;
            }
        } else if self
            .last_audible_at
            .is_some_and(|at| now.saturating_duration_since(at) > AUDIBLE_EVIDENCE_WINDOW)
        {
            self.audible_chunks = 0;
            self.last_audible_at = None;
        }
    }

    fn on_activity_start(&mut self) {
        self.activity_started = true;
        self.received_final = false;
    }

    fn on_interim(&mut self) {
        self.heard_interim = true;
        self.received_final = false;
    }

    fn on_final(&mut self, now: tokio::time::Instant) -> Option<FinalAcceptance> {
        if self.has_ending_evidence(now) && self.has_any_current_activity(now) {
            // A delayed final for the just-ended utterance arrived after the next utterance
            // already started: accept it without wiping the new utterance's evidence or interim.
            self.ending_evidence_until = None;
            return Some(FinalAcceptance::LateEndingUtterance);
        }
        if self.has_current_evidence(now) {
            self.heard_interim = false;
            self.activity_started = false;
            self.audible_chunks = 0;
            self.last_audible_at = None;
            self.ending_evidence_until = None;
            self.received_final = true;
            return Some(FinalAcceptance::CurrentUtterance);
        }
        if self.has_ending_evidence(now) {
            self.ending_evidence_until = None;
            return Some(FinalAcceptance::CurrentUtterance);
        }
        None
    }

    /// Ends the current utterance and returns `true` when a delayed final is still expected.
    fn on_activity_end(&mut self, now: tokio::time::Instant) -> bool {
        let pending_final = !self.received_final && self.has_current_evidence(now);
        if pending_final {
            self.ending_evidence_until = Some(now + ENDING_UTTERANCE_EVIDENCE_WINDOW);
        }
        self.heard_interim = false;
        self.activity_started = false;
        self.audible_chunks = 0;
        self.last_audible_at = None;
        self.received_final = false;
        pending_final
    }
}

#[derive(Default)]
struct TranslateStallWatch {
    audible_chunks: u32,
    silent_chunks: u32,
    last_audible_at: Option<tokio::time::Instant>,
    pre_roll: VecDeque<CaptionAudio>,
    /// Consecutive stall refreshes without any intervening translation output or audio break.
    consecutive_refreshes: u32,
}

impl TranslateStallWatch {
    fn on_audio(&mut self, chunk: &CaptionAudio, now: tokio::time::Instant, count_for_stall: bool) {
        if has_wakeup_sound(chunk) {
            if self.last_audible_at.is_some_and(|last| {
                now.saturating_duration_since(last) >= TRANSLATE_STALL_GAP_RESET
            }) {
                self.reset();
            }
            self.silent_chunks = 0;
            self.last_audible_at = Some(now);
            if count_for_stall {
                self.audible_chunks = self.audible_chunks.saturating_add(1);
            }
            self.push_pre_roll(chunk);
        } else if self.audible_chunks > 0 || self.consecutive_refreshes > 0 {
            self.silent_chunks = self.silent_chunks.saturating_add(1);
            if self.silent_chunks >= TRANSLATE_STALL_SILENT_RESET_CHUNKS
                || self.last_audible_at.is_some_and(|last| {
                    now.saturating_duration_since(last) >= TRANSLATE_STALL_GAP_RESET
                })
            {
                self.reset();
            } else if self.audible_chunks > 0 {
                self.push_pre_roll(chunk);
            }
        }
    }

    fn push_pre_roll(&mut self, chunk: &CaptionAudio) {
        if self.pre_roll.len() >= TRANSLATE_STALL_PREROLL_CHUNKS {
            self.pre_roll.pop_front();
        }
        self.pre_roll.push_back(chunk.clone());
    }

    fn on_output(&mut self) {
        self.reset();
    }

    fn reset(&mut self) {
        self.reset_socket_window();
        self.consecutive_refreshes = 0;
    }

    fn reset_socket_window(&mut self) {
        self.audible_chunks = 0;
        self.silent_chunks = 0;
        self.last_audible_at = None;
        self.pre_roll.clear();
    }

    fn is_stalled(&self, threshold_chunks: u32) -> bool {
        if threshold_chunks == 0 || self.consecutive_refreshes >= TRANSLATE_STALL_MAX_REFRESHES {
            return false;
        }
        let needed = threshold_chunks.saturating_mul(1u32 << self.consecutive_refreshes);
        self.audible_chunks >= needed
    }

    fn take_pre_roll(&mut self) -> VecDeque<CaptionAudio> {
        self.audible_chunks = 0;
        self.silent_chunks = 0;
        self.last_audible_at = None;
        std::mem::take(&mut self.pre_roll)
    }

    fn on_stall_refresh(&mut self) -> VecDeque<CaptionAudio> {
        self.consecutive_refreshes = self.consecutive_refreshes.saturating_add(1);
        self.take_pre_roll()
    }
}

enum StreamMode {
    Transcribe(TranscribeEvidence),
    Translate {
        turn_boundary: bool,
        stall: TranslateStallWatch,
    },
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct DeliveryStats {
    pub(super) ws_bytes_sent: usize,
    pub(super) rx_messages: u64,
    pub(super) vad_events: u64,
    pub(super) interim_events: u64,
    pub(super) final_events: u64,
    pub(super) translation_events: u64,
    pub(super) discarded_finals: u64,
}

struct CaptionState {
    mode: StreamMode,
    socket_final: String,
    interim: String,
    /// Last interim from an utterance that saw `ACTIVITY_END` before its delayed final arrived,
    /// kept as a fallback if the socket drops before that final is delivered.
    ending_interim: String,
    last_audible: tokio::time::Instant,
    last_emitted: (String, String),
}

impl CaptionState {
    fn new(mode: &CaptionMode) -> Self {
        let mode = match mode {
            CaptionMode::Transcribe { .. } => StreamMode::Transcribe(TranscribeEvidence::default()),
            CaptionMode::Translate { .. } => StreamMode::Translate {
                turn_boundary: false,
                stall: TranslateStallWatch::default(),
            },
        };
        Self {
            mode,
            socket_final: String::new(),
            interim: String::new(),
            ending_interim: String::new(),
            last_audible: tokio::time::Instant::now(),
            last_emitted: (String::new(), String::new()),
        }
    }

    fn is_translate(&self) -> bool {
        matches!(self.mode, StreamMode::Translate { .. })
    }

    fn has_pending_transcribe_final(&self, now: tokio::time::Instant) -> bool {
        matches!(&self.mode, StreamMode::Transcribe(ev) if ev.has_pending_final(now))
    }

    fn is_transcribe_ending_pending(&self, now: tokio::time::Instant) -> bool {
        matches!(&self.mode, StreamMode::Transcribe(ev) if ev.has_ending_evidence(now))
    }

    fn transcribe_ending_deadline(&self) -> Option<tokio::time::Instant> {
        match &self.mode {
            StreamMode::Transcribe(ev) => ev.ending_evidence_until,
            StreamMode::Translate { .. } => None,
        }
    }

    fn is_translate_stalled(&self, threshold_chunks: u32) -> bool {
        matches!(&self.mode, StreamMode::Translate { stall, .. } if stall.is_stalled(threshold_chunks))
    }

    fn take_translate_pre_roll(&mut self) -> VecDeque<CaptionAudio> {
        match &mut self.mode {
            StreamMode::Translate { stall, .. } => stall.on_stall_refresh(),
            StreamMode::Transcribe(_) => VecDeque::new(),
        }
    }

    fn expire_ending_interim(&mut self, now: tokio::time::Instant) {
        if !self.ending_interim.is_empty() && !self.is_transcribe_ending_pending(now) {
            self.ending_interim.clear();
        }
    }

    fn observe_audio(&mut self, chunk: &CaptionAudio) {
        self.record_audio_at(chunk, tokio::time::Instant::now(), true);
    }

    #[cfg(test)]
    fn observe_audio_at(&mut self, chunk: &CaptionAudio, now: tokio::time::Instant) {
        self.record_audio_at(chunk, now, true);
    }

    fn observe_replayed_audio(&mut self, chunk: &CaptionAudio) {
        self.record_audio_at(chunk, tokio::time::Instant::now(), false);
    }

    fn record_audio_at(
        &mut self,
        chunk: &CaptionAudio,
        now: tokio::time::Instant,
        count_for_stall: bool,
    ) {
        if chunk.audible {
            self.last_audible = now;
        }
        match &mut self.mode {
            StreamMode::Transcribe(ev) => {
                ev.on_audio(chunk.audible, now);
                if !self.ending_interim.is_empty() && !ev.has_ending_evidence(now) {
                    self.ending_interim.clear();
                }
            }
            StreamMode::Translate { stall, .. } => stall.on_audio(chunk, now, count_for_stall),
        }
    }

    fn apply(
        &mut self,
        message: ServerMessage,
        metrics: &mut DeliveryStats,
        on_update: &impl Fn(CaptionUpdate),
    ) -> MessageBoundary {
        self.apply_at(message, tokio::time::Instant::now(), metrics, on_update)
    }

    fn apply_at(
        &mut self,
        message: ServerMessage,
        now: tokio::time::Instant,
        metrics: &mut DeliveryStats,
        on_update: &impl Fn(CaptionUpdate),
    ) -> MessageBoundary {
        metrics.rx_messages += 1;
        if message.voice_activity.is_some() {
            metrics.vad_events += 1;
        }
        let mut boundary = MessageBoundary::None;
        match &mut self.mode {
            StreamMode::Transcribe(ev) => {
                if message
                    .voice_activity
                    .as_ref()
                    .is_some_and(|activity| activity.kind == ActivityKind::ActivityStart)
                {
                    ev.on_activity_start();
                }
                if let Some(content) = message.server_content {
                    if let Some(interim) = content.interim_input_transcription {
                        let trimmed = interim.text.trim();
                        if !trimmed.is_empty() {
                            ev.on_interim();
                            metrics.interim_events += 1;
                        }
                        trimmed.clone_into(&mut self.interim);
                    }
                    if let Some(segment) = content.input_transcription
                        && !segment.text.trim().is_empty()
                    {
                        match ev.on_final(now) {
                            Some(FinalAcceptance::CurrentUtterance) => {
                                metrics.final_events += 1;
                                self.socket_final = segment.text;
                                self.interim.clear();
                                self.ending_interim.clear();
                            }
                            Some(FinalAcceptance::LateEndingUtterance) => {
                                metrics.final_events += 1;
                                self.socket_final = segment.text;
                                self.ending_interim.clear();
                            }
                            None => {
                                metrics.discarded_finals += 1;
                                tracing::debug!(
                                    dropped_chars = segment.text.len(),
                                    "dropped Gemini live captions SMART silence reply"
                                );
                            }
                        }
                    }
                }
                if message
                    .voice_activity
                    .as_ref()
                    .is_some_and(|activity| activity.kind == ActivityKind::ActivityEnd)
                {
                    if ev.on_activity_end(now) && !self.interim.is_empty() {
                        self.ending_interim = std::mem::take(&mut self.interim);
                    } else {
                        self.interim.clear();
                    }
                    boundary = MessageBoundary::TurnEnd;
                }
            }
            StreamMode::Translate {
                turn_boundary,
                stall,
            } if let Some(content) = message.server_content => {
                if let Some(output) = content.output_transcription
                    && !output.text.is_empty()
                {
                    if !output.text.trim().is_empty() {
                        metrics.translation_events += 1;
                        stall.on_output();
                    }
                    if *turn_boundary {
                        if !self.socket_final.is_empty()
                            && !self
                                .socket_final
                                .chars()
                                .last()
                                .is_some_and(char::is_whitespace)
                            && !output.text.chars().next().is_some_and(char::is_whitespace)
                        {
                            self.socket_final.push(' ');
                        }
                        *turn_boundary = false;
                    }
                    self.socket_final.push_str(&output.text);
                }
                if content.turn_complete == Some(true) {
                    *turn_boundary = true;
                    boundary = MessageBoundary::TurnEnd;
                } else if content.generation_complete == Some(true) {
                    *turn_boundary = true;
                    boundary = MessageBoundary::GenerationEnd;
                }
            }
            StreamMode::Translate { .. } => {}
        }
        self.emit_text(on_update);
        boundary
    }

    fn commit_interim(&mut self, on_update: &impl Fn(CaptionUpdate)) {
        let mut changed = false;
        if !self.ending_interim.is_empty() {
            append_boundary(&mut self.socket_final, &self.ending_interim);
            self.ending_interim.clear();
            changed = true;
        }
        if !self.interim.is_empty() {
            append_boundary(&mut self.socket_final, &self.interim);
            self.interim.clear();
            changed = true;
        }
        if changed {
            self.emit_text(on_update);
        }
    }

    fn archive_socket(&mut self, on_update: &impl Fn(CaptionUpdate)) {
        self.archive_socket_inner(tokio::time::Instant::now(), false, on_update);
    }

    fn archive_socket_for_stall(&mut self, on_update: &impl Fn(CaptionUpdate)) {
        self.archive_socket_inner(tokio::time::Instant::now(), true, on_update);
    }

    #[cfg(test)]
    fn archive_socket_at(&mut self, now: tokio::time::Instant, on_update: &impl Fn(CaptionUpdate)) {
        self.archive_socket_inner(now, false, on_update);
    }

    fn archive_socket_inner(
        &mut self,
        now: tokio::time::Instant,
        preserve_stall_backoff: bool,
        on_update: &impl Fn(CaptionUpdate),
    ) {
        if self.is_transcribe_ending_pending(now) && !self.ending_interim.is_empty() {
            append_boundary(&mut self.socket_final, &self.ending_interim);
        }
        self.ending_interim.clear();
        if !self.interim.is_empty() {
            append_boundary(&mut self.socket_final, &self.interim);
            self.interim.clear();
        }
        let finished = self.socket_final.trim().to_owned();
        self.socket_final.clear();
        self.last_emitted.0.clear();
        self.last_emitted.1.clear();
        // Reset per-utterance evidence at rollover so earlier speech on a previous socket cannot
        // authorize an unrelated silence reply on the new socket.
        match &mut self.mode {
            StreamMode::Transcribe(ev) => *ev = TranscribeEvidence::default(),
            StreamMode::Translate {
                turn_boundary,
                stall,
            } => {
                *turn_boundary = false;
                if preserve_stall_backoff {
                    stall.reset_socket_window();
                } else {
                    stall.reset();
                }
            }
        }
        if !finished.is_empty() {
            on_update(CaptionUpdate::SegmentDone(finished));
        }
    }

    fn emit_text(&mut self, on_update: &impl Fn(CaptionUpdate)) {
        let committed = self.socket_final.trim();
        if self.last_emitted.0 != committed || self.last_emitted.1 != self.interim {
            committed.clone_into(&mut self.last_emitted.0);
            self.last_emitted.1.clone_from(&self.interim);
            on_update(CaptionUpdate::Live {
                committed: committed.to_owned(),
                interim: self.interim.clone(),
            });
        }
    }
}

fn append_boundary(target: &mut String, addition: &str) {
    let addition = addition.trim();
    if addition.is_empty() {
        return;
    }
    if !target.is_empty() && !target.chars().last().is_some_and(char::is_whitespace) {
        target.push(' ');
    }
    target.push_str(addition);
}

struct PendingAudio {
    chunks: VecDeque<CaptionAudio>,
    overflowed: bool,
    notice_active: bool,
}

impl PendingAudio {
    fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            overflowed: false,
            notice_active: false,
        }
    }

    fn push_with_notice(
        &mut self,
        chunk: CaptionAudio,
        overflow_notice: &str,
        on_update: &impl Fn(CaptionUpdate),
    ) -> bool {
        let dropped = self.chunks.len() >= RECONNECT_BUFFER_MAX_CHUNKS;
        if dropped {
            self.chunks.pop_front();
            if !self.overflowed {
                self.overflowed = true;
                self.notice_active = true;
                on_update(CaptionUpdate::Notice(Some(overflow_notice.into())));
            }
        }
        self.chunks.push_back(chunk);
        dropped
    }

    fn push(&mut self, chunk: CaptionAudio, on_update: &impl Fn(CaptionUpdate)) {
        self.push_with_notice(chunk, "Reconnecting — some audio skipped", on_update);
    }

    fn push_live(&mut self, chunk: CaptionAudio, on_update: &impl Fn(CaptionUpdate)) -> bool {
        self.push_with_notice(chunk, "Slow connection — some audio skipped", on_update)
    }

    fn show_reconnecting(&mut self, on_update: &impl Fn(CaptionUpdate)) {
        if !self.overflowed && !self.notice_active {
            self.notice_active = true;
            on_update(CaptionUpdate::Notice(Some("Reconnecting…".into())));
        }
    }

    fn on_reconnected(&mut self, on_update: &impl Fn(CaptionUpdate)) {
        self.overflowed = false;
        if self.notice_active {
            self.notice_active = false;
            on_update(CaptionUpdate::Notice(None));
        }
    }
}

fn is_transient(err: &Error) -> bool {
    matches!(err, Error::Network(_) | Error::Closed(_))
}

fn reconnect_delay(attempt: usize) -> Duration {
    let shift = u32::try_from(attempt.saturating_sub(1)).unwrap_or(3).min(3);
    RECONNECT_BACKOFF_INITIAL
        .saturating_mul(1u32 << shift)
        .min(RECONNECT_BACKOFF_MAX)
}

fn parse_duration(value: &str) -> Option<Duration> {
    let secs: f64 = value.trim().strip_suffix('s')?.parse().ok()?;
    Duration::try_from_secs_f64(secs).ok()
}

pub(super) async fn stream_captions_with_stats(
    url: &str,
    request: &CaptionRequest,
    audio: UnboundedReceiver<CaptionAudio>,
    on_update: &impl Fn(CaptionUpdate),
    rollover: Duration,
    drain_timeout: Duration,
) -> (Result<(), Error>, DeliveryStats) {
    let mut metrics = DeliveryStats::default();
    let result = stream_captions_loop(
        url,
        request,
        audio,
        on_update,
        CaptionTimings {
            rollover,
            drain: drain_timeout,
            translate_stall_chunks: TRANSLATE_STALL_CHUNKS,
        },
        &mut metrics,
    )
    .await;
    tracing::debug!(
        ws_bytes_sent = metrics.ws_bytes_sent,
        rx_messages = metrics.rx_messages,
        vad_events = metrics.vad_events,
        interim_events = metrics.interim_events,
        final_events = metrics.final_events,
        translation_events = metrics.translation_events,
        discarded_finals = metrics.discarded_finals,
        "Gemini live captions delivery summary"
    );
    (result, metrics)
}

async fn stream_captions_at(
    url: &str,
    request: &CaptionRequest,
    audio: UnboundedReceiver<CaptionAudio>,
    on_update: &impl Fn(CaptionUpdate),
    rollover: Duration,
    drain_timeout: Duration,
) -> Result<(), Error> {
    stream_captions_with_stats(url, request, audio, on_update, rollover, drain_timeout)
        .await
        .0
}

async fn stream_captions_loop(
    url: &str,
    request: &CaptionRequest,
    mut audio: UnboundedReceiver<CaptionAudio>,
    on_update: &impl Fn(CaptionUpdate),
    timings: CaptionTimings,
    metrics: &mut DeliveryStats,
) -> Result<(), Error> {
    let mut state = CaptionState::new(&request.mode);
    let mut pending = PendingAudio::new();
    let mut audio_closed = false;
    let mut connect_failures = 0usize;
    let mut reconnecting = false;

    loop {
        let outcome = match connect_and_setup_captions(
            url,
            request,
            &mut audio,
            &mut audio_closed,
            &mut pending,
            reconnecting,
            on_update,
        )
        .await
        {
            Ok(Some(socket)) => {
                reconnecting = false;
                pending.on_reconnected(on_update);
                run_captions_socket(
                    socket,
                    &mut state,
                    &mut audio,
                    &mut audio_closed,
                    &mut pending,
                    timings,
                    metrics,
                    on_update,
                )
                .await
            }
            Ok(None) => return Ok(()),
            Err(err) => Err((err, false)),
        };

        match outcome {
            Ok(SocketExit::AudioClosed) => return Ok(()),
            Ok(SocketExit::Rollover) => {
                connect_failures = 0;
                state.archive_socket(on_update);
            }
            Ok(SocketExit::StallRollover) => {
                connect_failures = 0;
                state.archive_socket_for_stall(on_update);
            }
            Err((err, made_progress)) => {
                state.archive_socket(on_update);
                if matches!(err, Error::Idle) {
                    // Gemini ends a session that hears nothing for two minutes, and silence is
                    // normal in a meeting: discard queued silence and wait for sound before
                    // reconnecting quietly.
                    while pending.chunks.front().is_some_and(|c| !has_wakeup_sound(c)) {
                        pending.chunks.pop_front();
                    }
                    if pending.chunks.is_empty()
                        && (audio_closed
                            || !wait_for_sound(&mut audio, &mut pending, on_update).await)
                    {
                        return Ok(());
                    }
                    connect_failures = 0;
                    continue;
                }
                if !is_transient(&err) {
                    return Err(err);
                }
                if audio_closed {
                    return Ok(());
                }
                if made_progress {
                    connect_failures = 0;
                }
                connect_failures += 1;
                if connect_failures >= MAX_CONNECT_FAILURES {
                    return Err(err);
                }
                reconnecting = true;
                pending.show_reconnecting(on_update);
                if !backoff_draining_audio(
                    reconnect_delay(connect_failures),
                    &mut audio,
                    &mut audio_closed,
                    &mut pending,
                    on_update,
                )
                .await
                {
                    return Ok(());
                }
            }
        }
    }
}

async fn connect_and_setup_captions(
    url: &str,
    request: &CaptionRequest,
    audio: &mut UnboundedReceiver<CaptionAudio>,
    audio_closed: &mut bool,
    pending: &mut PendingAudio,
    reconnecting: bool,
    on_update: &impl Fn(CaptionUpdate),
) -> Result<Option<Socket>, Error> {
    let connect_and_setup = async {
        let mut socket = connect_socket(url, &request.key).await?;
        let setup_start = Instant::now();
        send(
            &mut socket,
            &captions_setup(&request.mode),
            "captions_setup",
        )
        .await?;
        tokio::time::timeout(SETUP_TIMEOUT, async {
            while receive(&mut socket, "captions_setup")
                .await?
                .setup_complete
                .is_none()
            {}
            Ok::<_, Error>(())
        })
        .await
        .map_err(|_| {
            tracing::warn!(stage = "captions_setup", "Gemini request timed out");
            Error::Closed("Gemini timed out starting the session".into())
        })??;
        tracing::debug!(
            setup_ms = elapsed_ms(setup_start),
            "Gemini live captions setup complete"
        );
        Ok(socket)
    };
    tokio::pin!(connect_and_setup);

    loop {
        tokio::select! {
            result = &mut connect_and_setup => return result.map(Some),
            chunk = audio.recv(), if !*audio_closed => match chunk {
                Some(chunk) if !chunk.pcm.is_empty() => pending.push(chunk, on_update),
                Some(_) => {}
                None => {
                    *audio_closed = true;
                    if reconnecting || pending.chunks.is_empty() {
                        return Ok(None);
                    }
                }
            },
        }
    }
}

/// Minimum 16-bit PCM peak (~-60 dBFS) that wakes an idle-closed captions session. Zero-filled
/// loopback buffers and sub-gate digital noise stay below this floor, while quiet speech that the
/// leveler can recover rises above it even when raw pre-gain level is below `RAW_AUDIBLE_DBFS`.
const IDLE_WAKE_PEAK_THRESHOLD: i16 = 32;

fn has_wakeup_sound(chunk: &CaptionAudio) -> bool {
    if chunk.pcm.is_empty() {
        return false;
    }
    if chunk.audible {
        return true;
    }
    chunk
        .pcm
        .as_chunks::<2>()
        .0
        .iter()
        .any(|&pair| i16::from_le_bytes(pair).saturating_abs() > IDLE_WAKE_PEAK_THRESHOLD)
}

/// Waits for the next non-silent chunk of sound and queues it. Returns `false` if captions stopped
/// first.
async fn wait_for_sound(
    audio: &mut UnboundedReceiver<CaptionAudio>,
    pending: &mut PendingAudio,
    on_update: &impl Fn(CaptionUpdate),
) -> bool {
    loop {
        match audio.recv().await {
            Some(chunk) if !has_wakeup_sound(&chunk) => {}
            Some(chunk) => {
                pending.push(chunk, on_update);
                return true;
            }
            None => return false,
        }
    }
}

async fn backoff_draining_audio(
    delay: Duration,
    audio: &mut UnboundedReceiver<CaptionAudio>,
    audio_closed: &mut bool,
    pending: &mut PendingAudio,
    on_update: &impl Fn(CaptionUpdate),
) -> bool {
    let wake = tokio::time::Instant::now() + delay;
    loop {
        tokio::select! {
            chunk = audio.recv(), if !*audio_closed => match chunk {
                Some(chunk) if !chunk.pcm.is_empty() => pending.push(chunk, on_update),
                Some(_) => {}
                None => {
                    *audio_closed = true;
                    return false;
                }
            },
            () = tokio::time::sleep_until(wake) => return !*audio_closed,
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal socket loop threading state, audio channel, and delivery counters"
)]
async fn run_captions_socket(
    mut socket: Socket,
    state: &mut CaptionState,
    audio: &mut UnboundedReceiver<CaptionAudio>,
    audio_closed: &mut bool,
    pending: &mut PendingAudio,
    timings: CaptionTimings,
    metrics: &mut DeliveryStats,
    on_update: &impl Fn(CaptionUpdate),
) -> Result<SocketExit, (Error, bool)> {
    let connected_at = tokio::time::Instant::now();
    state.last_audible = connected_at;
    let mut made_progress = false;
    let fail = |err: Error, progressed: bool| {
        (
            err,
            progressed || connected_at.elapsed() >= Duration::from_secs(10),
        )
    };

    let mut replay_remaining = pending.chunks.len();
    while replay_remaining > 0 {
        let dropped = drain_ready_audio(audio, audio_closed, pending, on_update);
        replay_remaining = replay_remaining.saturating_sub(dropped);
        if replay_remaining == 0 {
            break;
        }
        let Some(chunk) = pending.chunks.front() else {
            break;
        };
        if !chunk.pcm.is_empty() {
            state.observe_replayed_audio(chunk);
            if let Err(err) = send_audio(&mut socket, &chunk.pcm, "captions_stream").await {
                return Err(fail(err, made_progress));
            }
            metrics.ws_bytes_sent += chunk.pcm.len();
        }
        pending.chunks.pop_front();
        replay_remaining -= 1;
    }

    let exit_reason = if *audio_closed && pending.chunks.is_empty() {
        SocketExit::AudioClosed
    } else {
        stream_until_boundary(
            &mut socket,
            state,
            audio,
            audio_closed,
            pending,
            &mut made_progress,
            timings,
            metrics,
            on_update,
        )
        .await
        .map_err(|err| fail(err, made_progress))?
    };

    if matches!(exit_reason, SocketExit::StallRollover) {
        // Stalled translate session had no output for `translate_stall`; skip draining and replay
        // the recent untranslated audio (plus any still-queued chunks) onto a fresh socket.
        let mut replay = state.take_translate_pre_roll();
        for chunk in std::mem::take(&mut pending.chunks) {
            if replay.len() >= RECONNECT_BUFFER_MAX_CHUNKS {
                replay.pop_front();
            }
            replay.push_back(chunk);
        }
        pending.chunks = replay;
        socket.close(None).await.ok();
        return Ok(SocketExit::StallRollover);
    }

    drain_captions_socket(
        &mut socket,
        state,
        audio,
        audio_closed,
        pending,
        timings.drain,
        metrics,
        on_update,
    )
    .await
    .map_err(|err| fail(err, made_progress))?;

    socket.close(None).await.ok();
    if *audio_closed && pending.chunks.is_empty() {
        state.commit_interim(on_update);
        Ok(SocketExit::AudioClosed)
    } else {
        Ok(exit_reason)
    }
}

fn drain_ready_audio(
    audio: &mut UnboundedReceiver<CaptionAudio>,
    audio_closed: &mut bool,
    pending: &mut PendingAudio,
    on_update: &impl Fn(CaptionUpdate),
) -> usize {
    if *audio_closed {
        return 0;
    }
    let mut dropped = 0;
    loop {
        match audio.try_recv() {
            Ok(chunk) if !chunk.pcm.is_empty() => {
                if pending.push_live(chunk, on_update) {
                    dropped += 1;
                }
            }
            Ok(_) => {}
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                *audio_closed = true;
                break;
            }
        }
    }
    dropped
}

fn handle_stream_message(
    message: ServerMessage,
    state: &mut CaptionState,
    rollover_deadline: &mut Option<tokio::time::Instant>,
    made_progress: &mut bool,
    metrics: &mut DeliveryStats,
    on_update: &impl Fn(CaptionUpdate),
) -> bool {
    *made_progress = true;
    if let Some(go_away) = message.go_away.as_ref() {
        let now = tokio::time::Instant::now();
        let time_left = go_away
            .time_left
            .as_deref()
            .and_then(parse_duration)
            .unwrap_or(Duration::ZERO);
        let capped = (now + ROLLOVER_MAX_WAIT).min(
            (now + time_left)
                .checked_sub(ROLLOVER_DRAIN_RESERVE)
                .unwrap_or(now),
        );
        *rollover_deadline = Some(rollover_deadline.map_or(capped, |d| d.min(capped)));
        tracing::debug!(
            time_left_ms = u64::try_from(time_left.as_millis()).unwrap_or(u64::MAX),
            "Gemini GoAway received; armed live captions rollover"
        );
    }
    let boundary = state.apply(message, metrics, on_update);
    rollover_deadline.is_some_and(|deadline| {
        boundary != MessageBoundary::None || tokio::time::Instant::now() >= deadline
    })
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal socket select loop threading state and delivery counters"
)]
async fn stream_until_boundary(
    socket: &mut Socket,
    state: &mut CaptionState,
    audio: &mut UnboundedReceiver<CaptionAudio>,
    audio_closed: &mut bool,
    pending: &mut PendingAudio,
    made_progress: &mut bool,
    timings: CaptionTimings,
    metrics: &mut DeliveryStats,
    on_update: &impl Fn(CaptionUpdate),
) -> Result<SocketExit, Error> {
    let rollover_at = tokio::time::Instant::now() + timings.rollover;
    let mut rollover_deadline: Option<tokio::time::Instant> = None;
    let is_translate = state.is_translate();

    loop {
        drain_ready_audio(audio, audio_closed, pending, on_update);
        if pending.chunks.is_empty() {
            if *audio_closed {
                return Ok(SocketExit::AudioClosed);
            }
            if pending.notice_active {
                pending.on_reconnected(on_update);
            }
        }

        let hard_deadline = rollover_deadline.unwrap_or(rollover_at);
        let silence_deadline = state.last_audible + TRANSLATE_SILENCE_BOUNDARY;
        let has_queued = !pending.chunks.is_empty();

        let incoming_message = if has_queued {
            tokio::select! {
                biased;
                () = tokio::time::sleep_until(rollover_at), if rollover_deadline.is_none() => {
                    rollover_deadline = Some(tokio::time::Instant::now() + ROLLOVER_MAX_WAIT);
                    tracing::debug!("Gemini live captions rollover timer reached");
                    continue;
                }
                () = tokio::time::sleep_until(hard_deadline), if rollover_deadline.is_some() => {
                    return Ok(SocketExit::Rollover);
                }
                () = tokio::time::sleep_until(silence_deadline), if is_translate && rollover_deadline.is_some() => {
                    return Ok(SocketExit::Rollover);
                }
                message = receive(socket, "captions_stream") => Some(message?),
                () = std::future::ready(()) => None,
            }
        } else {
            tokio::select! {
                chunk = audio.recv() => match chunk {
                    Some(chunk) if !chunk.pcm.is_empty() => {
                        pending.push_live(chunk, on_update);
                        drain_ready_audio(audio, audio_closed, pending, on_update);
                        None
                    }
                    Some(_) => continue,
                    None => {
                        *audio_closed = true;
                        return Ok(SocketExit::AudioClosed);
                    }
                },
                message = receive(socket, "captions_stream") => Some(message?),
                () = tokio::time::sleep_until(rollover_at), if rollover_deadline.is_none() => {
                    rollover_deadline = Some(tokio::time::Instant::now() + ROLLOVER_MAX_WAIT);
                    tracing::debug!("Gemini live captions rollover timer reached");
                    continue;
                }
                () = tokio::time::sleep_until(hard_deadline), if rollover_deadline.is_some() => {
                    return Ok(SocketExit::Rollover);
                }
                () = tokio::time::sleep_until(silence_deadline), if is_translate && rollover_deadline.is_some() => {
                    return Ok(SocketExit::Rollover);
                }
            }
        };

        if let Some(message) = incoming_message {
            if handle_stream_message(
                message,
                state,
                &mut rollover_deadline,
                made_progress,
                metrics,
                on_update,
            ) {
                return Ok(SocketExit::Rollover);
            }
            continue;
        }

        if let Some(chunk) = pending.chunks.front() {
            state.observe_audio(chunk);
            send_audio(socket, &chunk.pcm, "captions_stream").await?;
            metrics.ws_bytes_sent += chunk.pcm.len();
            pending.chunks.pop_front();
            if rollover_deadline.is_none()
                && state.is_translate_stalled(timings.translate_stall_chunks)
            {
                tracing::debug!(
                    chunks = timings.translate_stall_chunks,
                    "Gemini live translate stalled without output; refreshing session"
                );
                return Ok(SocketExit::StallRollover);
            }
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal drain loop threading state, pending buffer, and delivery counters"
)]
async fn drain_captions_socket(
    socket: &mut Socket,
    state: &mut CaptionState,
    audio: &mut UnboundedReceiver<CaptionAudio>,
    audio_closed: &mut bool,
    pending: &mut PendingAudio,
    drain_timeout: Duration,
    metrics: &mut DeliveryStats,
    on_update: &impl Fn(CaptionUpdate),
) -> Result<(), Error> {
    if let Err(err) = send(
        socket,
        &json!({ "realtimeInput": { "audioStreamEnd": true } }),
        "captions_drain",
    )
    .await
    {
        if *audio_closed {
            return Ok(());
        }
        return Err(err);
    }
    let drain_start = tokio::time::Instant::now();
    state.expire_ending_interim(drain_start);
    let base_deadline = drain_start + drain_timeout;
    let pending_deadline = (drain_start + ENDING_UTTERANCE_EVIDENCE_WINDOW).max(base_deadline);
    let max_deadline = base_deadline + ENDING_UTTERANCE_EVIDENCE_WINDOW;
    let mut saw_turn_end = state.is_transcribe_ending_pending(drain_start);
    loop {
        let now = tokio::time::Instant::now();
        let deadline = if let Some(until) = state.transcribe_ending_deadline() {
            base_deadline.max(until).min(max_deadline)
        } else if state.has_pending_transcribe_final(now) {
            pending_deadline
        } else {
            base_deadline
        };
        tokio::select! {
            chunk = audio.recv(), if !*audio_closed => match chunk {
                Some(chunk) if !chunk.pcm.is_empty() => pending.push(chunk, on_update),
                Some(_) => {}
                None => *audio_closed = true,
            },
            message = receive(socket, "captions_drain") => match message {
                Ok(message) => {
                    if state.apply(message, metrics, on_update) == MessageBoundary::TurnEnd {
                        saw_turn_end = true;
                    }
                    if saw_turn_end && !state.has_pending_transcribe_final(tokio::time::Instant::now()) {
                        return Ok(());
                    }
                }
                Err(Error::Closed(_) | Error::Idle) => return Ok(()),
                Err(err) => {
                    if *audio_closed {
                        return Ok(());
                    }
                    return Err(err);
                }
            },
            () = tokio::time::sleep_until(deadline) => return Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_tungstenite::tungstenite::protocol::CloseFrame;
    use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

    use super::super::TRANSLATE_MODEL;
    use super::super::test_support::{END, final_text, install_crypto_provider};
    use super::{RECONNECT_BUFFER_MAX_CHUNKS, stream_captions_at};
    use crate::keys::ApiKey;
    use crate::provider::{CaptionAudio, CaptionMode, CaptionRequest, CaptionUpdate, Error};

    type ServerWs = tokio_tungstenite::WebSocketStream<TcpStream>;

    /// 100 ms of "speech" tagged for ordering checks. Every third chunk is a quiet breath so the
    /// speech check sees a voice rising above its floor, as it does with a real one.
    fn audible_chunk(tag: u16) -> CaptionAudio {
        let amplitude: i16 = if tag.is_multiple_of(3) { 300 } else { 6_000 };
        let mut chunk = vec![0u8; crate::audio::CHUNK_BYTES];
        for sample in chunk.as_chunks_mut::<2>().0 {
            *sample = amplitude.to_le_bytes();
        }
        chunk[..2].copy_from_slice(&tag.to_le_bytes());
        CaptionAudio {
            pcm: chunk,
            audible: true,
        }
    }

    fn silent_chunk() -> CaptionAudio {
        CaptionAudio {
            pcm: vec![0u8; crate::audio::CHUNK_BYTES],
            audible: false,
        }
    }

    async fn accept_ws(listener: &TcpListener) -> (ServerWs, serde_json::Value) {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut ws = tokio_tungstenite::accept_async(stream)
            .await
            .expect("handshake");
        let setup_json = recv_json(&mut ws).await;
        ws.send(Message::text(r#"{"setupComplete":{}}"#))
            .await
            .expect("setupComplete");
        (ws, setup_json)
    }

    async fn recv_json(ws: &mut ServerWs) -> serde_json::Value {
        match ws.next().await.expect("ws msg").expect("ws ok") {
            Message::Text(text) => serde_json::from_str(&text).expect("valid json text"),
            other => panic!("expected text message, got {other:?}"),
        }
    }

    async fn wait_for(
        updates: &Mutex<Vec<CaptionUpdate>>,
        pred: impl Fn(&[CaptionUpdate]) -> bool,
    ) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if pred(&updates.lock().expect("lock")) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for caption update");
    }

    async fn read_audio_until_end(
        ws: &mut ServerWs,
        tags: &Mutex<Vec<u16>>,
        go_away_at: Option<u16>,
    ) {
        let mut go_away_sent = false;
        while let Some(Ok(msg)) = ws.next().await {
            let Message::Text(text) = msg else {
                break;
            };
            let json: serde_json::Value = serde_json::from_str(&text).expect("valid json");
            if let Some(tag) = chunk_tag(&json) {
                tags.lock().expect("lock").push(tag);
                if let Some(at) = go_away_at
                    && !go_away_sent
                    && tag >= at
                {
                    go_away_sent = true;
                    ws.send(Message::text(r#"{"goAway":{"timeLeft":"2.12s"}}"#))
                        .await
                        .expect("send goAway");
                }
            } else if is_audio_stream_end(&json) {
                return;
            }
        }
    }

    fn chunk_tag(msg: &serde_json::Value) -> Option<u16> {
        let data = msg.pointer("/realtimeInput/audio/data")?.as_str()?;
        let bytes = BASE64.decode(data).ok()?;
        Some(u16::from_le_bytes(bytes.get(..2)?.try_into().ok()?))
    }

    fn is_audio_stream_end(msg: &serde_json::Value) -> bool {
        msg.pointer("/realtimeInput/audioStreamEnd")
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    }

    #[tokio::test]
    async fn captions_transcribe_cumulative_replaces_and_clears_interim_and_keeps_short_speech() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();
        let (silence_done_tx, silence_done_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(async move {
            let (mut ws, setup_json) = accept_ws(&listener).await;
            assert_eq!(
                setup_json
                    .pointer("/setup/model")
                    .and_then(serde_json::Value::as_str),
                Some("models/gemini-3.5-transcribe-live")
            );
            assert!(setup_json.pointer("/setup/realtimeInputConfig").is_none());
            assert_eq!(
                setup_json
                    .pointer("/setup/inputAudioTranscription/mode")
                    .and_then(serde_json::Value::as_str),
                Some("SMART")
            );
            assert_eq!(
                setup_json.pointer("/setup/inputAudioTranscription/languageCodes"),
                Some(&serde_json::json!(["bn-BD", "en-US"]))
            );
            assert_eq!(
                setup_json.pointer("/setup/inputAudioTranscription/customVocabulary"),
                Some(&serde_json::json!(["Typeaway"]))
            );

            let _silent = recv_json(&mut ws).await;
            ws.send(Message::text(final_text("I'm ready to help!")))
                .await
                .expect("silence reply");
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = silence_done_tx.send(());

            let _a1 = recv_json(&mut ws).await;
            let _a2 = recv_json(&mut ws).await;
            for msg in [
                final_text("Short remark."),
                r#"{"serverContent":{"interimInputTranscription":{"text":"Next"}}}"#.into(),
                final_text("Short remark. Next sentence."),
                r#"{"serverContent":{"interimInputTranscription":{"text":"Trailing"}}}"#.into(),
                END.into(),
            ] {
                ws.send(Message::text(msg)).await.expect("send caption");
            }
            assert!(is_audio_stream_end(&recv_json(&mut ws).await));
            ws.send(Message::text(END)).await.expect("drain end");
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Transcribe {
                languages: vec!["bn-BD".into(), "en-US".into()],
                vocabulary: vec!["Typeaway".into()],
            },
        };
        tx.send(silent_chunk()).expect("send silent");
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                Duration::from_secs(60),
                Duration::from_secs(1),
            )
            .await
        });

        silence_done_rx.await.expect("silence phase done");
        assert!(updates.lock().expect("lock").is_empty());
        tx.send(audible_chunk(1)).expect("send a1");
        tx.send(audible_chunk(2)).expect("send a2");
        wait_for(&updates, |u| u.len() >= 5).await;
        drop(tx);
        client.await.expect("join").expect("stream succeeded");
        server.await.expect("server");
        let expected = [
            ("Short remark.", ""),
            ("Short remark.", "Next"),
            ("Short remark. Next sentence.", ""),
            ("Short remark. Next sentence.", "Trailing"),
            ("Short remark. Next sentence.", ""),
            // Server closed on stop without emitting a final for "Trailing", so stop commits the
            // retained ending interim rather than dropping words already shown on screen.
            ("Short remark. Next sentence. Trailing", ""),
        ]
        .map(|(c, i)| CaptionUpdate::Live {
            committed: c.into(),
            interim: i.into(),
        });
        assert_eq!(updates.lock().expect("lock").as_slice(), expected);
    }

    #[tokio::test]
    async fn captions_translate_setup_and_incremental_deltas() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();

        let server = tokio::spawn(async move {
            let (mut ws, setup_json) = accept_ws(&listener).await;
            assert_eq!(
                setup_json
                    .pointer("/setup/model")
                    .and_then(serde_json::Value::as_str),
                Some("models/gemini-4-live-translate")
            );
            assert_eq!(
                setup_json.pointer("/setup/generationConfig/responseModalities"),
                Some(&serde_json::json!(["AUDIO"]))
            );
            assert_eq!(
                setup_json
                    .pointer("/setup/generationConfig/translationConfig/targetLanguageCode")
                    .and_then(serde_json::Value::as_str),
                Some("en")
            );
            assert_eq!(
                setup_json
                    .pointer("/setup/generationConfig/translationConfig/echoTargetLanguage")
                    .and_then(serde_json::Value::as_bool),
                Some(true)
            );
            assert_eq!(
                setup_json.pointer("/setup/outputAudioTranscription"),
                Some(&serde_json::json!({}))
            );

            let _chunk = recv_json(&mut ws).await;
            for msg in [
                r#"{"serverContent":{"outputTranscription":{"languageCode":"en"}}}"#,
                r#"{"serverContent":{"modelTurn":{"parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AAAA"}}]},"outputTranscription":{"text":"Hel"}}}"#,
                r#"{"serverContent":{"outputTranscription":{"text":"lo"}}}"#,
                r#"{"serverContent":{"outputTranscription":{"text":" world."},"turnComplete":true}}"#,
                r#"{"serverContent":{"outputTranscription":{"text":"Second turn."},"turnComplete":true}}"#,
            ] {
                ws.send(Message::text(msg)).await.expect("send translate");
            }
            assert!(is_audio_stream_end(&recv_json(&mut ws).await));
            ws.send(Message::text(r#"{"serverContent":{"turnComplete":true}}"#))
                .await
                .expect("drain turnComplete");
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Translate {
                model: TRANSLATE_MODEL,
                target_language: "en".into(),
            },
        };
        tx.send(audible_chunk(1)).expect("send chunk");
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                Duration::from_secs(60),
                Duration::from_secs(1),
            )
            .await
        });

        wait_for(&updates, |u| u.len() >= 4).await;
        drop(tx);
        client.await.expect("join").expect("translate succeeded");
        server.await.expect("server");
        let expected = ["Hel", "Hello", "Hello world.", "Hello world. Second turn."].map(|c| {
            CaptionUpdate::Live {
                committed: c.into(),
                interim: String::new(),
            }
        });
        assert_eq!(updates.lock().expect("lock").as_slice(), expected);
    }

    #[tokio::test]
    async fn captions_rollover_on_go_away_buffers_only_post_stream_end_audio() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();
        let sock1_tags = Arc::new(Mutex::new(Vec::new()));
        let sock2_tags = Arc::new(Mutex::new(Vec::new()));
        let s1_tags = Arc::clone(&sock1_tags);
        let s2_tags = Arc::clone(&sock2_tags);

        let server = tokio::spawn(async move {
            let (mut ws1, _) = accept_ws(&listener).await;
            read_audio_until_end(&mut ws1, &s1_tags, Some(2)).await;
            tokio::time::sleep(Duration::from_millis(70)).await;
            ws1.send(Message::text(final_text("Part one.")))
                .await
                .expect("part one");
            ws1.send(Message::text(END)).await.expect("end 1");

            let (mut ws2, _) = accept_ws(&listener).await;
            read_audio_until_end(&mut ws2, &s2_tags, None).await;
            ws2.send(Message::text(final_text("Part two.")))
                .await
                .expect("part two");
            ws2.send(Message::text(END)).await.expect("end 2");
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Transcribe {
                languages: Vec::new(),
                vocabulary: Vec::new(),
            },
        };
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                Duration::from_secs(600),
                Duration::from_secs(1),
            )
            .await
        });

        let mut total_sent = 0u16;
        for tag in 1..=60u16 {
            tx.send(audible_chunk(tag)).expect("send chunk");
            total_sent = tag;
            tokio::time::sleep(Duration::from_millis(25)).await;
            if sock2_tags.lock().expect("lock").len() >= 2 {
                break;
            }
        }
        drop(tx);

        tokio::time::timeout(Duration::from_secs(3), client)
            .await
            .expect("rollover completed promptly")
            .expect("join")
            .expect("rollover succeeded");
        server.await.expect("server");

        let tags1 = sock1_tags.lock().expect("lock").clone();
        let tags2 = sock2_tags.lock().expect("lock").clone();
        assert_ne!(tags1, Vec::<u16>::new());
        assert!(tags2.len() >= 2);
        let mut combined = tags1.clone();
        combined.extend_from_slice(&tags2);
        let expected: Vec<u16> = (1..=total_sent).collect();
        assert_eq!(combined, expected, "s1={tags1:?}, s2={tags2:?}");
        let recorded = updates.lock().expect("lock").clone();
        assert!(
            recorded.contains(&CaptionUpdate::SegmentDone("Part one.".into())),
            "s1={tags1:?}, updates={recorded:?}"
        );
        assert_eq!(
            recorded.last(),
            Some(&CaptionUpdate::Live {
                committed: "Part two.".into(),
                interim: String::new(),
            })
        );
    }

    #[tokio::test]
    async fn captions_stop_flushes_queued_audio_and_drains_delayed_final_response() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();

        for tag in [10, 11, 12] {
            tx.send(audible_chunk(tag)).expect("send queued");
        }
        drop(tx);

        let seen_tags = Arc::new(Mutex::new(Vec::new()));
        let seen_tags_srv = Arc::clone(&seen_tags);
        let server = tokio::spawn(async move {
            let (mut ws, _) = accept_ws(&listener).await;
            read_audio_until_end(&mut ws, &seen_tags_srv, None).await;
            tokio::time::sleep(Duration::from_millis(80)).await;
            ws.send(Message::text(final_text("Final words after stop.")))
                .await
                .expect("delayed final");
            ws.send(Message::text(END)).await.expect("drain end");
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Transcribe {
                languages: Vec::new(),
                vocabulary: Vec::new(),
            },
        };
        stream_captions_at(
            &format!("ws://{addr}/ws"),
            &req,
            rx,
            &move |u| updates_cb.lock().expect("lock").push(u),
            Duration::from_secs(60),
            Duration::from_secs(1),
        )
        .await
        .expect("stop flush succeeded");
        server.await.expect("server");

        assert_eq!(seen_tags.lock().expect("lock").as_slice(), [10, 11, 12]);
        assert_eq!(
            updates.lock().expect("lock").last(),
            Some(&CaptionUpdate::Live {
                committed: "Final words after stop.".into(),
                interim: String::new(),
            })
        );
    }

    #[tokio::test]
    async fn captions_transient_drop_commits_interim_reconnects_and_warns_on_overflow() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();
        let replayed_tags = Arc::new(Mutex::new(Vec::new()));
        let replayed_srv = Arc::clone(&replayed_tags);
        let total_overflow_chunks = u16::try_from(RECONNECT_BUFFER_MAX_CHUNKS + 5).expect("fits");

        let server = tokio::spawn(async move {
            let (mut ws1, _) = accept_ws(&listener).await;
            for _ in 0..3 {
                recv_json(&mut ws1).await;
            }
            ws1.send(Message::text(final_text("Before drop.")))
                .await
                .expect("before drop");
            ws1.send(Message::text(
                r#"{"serverContent":{"interimInputTranscription":{"text":"Half finished"}}}"#,
            ))
            .await
            .expect("interim before drop");
            tokio::time::sleep(Duration::from_millis(30)).await;
            drop(ws1);

            let (mut ws2, _) = accept_ws(&listener).await;
            read_audio_until_end(&mut ws2, &replayed_srv, None).await;
            ws2.send(Message::text(final_text("After reconnect.")))
                .await
                .expect("after reconnect");
            ws2.send(Message::text(END)).await.expect("end 2");
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Transcribe {
                languages: Vec::new(),
                vocabulary: Vec::new(),
            },
        };
        // A quiet breath first, then speech, so the first socket's final text counts.
        tx.send(audible_chunk(3)).expect("initial quiet chunk");
        tx.send(audible_chunk(1)).expect("initial chunk 1");
        tx.send(audible_chunk(2)).expect("initial chunk 2");
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                Duration::from_secs(600),
                Duration::from_secs(1),
            )
            .await
        });

        wait_for(&updates, |u| {
            u.contains(&CaptionUpdate::Notice(Some("Reconnecting…".into())))
        })
        .await;
        for tag in 1..=total_overflow_chunks {
            tx.send(audible_chunk(tag)).expect("send buffered chunk");
        }
        wait_for(&updates, |u| u.contains(&CaptionUpdate::Notice(None))).await;
        drop(tx);

        client.await.expect("join").expect("reconnected succeeded");
        server.await.expect("server");

        let expected_replayed: Vec<u16> = (6..=total_overflow_chunks).collect();
        assert_eq!(
            replayed_tags.lock().expect("lock").as_slice(),
            expected_replayed
        );
        let recorded = updates.lock().expect("lock").clone();
        assert!(recorded.contains(&CaptionUpdate::SegmentDone(
            "Before drop. Half finished".into()
        )));
        assert!(recorded.contains(&CaptionUpdate::Notice(Some("Reconnecting…".into()))));
        assert!(recorded.contains(&CaptionUpdate::Notice(Some(
            "Reconnecting — some audio skipped".into()
        ))));
        assert!(recorded.contains(&CaptionUpdate::Notice(None)));
        assert_eq!(
            recorded.last(),
            Some(&CaptionUpdate::Live {
                committed: "After reconnect.".into(),
                interim: String::new(),
            })
        );
    }

    #[tokio::test]
    async fn captions_policy_1008_fails_fast_as_refused() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (_tx, rx) = mpsc::unbounded_channel();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(stream)
                .await
                .expect("handshake");
            let _setup = recv_json(&mut ws).await;
            ws.send(Message::Close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "Unknown field in setup".into(),
            })))
            .await
            .expect("send 1008");
            assert!(
                tokio::time::timeout(Duration::from_millis(120), listener.accept())
                    .await
                    .is_err(),
                "fatal 1008 must not retry"
            );
        });

        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Translate {
                model: TRANSLATE_MODEL,
                target_language: "en".into(),
            },
        };
        let err = tokio::time::timeout(
            Duration::from_secs(1),
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &|_| {},
                Duration::from_secs(60),
                Duration::from_secs(1),
            ),
        )
        .await
        .expect("1008 failed fast")
        .expect_err("1008 must fail");

        assert!(
            matches!(err, Error::Refused(ref msg) if msg.contains("1008")),
            "got {err:?}"
        );
        server.await.expect("server");
    }

    #[tokio::test]
    async fn captions_idle_close_waits_for_sound_then_reconnects_quietly() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();
        let (silence_seen, silence_checked) = tokio::sync::oneshot::channel();
        let tags = Arc::new(Mutex::new(Vec::new()));
        let tags_srv = Arc::clone(&tags);

        let server = tokio::spawn(async move {
            let (mut ws1, _) = accept_ws(&listener).await;
            let _first = recv_json(&mut ws1).await;
            ws1.send(Message::Close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "Session closed due to client inactivity".into(),
            })))
            .await
            .expect("send idle close");
            assert!(
                tokio::time::timeout(Duration::from_millis(200), listener.accept())
                    .await
                    .is_err(),
                "no reconnect while it's silent"
            );
            silence_seen.send(()).expect("test waiting");
            let (mut ws2, _) = accept_ws(&listener).await;
            read_audio_until_end(&mut ws2, &tags_srv, None).await;
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Transcribe {
                languages: Vec::new(),
                vocabulary: Vec::new(),
            },
        };
        tx.send(audible_chunk(1)).expect("first sound");
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                Duration::from_secs(600),
                Duration::from_millis(200),
            )
            .await
        });

        silence_checked.await.expect("server checked the silence");
        tx.send(audible_chunk(2)).expect("sound again");
        tokio::time::timeout(Duration::from_secs(3), async {
            while tags.lock().expect("lock").is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the new connection heard the sound");
        drop(tx);

        tokio::time::timeout(Duration::from_secs(3), client)
            .await
            .expect("finished")
            .expect("join")
            .expect("an idle close isn't an error");
        server.await.expect("server");
        assert_eq!(tags.lock().expect("lock").as_slice(), [2]);
        let recorded = updates.lock().expect("lock").clone();
        assert!(
            !recorded
                .iter()
                .any(|u| matches!(u, CaptionUpdate::Notice(_))),
            "no reconnect notice for silence: {recorded:?}"
        );
    }

    #[tokio::test]
    async fn captions_idle_close_ignores_zero_pcm_and_wakes_on_quiet_speech() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();
        let (idle_closed_tx, idle_closed_rx) = tokio::sync::oneshot::channel();
        let (zeros_checked_tx, zeros_checked_rx) = tokio::sync::oneshot::channel();
        let tags = Arc::new(Mutex::new(Vec::new()));
        let tags_srv = Arc::clone(&tags);

        let server = tokio::spawn(async move {
            let (mut ws1, _) = accept_ws(&listener).await;
            let _first = recv_json(&mut ws1).await;
            ws1.send(Message::Close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "Session closed due to client inactivity".into(),
            })))
            .await
            .expect("send idle close");
            idle_closed_tx.send(()).expect("notify idle close");
            assert!(
                tokio::time::timeout(Duration::from_millis(300), listener.accept())
                    .await
                    .is_err(),
                "zero-filled and sub-floor PCM must not reopen an idle connection"
            );
            zeros_checked_tx.send(()).expect("notify zeros checked");
            let (mut ws2, _) = accept_ws(&listener).await;
            read_audio_until_end(&mut ws2, &tags_srv, None).await;
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Transcribe {
                languages: Vec::new(),
                vocabulary: Vec::new(),
            },
        };
        tx.send(audible_chunk(1)).expect("initial audio");
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                Duration::from_secs(600),
                Duration::from_millis(200),
            )
            .await
        });

        idle_closed_rx.await.expect("idle close sent");
        // Several seconds (20 x 200 ms) of zero-filled loopback buffers plus sub-floor noise.
        for _ in 0..20 {
            tx.send(silent_chunk()).expect("send zero chunk");
        }
        tx.send(CaptionAudio {
            pcm: 10_i16.to_le_bytes().repeat(160),
            audible: false,
        })
        .expect("send sub-floor noise");

        zeros_checked_rx.await.expect("zeros ignored");

        // Quiet speech below raw `RAW_AUDIBLE_DBFS` (`audible: false`) that the leveler recovered.
        let quiet_speech_sample: u16 = 1_200;
        tx.send(CaptionAudio {
            pcm: quiet_speech_sample.to_le_bytes().repeat(160),
            audible: false,
        })
        .expect("send quiet speech");

        tokio::time::timeout(Duration::from_secs(3), async {
            while tags.lock().expect("lock").is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("quiet speech should reopen the connection");
        drop(tx);

        tokio::time::timeout(Duration::from_secs(3), client)
            .await
            .expect("finished")
            .expect("join")
            .expect("idle close and quiet-speech wake succeeded");
        server.await.expect("server");
        assert_eq!(tags.lock().expect("lock").as_slice(), [quiet_speech_sample]);
        assert!(
            !updates
                .lock()
                .expect("lock")
                .iter()
                .any(|u| matches!(u, CaptionUpdate::Notice(_))),
            "quiet wake should not show a reconnect notice"
        );
    }

    fn translate_request() -> CaptionRequest {
        CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Translate {
                model: TRANSLATE_MODEL,
                target_language: "en".into(),
            },
        }
    }

    #[tokio::test]
    async fn captions_translate_rollover_on_go_away_generation_complete() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();
        let sock1_tags = Arc::new(Mutex::new(Vec::new()));
        let sock2_tags = Arc::new(Mutex::new(Vec::new()));
        let s1_tags = Arc::clone(&sock1_tags);
        let s2_tags = Arc::clone(&sock2_tags);

        let server = tokio::spawn(async move {
            let (mut ws1, _) = accept_ws(&listener).await;
            let mut armed = false;
            while let Some(Ok(Message::Text(text))) = ws1.next().await {
                let json: serde_json::Value = serde_json::from_str(&text).expect("valid json");
                if let Some(tag) = chunk_tag(&json) {
                    s1_tags.lock().expect("lock").push(tag);
                    if !armed && tag >= 2 {
                        armed = true;
                        for msg in [
                            r#"{"serverContent":{"outputTranscription":{"text":"Hel"}}}"#,
                            r#"{"serverContent":{"outputTranscription":{"text":"lo."}}}"#,
                            r#"{"goAway":{"timeLeft":"30s"}}"#,
                            r#"{"serverContent":{"generationComplete":true}}"#,
                        ] {
                            ws1.send(Message::text(msg)).await.expect("send ws1");
                        }
                    }
                } else if is_audio_stream_end(&json) {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(60)).await;
            ws1.send(Message::text(
                r#"{"serverContent":{"outputTranscription":{"text":"More."},"turnComplete":true}}"#,
            ))
            .await
            .expect("send drain text");

            let (mut ws2, _) = accept_ws(&listener).await;
            read_audio_until_end(&mut ws2, &s2_tags, None).await;
            for msg in [
                r#"{"serverContent":{"outputTranscription":{"text":"Next "}}}"#,
                r#"{"serverContent":{"outputTranscription":{"text":"line."},"turnComplete":true}}"#,
            ] {
                ws2.send(Message::text(msg)).await.expect("send ws2");
            }
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = translate_request();
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                Duration::from_secs(600),
                Duration::from_secs(1),
            )
            .await
        });

        let mut total_sent = 0u16;
        for tag in 1..=60u16 {
            tx.send(audible_chunk(tag)).expect("send chunk");
            total_sent = tag;
            tokio::time::sleep(Duration::from_millis(25)).await;
            if sock2_tags.lock().expect("lock").len() >= 2 {
                break;
            }
        }
        drop(tx);

        tokio::time::timeout(Duration::from_secs(3), client)
            .await
            .expect("translate rollover completed promptly")
            .expect("join")
            .expect("translate rollover succeeded");
        server.await.expect("server");

        let tags1 = sock1_tags.lock().expect("lock").clone();
        let tags2 = sock2_tags.lock().expect("lock").clone();
        assert_ne!(tags1, Vec::<u16>::new());
        assert!(tags2.len() >= 2);
        let combined: Vec<u16> = tags1.iter().chain(&tags2).copied().collect();
        assert_eq!(combined, (1..=total_sent).collect::<Vec<_>>());

        let recorded = updates.lock().expect("lock").clone();
        assert!(recorded.contains(&CaptionUpdate::SegmentDone("Hello. More.".into())));
        assert!(recorded.contains(&CaptionUpdate::Live {
            committed: "Next".into(),
            interim: String::new(),
        }));
        assert_eq!(
            recorded.last(),
            Some(&CaptionUpdate::Live {
                committed: "Next line.".into(),
                interim: String::new(),
            })
        );
    }

    #[tokio::test]
    async fn captions_translate_rollover_on_go_away_silence_boundary() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();
        let (ws2_ready_tx, ws2_ready_rx) = tokio::sync::oneshot::channel();
        let sock2_tags = Arc::new(Mutex::new(Vec::new()));
        let s2_tags = Arc::clone(&sock2_tags);

        let server = tokio::spawn(async move {
            let (mut ws1, _) = accept_ws(&listener).await;
            let _chunk = recv_json(&mut ws1).await;
            for msg in [
                r#"{"serverContent":{"outputTranscription":{"text":"Quiet "}}}"#,
                r#"{"serverContent":{"outputTranscription":{"text":"pause."}}}"#,
                r#"{"goAway":{"timeLeft":"30s"}}"#,
            ] {
                ws1.send(Message::text(msg)).await.expect("send ws1");
            }
            // No turnComplete/generationComplete: rollover must trigger on the 700 ms silence
            // boundary well before the 28 s GoAway hard deadline.
            assert!(is_audio_stream_end(&recv_json(&mut ws1).await));
            ws1.send(Message::text(r#"{"serverContent":{"turnComplete":true}}"#))
                .await
                .expect("send drain turnComplete");

            let (mut ws2, _) = accept_ws(&listener).await;
            let _ = ws2_ready_tx.send(());
            read_audio_until_end(&mut ws2, &s2_tags, None).await;
            ws2.send(Message::text(
                r#"{"serverContent":{"outputTranscription":{"text":"After silence."},"turnComplete":true}}"#,
            ))
            .await
            .expect("send ws2");
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = translate_request();
        tx.send(audible_chunk(1)).expect("send chunk 1");
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                Duration::from_secs(600),
                Duration::from_secs(1),
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(3), ws2_ready_rx)
            .await
            .expect("silence boundary triggered rollover")
            .expect("ws2 ready");
        tx.send(audible_chunk(2)).expect("send chunk 2");
        drop(tx);

        tokio::time::timeout(Duration::from_secs(3), client)
            .await
            .expect("finished promptly")
            .expect("join")
            .expect("silence rollover succeeded");
        server.await.expect("server");

        assert_eq!(sock2_tags.lock().expect("lock").as_slice(), [2]);
        let recorded = updates.lock().expect("lock").clone();
        assert!(
            recorded.contains(&CaptionUpdate::SegmentDone("Quiet pause.".into())),
            "updates={recorded:?}"
        );
        assert_eq!(
            recorded.last(),
            Some(&CaptionUpdate::Live {
                committed: "After silence.".into(),
                interim: String::new(),
            })
        );
    }

    #[tokio::test]
    async fn captions_translate_transient_drop_preserves_output_and_reconnects() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();
        let replayed_tags = Arc::new(Mutex::new(Vec::new()));
        let replayed_srv = Arc::clone(&replayed_tags);

        let server = tokio::spawn(async move {
            let (mut ws1, _) = accept_ws(&listener).await;
            let _first = recv_json(&mut ws1).await;
            for msg in [
                r#"{"serverContent":{"outputTranscription":{"text":"Before "}}}"#,
                r#"{"serverContent":{"outputTranscription":{"text":"drop"}}}"#,
            ] {
                ws1.send(Message::text(msg)).await.expect("send ws1");
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
            drop(ws1);

            let (mut ws2, setup_json) = accept_ws(&listener).await;
            assert_eq!(
                setup_json
                    .pointer("/setup/model")
                    .and_then(serde_json::Value::as_str),
                Some("models/gemini-4-live-translate")
            );
            read_audio_until_end(&mut ws2, &replayed_srv, None).await;
            for msg in [
                r#"{"serverContent":{"outputTranscription":{"text":"After "}}}"#,
                r#"{"serverContent":{"outputTranscription":{"text":"reconnect."},"turnComplete":true}}"#,
            ] {
                ws2.send(Message::text(msg)).await.expect("send ws2");
            }
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = translate_request();
        tx.send(audible_chunk(1)).expect("send initial");
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                Duration::from_secs(600),
                Duration::from_secs(1),
            )
            .await
        });

        wait_for(&updates, |u| {
            u.contains(&CaptionUpdate::Notice(Some("Reconnecting…".into())))
        })
        .await;
        tx.send(audible_chunk(2)).expect("send buffered 2");
        tx.send(audible_chunk(3)).expect("send buffered 3");
        wait_for(&updates, |u| u.contains(&CaptionUpdate::Notice(None))).await;
        drop(tx);

        tokio::time::timeout(Duration::from_secs(3), client)
            .await
            .expect("translate reconnect finished")
            .expect("join")
            .expect("translate reconnect succeeded");
        server.await.expect("server");

        assert_eq!(replayed_tags.lock().expect("lock").as_slice(), [2, 3]);
        let recorded = updates.lock().expect("lock").clone();
        assert!(
            recorded.contains(&CaptionUpdate::SegmentDone("Before drop".into())),
            "updates={recorded:?}"
        );
        assert!(recorded.contains(&CaptionUpdate::Notice(Some("Reconnecting…".into()))));
        assert!(recorded.contains(&CaptionUpdate::Notice(None)));
        assert!(recorded.contains(&CaptionUpdate::Live {
            committed: "After".into(),
            interim: String::new(),
        }));
        assert_eq!(
            recorded.last(),
            Some(&CaptionUpdate::Live {
                committed: "After reconnect.".into(),
                interim: String::new(),
            })
        );
    }

    #[tokio::test]
    async fn caption_state_uses_pre_gain_audible_flag_and_tracks_delivery_stats() {
        use super::{CaptionState, DeliveryStats};
        use crate::provider::gemini::ws::ServerMessage;

        fn apply_json(state: &mut CaptionState, metrics: &mut DeliveryStats, raw: &str) {
            let msg: ServerMessage = serde_json::from_str(raw).expect("valid server message");
            state.apply(msg, metrics, &|_| {});
        }

        let mut transcribe = CaptionState::new(&CaptionMode::Transcribe {
            languages: Vec::new(),
            vocabulary: Vec::new(),
        });
        let start = tokio::time::Instant::now() - Duration::from_secs(5);
        transcribe.last_audible = start;
        // Loud PCM marked pre-gain inaudible must not move the translate rollover silence clock.
        let mut loud_inaudible = audible_chunk(1);
        loud_inaudible.audible = false;
        transcribe.observe_audio(&loud_inaudible);
        assert_eq!(transcribe.last_audible, start);
        // Quiet PCM marked pre-gain audible must advance `last_audible`.
        transcribe.observe_audio(&CaptionAudio {
            pcm: vec![0u8; crate::audio::CHUNK_BYTES],
            audible: true,
        });
        assert!(transcribe.last_audible > start);

        let mut metrics = DeliveryStats::default();

        // Final without interim or detected speech is counted as discarded.
        let mut silent_state = CaptionState::new(&CaptionMode::Transcribe {
            languages: Vec::new(),
            vocabulary: Vec::new(),
        });
        apply_json(&mut silent_state, &mut metrics, &final_text("Hallucinated"));
        assert_eq!(metrics.discarded_finals, 1);
        assert_eq!(metrics.final_events, 0);

        // Interim + final + VAD end increment their respective counters.
        apply_json(
            &mut silent_state,
            &mut metrics,
            r#"{"serverContent":{"interimInputTranscription":{"text":"Hel"}}}"#,
        );
        apply_json(&mut silent_state, &mut metrics, &final_text("Hello."));
        apply_json(&mut silent_state, &mut metrics, END);
        assert_eq!(metrics.rx_messages, 4);
        assert_eq!(metrics.vad_events, 1);
        assert_eq!(metrics.interim_events, 1);
        assert_eq!(metrics.final_events, 1);
        assert_eq!(metrics.discarded_finals, 1);

        // Translation nonempty deltas increment `translation_events` while whitespace-only does not.
        let mut translate = CaptionState::new(&CaptionMode::Translate {
            model: TRANSLATE_MODEL,
            target_language: "en".into(),
        });
        apply_json(
            &mut translate,
            &mut metrics,
            r#"{"serverContent":{"outputTranscription":{"text":"   "}}}"#,
        );
        apply_json(
            &mut translate,
            &mut metrics,
            r#"{"serverContent":{"outputTranscription":{"text":"Hi"},"turnComplete":true}}"#,
        );
        assert_eq!(metrics.translation_events, 1);
    }

    const START: &str =
        r#"{"serverContent":{},"voiceActivity":{"type":"ACTIVITY_START","audioOffset":"0.5s"}}"#;

    fn steady_audible_chunk(tag: u16) -> CaptionAudio {
        // Constant amplitude (no quiet dips): previously defeated SpeechDetector's floor check.
        let mut chunk = vec![0u8; crate::audio::CHUNK_BYTES];
        for sample in chunk.as_chunks_mut::<2>().0 {
            *sample = 8_000_i16.to_le_bytes();
        }
        chunk[..2].copy_from_slice(&tag.to_le_bytes());
        CaptionAudio {
            pcm: chunk,
            audible: true,
        }
    }

    #[tokio::test]
    async fn captions_transcribe_steady_audio_final_only_and_silence_final_only() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();

        let server = tokio::spawn(async move {
            let (mut ws, _) = accept_ws(&listener).await;
            let _a1 = recv_json(&mut ws).await;
            let _a2 = recv_json(&mut ws).await;
            // Final-only SMART reply on steady audio (no interim, no ACTIVITY_START) must be kept.
            ws.send(Message::text(final_text("Steady audio sentence.")))
                .await
                .expect("send final");
            ws.send(Message::text(END)).await.expect("send end");

            // After ACTIVITY_END, silence with a final-only reply must be discarded: earlier
            // speech cannot authorize an unrelated silence reply.
            let _s1 = recv_json(&mut ws).await;
            ws.send(Message::text(final_text("Hallucinated during silence.")))
                .await
                .expect("send silence final");
            assert!(is_audio_stream_end(&recv_json(&mut ws).await));
            ws.send(Message::text(END)).await.expect("drain end");
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Transcribe {
                languages: Vec::new(),
                vocabulary: Vec::new(),
            },
        };
        tx.send(steady_audible_chunk(1)).expect("a1");
        tx.send(steady_audible_chunk(2)).expect("a2");
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                Duration::from_secs(60),
                Duration::from_secs(1),
            )
            .await
        });

        wait_for(&updates, |u| !u.is_empty()).await;
        tx.send(silent_chunk()).expect("s1");
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(tx);

        client.await.expect("join").expect("stream ok");
        server.await.expect("server");
        let recorded = updates.lock().expect("lock").clone();
        assert_eq!(
            recorded,
            vec![CaptionUpdate::Live {
                committed: "Steady audio sentence.".into(),
                interim: String::new(),
            }]
        );
    }

    #[tokio::test]
    async fn captions_transcribe_both_end_orders_late_final_after_next_start_and_expiry() {
        use super::{CaptionState, DeliveryStats, ENDING_UTTERANCE_EVIDENCE_WINDOW};
        use crate::provider::gemini::ws::ServerMessage;

        fn apply_at(
            state: &mut CaptionState,
            now: tokio::time::Instant,
            metrics: &mut DeliveryStats,
            emitted: &Mutex<Vec<CaptionUpdate>>,
            raw: &str,
        ) {
            let msg: ServerMessage = serde_json::from_str(raw).expect("valid server message");
            state.apply_at(msg, now, metrics, &|u| {
                emitted.lock().expect("lock").push(u);
            });
        }

        let mut state = CaptionState::new(&CaptionMode::Transcribe {
            languages: Vec::new(),
            vocabulary: Vec::new(),
        });
        let mut metrics = DeliveryStats::default();
        let emitted = Mutex::new(Vec::new());
        let t0 = tokio::time::Instant::now();

        // Order A: final before ACTIVITY_END, authorized by ACTIVITY_START alone.
        apply_at(&mut state, t0, &mut metrics, &emitted, START);
        apply_at(
            &mut state,
            t0,
            &mut metrics,
            &emitted,
            &final_text("First."),
        );
        apply_at(&mut state, t0, &mut metrics, &emitted, END);

        // Order B: ACTIVITY_END before delayed final (within 2 s window).
        state.observe_audio(&steady_audible_chunk(1));
        state.observe_audio(&steady_audible_chunk(2));
        apply_at(&mut state, t0, &mut metrics, &emitted, END);
        apply_at(
            &mut state,
            t0 + Duration::from_millis(400),
            &mut metrics,
            &emitted,
            &final_text("First. Second."),
        );

        // Late final arriving AFTER next utterance already started: accepts late final while
        // preserving the new utterance's interim and evidence.
        state.observe_audio(&steady_audible_chunk(3));
        state.observe_audio(&steady_audible_chunk(4));
        let t1 = t0 + Duration::from_secs(1);
        apply_at(&mut state, t1, &mut metrics, &emitted, END);
        let t2 = t1 + Duration::from_millis(150);
        apply_at(&mut state, t2, &mut metrics, &emitted, START);
        apply_at(
            &mut state,
            t2,
            &mut metrics,
            &emitted,
            r#"{"serverContent":{"interimInputTranscription":{"text":"Fourth"}}}"#,
        );
        // Late final for utterance 3 arrives while utterance 4 is in progress.
        apply_at(
            &mut state,
            t2 + Duration::from_millis(100),
            &mut metrics,
            &emitted,
            &final_text("First. Second. Third."),
        );
        assert_eq!(state.interim, "Fourth");
        // Now utterance 4's final arrives and is accepted via utterance 4's preserved evidence.
        apply_at(
            &mut state,
            t2 + Duration::from_millis(300),
            &mut metrics,
            &emitted,
            &final_text("First. Second. Third. Fourth."),
        );
        assert_eq!(state.interim, "");

        // Expired ending-utterance window (> 2 s after ACTIVITY_END) must reject an unrelated final.
        state.observe_audio(&steady_audible_chunk(5));
        state.observe_audio(&steady_audible_chunk(6));
        let t3 = t2 + Duration::from_secs(1);
        apply_at(&mut state, t3, &mut metrics, &emitted, END);
        apply_at(
            &mut state,
            t3 + ENDING_UTTERANCE_EVIDENCE_WINDOW + Duration::from_millis(100),
            &mut metrics,
            &emitted,
            &final_text("Too late hallucination."),
        );
        assert_eq!(metrics.final_events, 4);
        assert_eq!(metrics.discarded_finals, 1);
        assert_eq!(state.socket_final, "First. Second. Third. Fourth.");
    }

    #[tokio::test]
    async fn captions_transcribe_stop_keeps_draining_past_activity_end_for_final_only_utterance() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();

        tx.send(steady_audible_chunk(1)).expect("a1");
        tx.send(steady_audible_chunk(2)).expect("a2");
        drop(tx);

        let server = tokio::spawn(async move {
            let (mut ws, _) = accept_ws(&listener).await;
            let _a1 = recv_json(&mut ws).await;
            let _a2 = recv_json(&mut ws).await;
            assert!(is_audio_stream_end(&recv_json(&mut ws).await));
            // End-of-speech arrives BEFORE the final on stop, and the final arrives 1.3 s later
            // (past the 1 s base drain timeout, within the 2 s evidence window).
            ws.send(Message::text(END)).await.expect("end before final");
            tokio::time::sleep(Duration::from_millis(1_300)).await;
            ws.send(Message::text(final_text("Final-only utterance at stop.")))
                .await
                .expect("delayed final");
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Transcribe {
                languages: Vec::new(),
                vocabulary: Vec::new(),
            },
        };
        stream_captions_at(
            &format!("ws://{addr}/ws"),
            &req,
            rx,
            &move |u| updates_cb.lock().expect("lock").push(u),
            super::CAPTION_ROLLOVER,
            super::CAPTION_DRAIN_TIMEOUT,
        )
        .await
        .expect("stop drain ok");
        server.await.expect("server");

        assert_eq!(
            updates.lock().expect("lock").last(),
            Some(&CaptionUpdate::Live {
                committed: "Final-only utterance at stop.".into(),
                interim: String::new(),
            })
        );
    }

    #[tokio::test]
    async fn captions_transcribe_stop_waits_for_delayed_final_before_activity_end() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();

        tx.send(steady_audible_chunk(1)).expect("a1");
        tx.send(steady_audible_chunk(2)).expect("a2");
        drop(tx);

        let server = tokio::spawn(async move {
            let (mut ws, _) = accept_ws(&listener).await;
            let _a1 = recv_json(&mut ws).await;
            let _a2 = recv_json(&mut ws).await;
            assert!(is_audio_stream_end(&recv_json(&mut ws).await));
            // Final arrives 1.3 s after audioStreamEnd, BEFORE ACTIVITY_END.
            tokio::time::sleep(Duration::from_millis(1_300)).await;
            ws.send(Message::text(final_text("Final before activity end.")))
                .await
                .expect("delayed final");
            ws.send(Message::text(END)).await.expect("end after final");
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Transcribe {
                languages: Vec::new(),
                vocabulary: Vec::new(),
            },
        };
        stream_captions_at(
            &format!("ws://{addr}/ws"),
            &req,
            rx,
            &move |u| updates_cb.lock().expect("lock").push(u),
            super::CAPTION_ROLLOVER,
            super::CAPTION_DRAIN_TIMEOUT,
        )
        .await
        .expect("stop drain ok");
        server.await.expect("server");

        assert_eq!(
            updates.lock().expect("lock").last(),
            Some(&CaptionUpdate::Live {
                committed: "Final before activity end.".into(),
                interim: String::new(),
            })
        );
    }

    #[tokio::test]
    async fn captions_transcribe_rollover_waits_for_delayed_final_before_activity_end() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();
        let (ws2_ready_tx, ws2_ready_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(async move {
            let (mut ws1, _) = accept_ws(&listener).await;
            let _a1 = recv_json(&mut ws1).await;
            let _a2 = recv_json(&mut ws1).await;
            // Immediate GoAway forces rollover while the utterance has evidence and no ACTIVITY_END.
            ws1.send(Message::text(r#"{"goAway":{"timeLeft":"0.5s"}}"#))
                .await
                .expect("goAway");
            assert!(is_audio_stream_end(&recv_json(&mut ws1).await));
            tokio::time::sleep(Duration::from_millis(1_300)).await;
            ws1.send(Message::text(final_text("Rollover final before end.")))
                .await
                .expect("delayed final");
            ws1.send(Message::text(END)).await.expect("end after final");

            let (mut ws2, _) = accept_ws(&listener).await;
            ws2_ready_tx.send(()).expect("ws2 ready");
            let _ = recv_json(&mut ws2).await;
            assert!(is_audio_stream_end(&recv_json(&mut ws2).await));
            ws2.send(Message::text(END)).await.expect("end 2");
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Transcribe {
                languages: Vec::new(),
                vocabulary: Vec::new(),
            },
        };
        tx.send(steady_audible_chunk(1)).expect("a1");
        tx.send(steady_audible_chunk(2)).expect("a2");
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                super::CAPTION_ROLLOVER,
                super::CAPTION_DRAIN_TIMEOUT,
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(5), ws2_ready_rx)
            .await
            .expect("rollover reached socket 2")
            .expect("ws2 ready");
        tx.send(silent_chunk()).expect("ws2 chunk");
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(tx);

        tokio::time::timeout(Duration::from_secs(5), client)
            .await
            .expect("finished")
            .expect("join")
            .expect("rollover ok");
        server.await.expect("server");

        assert!(
            updates
                .lock()
                .expect("lock")
                .contains(&CaptionUpdate::SegmentDone(
                    "Rollover final before end.".into()
                ))
        );
    }

    #[tokio::test]
    async fn captions_transcribe_stop_finishes_promptly_when_pending_final_never_arrives() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();

        tx.send(steady_audible_chunk(1)).expect("a1");
        tx.send(steady_audible_chunk(2)).expect("a2");
        drop(tx);

        let server = tokio::spawn(async move {
            let (mut ws, _) = accept_ws(&listener).await;
            let _a1 = recv_json(&mut ws).await;
            let _a2 = recv_json(&mut ws).await;
            assert!(is_audio_stream_end(&recv_json(&mut ws).await));
            ws.send(Message::text(END))
                .await
                .expect("end without final");
            // Hold the socket open without sending a final; client must exit once the evidence
            // window expires.
            let _ = ws.next().await;
        });

        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Transcribe {
                languages: Vec::new(),
                vocabulary: Vec::new(),
            },
        };
        let started = tokio::time::Instant::now();
        tokio::time::timeout(
            Duration::from_secs(4),
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &|_| {},
                super::CAPTION_ROLLOVER,
                super::CAPTION_DRAIN_TIMEOUT,
            ),
        )
        .await
        .expect("missing final timed out cleanly")
        .expect("stop drain ok");
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(1_800) && elapsed < Duration::from_millis(3_500),
            "expected bounded evidence-window wait (~2 s), got {elapsed:?}"
        );
        server.await.expect("server");
    }

    #[tokio::test]
    async fn captions_transcribe_rollover_mid_utterance_drains_final_and_resets_evidence() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();
        let (ws2_ready_tx, ws2_ready_rx) = tokio::sync::oneshot::channel();

        let server = tokio::spawn(async move {
            let (mut ws1, _) = accept_ws(&listener).await;
            let _a1 = recv_json(&mut ws1).await;
            let _a2 = recv_json(&mut ws1).await;
            // Trigger immediate rollover mid-utterance (before any interim or final arrived).
            ws1.send(Message::text(r#"{"goAway":{"timeLeft":"3.05s"}}"#))
                .await
                .expect("goAway");
            while let Some(Ok(Message::Text(text))) = ws1.next().await {
                let json: serde_json::Value = serde_json::from_str(&text).expect("valid json");
                if is_audio_stream_end(&json) {
                    break;
                }
            }
            // Send ACTIVITY_END first, then a 1.3 s delayed final on rollover drain.
            ws1.send(Message::text(END)).await.expect("end 1");
            tokio::time::sleep(Duration::from_millis(1_300)).await;
            ws1.send(Message::text(final_text("Mid-utterance rollover final.")))
                .await
                .expect("delayed rollover final");

            let (mut ws2, _) = accept_ws(&listener).await;
            let _ = ws2_ready_tx.send(());
            let _s1 = recv_json(&mut ws2).await;
            // Socket 2 hears only silence: evidence must have reset at rollover so this is dropped.
            ws2.send(Message::text(final_text("Spurious post-rollover silence.")))
                .await
                .expect("spurious final");
            assert!(is_audio_stream_end(&recv_json(&mut ws2).await));
            ws2.send(Message::text(END)).await.expect("end 2");
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Transcribe {
                languages: Vec::new(),
                vocabulary: Vec::new(),
            },
        };
        tx.send(steady_audible_chunk(1)).expect("a1");
        tx.send(steady_audible_chunk(2)).expect("a2");
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                super::CAPTION_ROLLOVER,
                super::CAPTION_DRAIN_TIMEOUT,
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(5), ws2_ready_rx)
            .await
            .expect("rollover reached socket 2")
            .expect("ws2 ready");
        tx.send(silent_chunk()).expect("silence on ws2");
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(tx);

        tokio::time::timeout(Duration::from_secs(5), client)
            .await
            .expect("finished promptly")
            .expect("join")
            .expect("rollover ok");
        server.await.expect("server");

        let recorded = updates.lock().expect("lock").clone();
        assert!(
            recorded.contains(&CaptionUpdate::SegmentDone(
                "Mid-utterance rollover final.".into()
            )),
            "updates={recorded:?}"
        );
        assert!(
            !recorded.iter().any(|u| matches!(
                u,
                CaptionUpdate::Live { committed, .. } if committed.contains("Spurious")
            )),
            "spurious silence reply must be dropped after rollover: {recorded:?}"
        );
    }

    #[test]
    fn translate_stall_watch_resets_on_silence_gap_and_output() {
        let mut watch = super::TranslateStallWatch::default();
        let t0 = tokio::time::Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);

        // Pre-roll replay (`count_for_stall = false`) does not count toward the stall threshold.
        for i in 1..=30_u16 {
            watch.on_audio(&audible_chunk(i), t0, false);
        }
        assert!(!watch.is_stalled(1));

        // 50 live audible chunks followed by WASAPI pause padding (12 silent chunks) resets state.
        for i in 1..=50_u16 {
            watch.on_audio(&audible_chunk(i), at(u64::from(i) * 100), true);
        }
        assert!(!watch.is_stalled(super::TRANSLATE_STALL_CHUNKS));
        for i in 1..=super::TRANSLATE_STALL_SILENT_RESET_CHUNKS {
            watch.on_audio(&silent_chunk(), at(5_000 + u64::from(i) * 100), true);
        }
        assert_eq!(watch.take_pre_roll().len(), 0);

        // Reaching the threshold stalls and keeps only the most recent pre-roll chunks.
        for i in 1..=super::TRANSLATE_STALL_CHUNKS {
            let tag = u16::try_from(i).expect("tag fits u16");
            watch.on_audio(&audible_chunk(tag), at(10_000 + u64::from(i) * 100), true);
        }
        assert!(watch.is_stalled(super::TRANSLATE_STALL_CHUNKS));
        let pre_roll = watch.take_pre_roll();
        assert_eq!(pre_roll.len(), super::TRANSLATE_STALL_PREROLL_CHUNKS);
        assert!(!watch.is_stalled(super::TRANSLATE_STALL_CHUNKS));

        // Receiving a translation clears any accumulated stall count and pre-roll.
        for i in 1..=80_u16 {
            watch.on_audio(&audible_chunk(i), at(30_000 + u64::from(i) * 100), true);
        }
        watch.on_output();
        assert_eq!(watch.take_pre_roll().len(), 0);

        // A >= 2 s gap between chunks resets the counter before counting the resumed audio.
        for i in 1..=99_u16 {
            watch.on_audio(&audible_chunk(i), at(50_000 + u64::from(i) * 100), true);
        }
        watch.on_audio(&audible_chunk(100), at(65_000), true);
        assert!(!watch.is_stalled(super::TRANSLATE_STALL_CHUNKS));
    }

    #[tokio::test]
    async fn captions_translate_stalled_audio_refreshes_socket_and_replays_pre_roll() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();
        let (ws1_ready_tx, ws1_ready_rx) = tokio::sync::oneshot::channel();
        let (ws2_ready_tx, ws2_ready_rx) = tokio::sync::oneshot::channel();
        let ws2_tags = Arc::new(Mutex::new(Vec::new()));
        let ws2_tags_srv = Arc::clone(&ws2_tags);

        let server = tokio::spawn(async move {
            let (mut ws1, _) = accept_ws(&listener).await;
            let first = recv_json(&mut ws1).await;
            assert_eq!(chunk_tag(&first), Some(0));
            // Simulate gemini-4-live-translate emitting silent modelTurn audio with no text.
            ws1.send(Message::text(
                r#"{"serverContent":{"modelTurn":{"parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000","data":"AAAA"}}]}}}"#,
            ))
            .await
            .expect("send silent modelTurn");
            ws1_ready_tx.send(()).expect("ws1 ready");
            let mut ws1_chunks = 0u32;
            while let Some(Ok(msg)) = ws1.next().await {
                let Message::Text(text) = msg else {
                    break;
                };
                let json: serde_json::Value = serde_json::from_str(&text).expect("valid json");
                assert!(
                    !is_audio_stream_end(&json),
                    "stall rollover should close immediately without a 1 s drain"
                );
                if chunk_tag(&json).is_some() {
                    ws1_chunks += 1;
                }
            }
            assert!(
                ws1_chunks >= super::TRANSLATE_STALL_CHUNKS - 1,
                "expected stall after ~{} chunks, got {ws1_chunks}",
                super::TRANSLATE_STALL_CHUNKS
            );

            let (mut ws2, _) = accept_ws(&listener).await;
            ws2_ready_tx.send(()).expect("ws2 ready");
            read_audio_until_end(&mut ws2, &ws2_tags_srv, None).await;
            ws2.send(Message::text(
                r#"{"serverContent":{"outputTranscription":{"text":"Lyrics started."},"turnComplete":true}}"#,
            ))
            .await
            .expect("send translation");
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = translate_request();
        tx.send(audible_chunk(0)).expect("send handshake chunk");
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                super::CAPTION_ROLLOVER,
                super::CAPTION_DRAIN_TIMEOUT,
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(5), ws1_ready_rx)
            .await
            .expect("ws1 ready timeout")
            .expect("ws1 ready");
        for i in 1..=super::TRANSLATE_STALL_CHUNKS {
            tx.send(audible_chunk(u16::try_from(i).expect("fits")))
                .expect("send stalled audio");
        }

        tokio::time::timeout(Duration::from_secs(5), ws2_ready_rx)
            .await
            .expect("ws2 ready timeout")
            .expect("ws2 ready");
        let post_tag = u16::try_from(super::TRANSLATE_STALL_CHUNKS + 1).expect("fits");
        tx.send(audible_chunk(post_tag)).expect("send post chunk");
        drop(tx);

        tokio::time::timeout(Duration::from_secs(5), client)
            .await
            .expect("finished")
            .expect("join")
            .expect("stall rollover ok");
        server.await.expect("server");

        let first_replayed = u16::try_from(
            super::TRANSLATE_STALL_CHUNKS as usize - super::TRANSLATE_STALL_PREROLL_CHUNKS + 1,
        )
        .expect("fits");
        let expected_tags: Vec<u16> = (first_replayed..=post_tag).collect();
        assert_eq!(*ws2_tags.lock().expect("lock"), expected_tags);

        let recorded = updates.lock().expect("lock").clone();
        assert!(recorded.contains(&CaptionUpdate::Live {
            committed: "Lyrics started.".into(),
            interim: String::new(),
        }));
        assert!(
            !recorded
                .iter()
                .any(|u| matches!(u, CaptionUpdate::Notice(_)))
        );
    }

    #[tokio::test]
    async fn captions_stop_during_rollover_drain_delivers_pending_tail() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();
        let (draining_tx, draining_rx) = tokio::sync::oneshot::channel();
        let (tail_sent_tx, tail_sent_rx) = tokio::sync::oneshot::channel();
        let sock1_tags = Arc::new(Mutex::new(Vec::new()));
        let sock2_tags = Arc::new(Mutex::new(Vec::new()));
        let s1 = Arc::clone(&sock1_tags);
        let s2 = Arc::clone(&sock2_tags);

        let server = tokio::spawn(async move {
            let (mut ws1, _) = accept_ws(&listener).await;
            for _ in 0..2 {
                let msg = recv_json(&mut ws1).await;
                s1.lock()
                    .expect("lock")
                    .push(chunk_tag(&msg).expect("ws1 tag"));
            }
            ws1.send(Message::text(r#"{"goAway":{"timeLeft":"0.5s"}}"#))
                .await
                .expect("goAway");
            assert!(is_audio_stream_end(&recv_json(&mut ws1).await));
            draining_tx.send(()).expect("signal draining");
            tail_sent_rx.await.expect("tail queued and closed");
            ws1.send(Message::text(final_text("First part.")))
                .await
                .expect("first final");
            ws1.send(Message::text(END)).await.expect("end 1");

            let (mut ws2, _) = accept_ws(&listener).await;
            read_audio_until_end(&mut ws2, &s2, None).await;
            ws2.send(Message::text(final_text("Tail part.")))
                .await
                .expect("tail final");
            ws2.send(Message::text(END)).await.expect("end 2");
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Transcribe {
                languages: Vec::new(),
                vocabulary: Vec::new(),
            },
        };
        tx.send(audible_chunk(1)).expect("send chunk 1");
        tx.send(audible_chunk(2)).expect("send chunk 2");
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                Duration::from_secs(600),
                Duration::from_secs(1),
            )
            .await
        });

        draining_rx.await.expect("ws1 entered drain");
        // Send two audible chunks during rollover drain and immediately stop.
        tx.send(audible_chunk(3)).expect("send chunk 3");
        tx.send(audible_chunk(4)).expect("send chunk 4");
        drop(tx);
        // Let drain_captions_socket read the chunks and closure before ending ws1's drain.
        tokio::time::sleep(Duration::from_millis(30)).await;
        tail_sent_tx.send(()).expect("resume ws1 drain");

        tokio::time::timeout(Duration::from_secs(5), client)
            .await
            .expect("finished promptly")
            .expect("join")
            .expect("rollover tail delivered ok");
        server.await.expect("server");

        assert_eq!(*sock1_tags.lock().expect("lock"), vec![1, 2]);
        assert_eq!(*sock2_tags.lock().expect("lock"), vec![3, 4]);
        let recorded = updates.lock().expect("lock").clone();
        assert!(recorded.contains(&CaptionUpdate::SegmentDone("First part.".into())));
        assert_eq!(
            recorded.last(),
            Some(&CaptionUpdate::Live {
                committed: "Tail part.".into(),
                interim: String::new(),
            })
        );
    }

    #[test]
    fn captions_transcribe_ending_interim_preserved_on_disconnect_before_final() {
        use super::{CaptionState, DeliveryStats, ENDING_UTTERANCE_EVIDENCE_WINDOW};
        use crate::provider::gemini::ws::ServerMessage;

        fn apply(
            state: &mut CaptionState,
            now: tokio::time::Instant,
            metrics: &mut DeliveryStats,
            emitted: &Mutex<Vec<CaptionUpdate>>,
            raw: &str,
        ) {
            let msg: ServerMessage = serde_json::from_str(raw).expect("valid server message");
            state.apply_at(msg, now, metrics, &|u| {
                emitted.lock().expect("lock").push(u);
            });
        }

        let mut state = CaptionState::new(&CaptionMode::Transcribe {
            languages: Vec::new(),
            vocabulary: Vec::new(),
        });
        let mut metrics = DeliveryStats::default();
        let emitted = Mutex::new(Vec::new());
        let t0 = tokio::time::Instant::now();

        // Interim followed by ACTIVITY_END and an immediate disconnect preserves "last words".
        apply(
            &mut state,
            t0,
            &mut metrics,
            &emitted,
            r#"{"serverContent":{"interimInputTranscription":{"text":"last words"}}}"#,
        );
        apply(&mut state, t0, &mut metrics, &emitted, END);
        state.archive_socket_at(t0 + Duration::from_millis(200), &|u| {
            emitted.lock().expect("lock").push(u);
        });
        let recorded = emitted.lock().expect("lock").clone();
        assert!(
            recorded.contains(&CaptionUpdate::SegmentDone("last words".into())),
            "ending interim should be archived on disconnect: {recorded:?}"
        );

        // Once the ending-utterance window expires without a final, stale interim is not revived.
        emitted.lock().expect("lock").clear();
        apply(
            &mut state,
            t0,
            &mut metrics,
            &emitted,
            r#"{"serverContent":{"interimInputTranscription":{"text":"filler"}}}"#,
        );
        apply(&mut state, t0, &mut metrics, &emitted, END);
        state.archive_socket_at(
            t0 + ENDING_UTTERANCE_EVIDENCE_WINDOW + Duration::from_millis(100),
            &|u| emitted.lock().expect("lock").push(u),
        );
        let recorded = emitted.lock().expect("lock").clone();
        assert!(
            !recorded
                .iter()
                .any(|u| matches!(u, CaptionUpdate::SegmentDone(_))),
            "expired ending interim should not be archived: {recorded:?}"
        );

        // When the delayed final arrives, it supersedes ending_interim without duplication.
        emitted.lock().expect("lock").clear();
        apply(
            &mut state,
            t0,
            &mut metrics,
            &emitted,
            r#"{"serverContent":{"interimInputTranscription":{"text":"last words"}}}"#,
        );
        apply(&mut state, t0, &mut metrics, &emitted, END);
        apply(
            &mut state,
            t0 + Duration::from_millis(200),
            &mut metrics,
            &emitted,
            &final_text("Last words."),
        );
        state.archive_socket_at(t0 + Duration::from_millis(300), &|u| {
            emitted.lock().expect("lock").push(u);
        });
        let recorded = emitted.lock().expect("lock").clone();
        assert!(
            recorded.contains(&CaptionUpdate::SegmentDone("Last words.".into())),
            "delayed final should replace ending interim: {recorded:?}"
        );
    }

    #[test]
    fn captions_transcribe_audio_only_evidence_expires_after_sustained_silence() {
        use super::{
            AUDIBLE_EVIDENCE_WINDOW, CaptionState, DeliveryStats, ENDING_UTTERANCE_EVIDENCE_WINDOW,
        };
        use crate::provider::gemini::ws::ServerMessage;

        fn apply(
            state: &mut CaptionState,
            now: tokio::time::Instant,
            metrics: &mut DeliveryStats,
            raw: &str,
        ) {
            let msg: ServerMessage = serde_json::from_str(raw).expect("valid server message");
            state.apply_at(msg, now, metrics, &|_| {});
        }

        let mut state = CaptionState::new(&CaptionMode::Transcribe {
            languages: Vec::new(),
            vocabulary: Vec::new(),
        });
        let mut metrics = DeliveryStats::default();
        let t0 = tokio::time::Instant::now();

        // Two brief audible chunks followed by 60 s of silence must not authorize a later final.
        state.observe_audio_at(&steady_audible_chunk(1), t0);
        state.observe_audio_at(&steady_audible_chunk(2), t0 + Duration::from_millis(100));
        state.observe_audio_at(&silent_chunk(), t0 + Duration::from_secs(60));
        apply(
            &mut state,
            t0 + Duration::from_secs(60),
            &mut metrics,
            &final_text("Unrelated silence hallucination."),
        );
        assert_eq!(metrics.final_events, 0);
        assert_eq!(metrics.discarded_finals, 1);
        assert_eq!(state.socket_final, "");

        // Fresh audio evidence + ACTIVITY_END still preserves the separate delayed-final grace
        // period even past AUDIBLE_EVIDENCE_WINDOW.
        let t1 = t0 + Duration::from_secs(70);
        state.observe_audio_at(&steady_audible_chunk(3), t1);
        state.observe_audio_at(&steady_audible_chunk(4), t1 + Duration::from_millis(100));
        let end_at = t1 + AUDIBLE_EVIDENCE_WINDOW - Duration::from_millis(200);
        apply(&mut state, end_at, &mut metrics, END);
        let delayed_at = end_at + ENDING_UTTERANCE_EVIDENCE_WINDOW - Duration::from_millis(200);
        assert!(delayed_at > t1 + AUDIBLE_EVIDENCE_WINDOW);
        apply(
            &mut state,
            delayed_at,
            &mut metrics,
            &final_text("Genuine delayed final."),
        );
        assert_eq!(metrics.final_events, 1);
        assert_eq!(state.socket_final, "Genuine delayed final.");
    }

    #[tokio::test]
    async fn captions_live_audio_queue_bounds_backlog_and_notices_skipped_audio() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();
        let (ws_ready_tx, ws_ready_rx) = tokio::sync::oneshot::channel();
        let (release_server_tx, release_server_rx) = tokio::sync::oneshot::channel();
        let received_tags = Arc::new(Mutex::new(Vec::new()));
        let received_srv = Arc::clone(&received_tags);
        let overflow_total = u16::try_from(RECONNECT_BUFFER_MAX_CHUNKS + 5).expect("fits");

        let server = tokio::spawn(async move {
            let (mut ws, _) = accept_ws(&listener).await;
            let first = recv_json(&mut ws).await;
            assert_eq!(chunk_tag(&first), Some(0));
            ws_ready_tx.send(()).expect("ws ready");
            release_server_rx.await.expect("release server");
            read_audio_until_end(&mut ws, &received_srv, None).await;
            ws.send(Message::text(END)).await.expect("end");
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Transcribe {
                languages: Vec::new(),
                vocabulary: Vec::new(),
            },
        };
        tx.send(audible_chunk(0)).expect("send handshake chunk");
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                Duration::from_secs(600),
                Duration::from_secs(1),
            )
            .await
        });

        ws_ready_rx.await.expect("ws connected");
        // Enqueue more than RECONNECT_BUFFER_MAX_CHUNKS chunks in one burst before the socket can
        // keep up: oldest chunks must be skipped and surfaced as a notice.
        for tag in 1..=overflow_total {
            tx.send(audible_chunk(tag)).expect("send burst chunk");
        }
        wait_for(&updates, |u| {
            u.contains(&CaptionUpdate::Notice(Some(
                "Slow connection — some audio skipped".into(),
            )))
        })
        .await;
        release_server_tx.send(()).expect("start reading");
        wait_for(&updates, |u| u.contains(&CaptionUpdate::Notice(None))).await;
        drop(tx);

        tokio::time::timeout(Duration::from_secs(5), client)
            .await
            .expect("finished")
            .expect("join")
            .expect("stream ok");
        server.await.expect("server");

        let tags = received_tags.lock().expect("lock").clone();
        assert!(
            tags.len() <= RECONNECT_BUFFER_MAX_CHUNKS,
            "backlog must stay bounded to {RECONNECT_BUFFER_MAX_CHUNKS}, got {}",
            tags.len()
        );
        assert_eq!(tags.last().copied(), Some(overflow_total));
    }

    #[tokio::test]
    async fn captions_transcribe_normal_stop_commits_unresolved_ending_interim() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();

        let server = tokio::spawn(async move {
            let (mut ws, _) = accept_ws(&listener).await;
            let _a1 = recv_json(&mut ws).await;
            let _a2 = recv_json(&mut ws).await;
            ws.send(Message::text(
                r#"{"serverContent":{"interimInputTranscription":{"text":"last words"}}}"#,
            ))
            .await
            .expect("send interim");
            ws.send(Message::text(END)).await.expect("send end");
            assert!(is_audio_stream_end(&recv_json(&mut ws).await));
            // Close without sending a delayed final; normal stop must still preserve "last words".
            drop(ws);
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Transcribe {
                languages: Vec::new(),
                vocabulary: Vec::new(),
            },
        };
        tx.send(audible_chunk(1)).expect("a1");
        tx.send(audible_chunk(2)).expect("a2");
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                Duration::from_secs(600),
                Duration::from_secs(1),
            )
            .await
        });

        // Wait for interim then ACTIVITY_END clearing the live interim, then stop cleanly.
        wait_for(&updates, |u| u.len() >= 2).await;
        drop(tx);

        tokio::time::timeout(Duration::from_secs(5), client)
            .await
            .expect("finished")
            .expect("join")
            .expect("normal stop ok");
        server.await.expect("server");

        assert_eq!(
            updates.lock().expect("lock").last(),
            Some(&CaptionUpdate::Live {
                committed: "last words".into(),
                interim: String::new(),
            })
        );
    }

    #[test]
    fn translate_stall_watch_backs_off_caps_refreshes_and_rearms_on_output_or_break() {
        let mut watch = super::TranslateStallWatch::default();
        let t0 = tokio::time::Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);

        // Attempt 1 triggers at 1x (100 chunks = 10 s).
        for i in 1..=100_u32 {
            watch.on_audio(&audible_chunk(1), at(u64::from(i) * 100), true);
        }
        assert!(watch.is_stalled(100));
        assert_eq!(
            watch.on_stall_refresh().len(),
            super::TRANSLATE_STALL_PREROLL_CHUNKS
        );
        watch.reset_socket_window();

        // Attempt 2 backs off to 2x (200 chunks = 20 s): 100 chunks is not enough for a 3rd socket.
        for i in 1..=100_u32 {
            watch.on_audio(&audible_chunk(2), at(10_000 + u64::from(i) * 100), true);
        }
        assert!(!watch.is_stalled(100));
        for i in 101..=200_u32 {
            watch.on_audio(&audible_chunk(2), at(10_000 + u64::from(i) * 100), true);
        }
        assert!(watch.is_stalled(100));
        let _ = watch.on_stall_refresh();
        watch.reset_socket_window();

        // Attempt 3 backs off to 4x (400 chunks = 40 s).
        for i in 1..=399_u32 {
            watch.on_audio(&audible_chunk(3), at(30_000 + u64::from(i) * 100), true);
        }
        assert!(!watch.is_stalled(100));
        watch.on_audio(&audible_chunk(3), at(70_000), true);
        assert!(watch.is_stalled(100));
        let _ = watch.on_stall_refresh();
        watch.reset_socket_window();

        // Once TRANSLATE_STALL_MAX_REFRESHES is exhausted, continuous non-speech never reconnects again.
        for i in 1..=1_000_u32 {
            watch.on_audio(&audible_chunk(4), at(70_000 + u64::from(i) * 100), true);
        }
        assert!(!watch.is_stalled(100));

        // A genuine silence break re-arms recovery back to the 1x threshold.
        for i in 1..=super::TRANSLATE_STALL_SILENT_RESET_CHUNKS {
            watch.on_audio(&silent_chunk(), at(170_000 + u64::from(i) * 100), true);
        }
        for i in 1..=100_u32 {
            watch.on_audio(&audible_chunk(5), at(172_000 + u64::from(i) * 100), true);
        }
        assert!(watch.is_stalled(100));

        // Translation output also re-arms recovery back to the 1x threshold.
        let _ = watch.on_stall_refresh();
        watch.on_output();
        for i in 1..=100_u32 {
            watch.on_audio(&audible_chunk(6), at(185_000 + u64::from(i) * 100), true);
        }
        assert!(watch.is_stalled(100));
    }

    #[tokio::test]
    async fn captions_translate_continuous_non_speech_backs_off_instead_of_opening_third_socket_at_20s()
     {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();
        let (ws1_ready_tx, ws1_ready_rx) = tokio::sync::oneshot::channel();
        let (ws2_ready_tx, ws2_ready_rx) = tokio::sync::oneshot::channel();
        let sockets_opened = Arc::new(Mutex::new(0usize));
        let sockets_srv = Arc::clone(&sockets_opened);

        let server = tokio::spawn(async move {
            let (mut ws1, _) = accept_ws(&listener).await;
            *sockets_srv.lock().expect("lock") += 1;
            let _ = recv_json(&mut ws1).await;
            ws1_ready_tx.send(()).expect("ws1 ready");
            while let Some(Ok(Message::Text(_))) = ws1.next().await {}

            let (mut ws2, _) = accept_ws(&listener).await;
            *sockets_srv.lock().expect("lock") += 1;
            ws2_ready_tx.send(()).expect("ws2 ready");
            let ws2_tags = Mutex::new(Vec::new());
            read_audio_until_end(&mut ws2, &ws2_tags, None).await;
            ws2.send(Message::text(END)).await.expect("end 2");
        });

        let req = translate_request();
        tx.send(audible_chunk(0)).expect("send handshake chunk");
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &|_| {},
                super::CAPTION_ROLLOVER,
                super::CAPTION_DRAIN_TIMEOUT,
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(5), ws1_ready_rx)
            .await
            .expect("ws1 opened")
            .expect("ws1 ready");

        // 100 live chunks trigger the first stall refresh onto socket 2.
        for i in 1..=super::TRANSLATE_STALL_CHUNKS {
            tx.send(audible_chunk(u16::try_from(i).expect("fits")))
                .expect("send ws1");
        }
        tokio::time::timeout(Duration::from_secs(5), ws2_ready_rx)
            .await
            .expect("ws2 opened")
            .expect("ws2 ready");

        // Another 100 chunks on socket 2 must NOT trigger a 3rd socket because backoff doubled.
        for i in 1..=super::TRANSLATE_STALL_CHUNKS {
            tx.send(audible_chunk(
                u16::try_from(super::TRANSLATE_STALL_CHUNKS + i).expect("fits"),
            ))
            .expect("send ws2");
        }
        drop(tx);

        tokio::time::timeout(Duration::from_secs(5), client)
            .await
            .expect("finished")
            .expect("join")
            .expect("stream ok");
        server.await.expect("server");

        assert_eq!(*sockets_opened.lock().expect("lock"), 2);
    }

    #[tokio::test]
    async fn captions_replay_bounds_incoming_audio_during_reconnect_replay() {
        install_crypto_provider();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (tx, rx) = mpsc::unbounded_channel();
        let (ws2_ready_tx, ws2_ready_rx) = tokio::sync::oneshot::channel();
        let (release_ws2_tx, release_ws2_rx) = tokio::sync::oneshot::channel();
        let ws2_tags = Arc::new(Mutex::new(Vec::new()));
        let ws2_srv = Arc::clone(&ws2_tags);

        let server = tokio::spawn(async move {
            let (mut ws1, _) = accept_ws(&listener).await;
            let _ = recv_json(&mut ws1).await;
            drop(ws1);

            let (mut ws2, _) = accept_ws(&listener).await;
            ws2_ready_tx.send(()).expect("ws2 ready");
            release_ws2_rx.await.expect("release ws2");
            read_audio_until_end(&mut ws2, &ws2_srv, None).await;
            ws2.send(Message::text(END)).await.expect("end 2");
        });

        let updates = Arc::new(Mutex::new(Vec::new()));
        let updates_cb = Arc::clone(&updates);
        let req = CaptionRequest {
            key: ApiKey::new("secret".into()),
            mode: CaptionMode::Transcribe {
                languages: Vec::new(),
                vocabulary: Vec::new(),
            },
        };
        tx.send(audible_chunk(1)).expect("initial chunk");
        let client = tokio::spawn(async move {
            stream_captions_at(
                &format!("ws://{addr}/ws"),
                &req,
                rx,
                &move |u| updates_cb.lock().expect("lock").push(u),
                Duration::from_secs(600),
                Duration::from_secs(1),
            )
            .await
        });

        wait_for(&updates, |u| {
            u.contains(&CaptionUpdate::Notice(Some("Reconnecting…".into())))
        })
        .await;
        // Buffer 20 reconnect chunks while offline.
        for tag in 2..=21_u16 {
            tx.send(audible_chunk(tag)).expect("offline chunk");
        }
        ws2_ready_rx.await.expect("ws2 accepted");
        // Immediately burst more than RECONNECT_BUFFER_MAX_CHUNKS live chunks while ws2 is
        // replaying: the replay loop must drain and cap incoming live audio instead of letting
        // the unbounded channel grow.
        let burst_end = u16::try_from(21 + RECONNECT_BUFFER_MAX_CHUNKS + 10).expect("fits");
        for tag in 22..=burst_end {
            tx.send(audible_chunk(tag))
                .expect("live burst during replay");
        }
        release_ws2_tx.send(()).expect("start reading ws2");
        drop(tx);

        tokio::time::timeout(Duration::from_secs(5), client)
            .await
            .expect("finished")
            .expect("join")
            .expect("replay bounded ok");
        server.await.expect("server");

        let tags = ws2_tags.lock().expect("lock").clone();
        assert_eq!(tags.last().copied(), Some(burst_end));
        assert!(
            tags.len() < (burst_end as usize - 1),
            "expected overflow during replay to drop stale chunks, received {} of {}",
            tags.len(),
            burst_end - 1
        );
    }
}
