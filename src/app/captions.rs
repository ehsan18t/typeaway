use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use gpui_kit::{App, SharedString, Task};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tracing::Instrument as _;

use super::{Controller, Event};
use crate::audio::{self, LoopbackChunk, Recorder};
use crate::captions;
use crate::config::{self, CaptionsMaxDuration, Config, LIVE_CAPTIONS_SUPPORTED, SilenceTimeout};
use crate::history;
use crate::languages;
use crate::provider::{self, CaptionAudio, CaptionMode, CaptionRequest, CaptionUpdate, Provider};

const CAPTIONS_TICK: Duration = Duration::from_secs(1);
const CAPTIONS_WARNING_BEFORE: Duration = Duration::from_secs(60);
/// Exceeds the provider's max 3 s drain (`1 s` base + `2 s` delayed-final window) so a valid final
/// isn't aborted mid-drain on Stop.
const CAPTIONS_DRAIN_TIMEOUT: Duration = Duration::from_secs(4);
/// Pre-gain dBFS at or below which real frames count as effectively silent for overlay status.
const RAW_SILENT_DBFS: f32 = -80.0;
/// Pre-gain dBFS at or above which real frames reset inactivity and mark audio audible for the
/// provider. Matches the previous 0.05 level threshold.
const RAW_AUDIBLE_DBFS: f32 = -47.5;
/// Pre-gain dBFS below which audio is too quiet for the leveler to fully raise, so the overlay
/// can say so. Louder audio is the leveler's job, not the user's.
const UI_QUIET_DBFS: f32 = audio::LEVELER_FULL_RANGE_DBFS;
const WAITING_AUDIO_AFTER: Duration = Duration::from_secs(5);
const QUIET_AUDIO_AFTER: Duration = Duration::from_secs(5);
const WAITING_CAPTIONS_AFTER: Duration = Duration::from_secs(10);
const LOUD_RUN_GAP: Duration = Duration::from_secs(2);
const MAX_LOOPBACK_RETRIES: u8 = 3;
const WARNING_NOTICE: &str = "Stopping in 1 min";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureStatus {
    WaitingForAudio,
    QuietAudio,
    WaitingForCaptions,
}

fn format_capture_status(status: CaptureStatus, device_name: &str) -> String {
    match status {
        CaptureStatus::WaitingForAudio => format!("Waiting for audio on {device_name}"),
        CaptureStatus::QuietAudio => format!("Audio on {device_name} is quiet"),
        CaptureStatus::WaitingForCaptions => "Hearing audio, waiting for captions".into(),
    }
}

fn pinned_device_label(id: &str, saved_name: &str) -> String {
    let trimmed = saved_name.trim();
    if id.is_empty() {
        "system audio".into()
    } else if trimmed.is_empty() {
        "Selected output device".into()
    } else {
        trimmed.to_owned()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailurePlan {
    Ignore,
    Reopen {
        generation: u64,
        pause_on_error: bool,
    },
    PauseWithIssue,
    StopWithError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DeviceIssue {
    Disconnected,
    CaptureError(String),
}

impl DeviceIssue {
    fn from_error(err: &audio::Error) -> Self {
        if err.is_device_missing() {
            Self::Disconnected
        } else {
            Self::CaptureError(err.to_string())
        }
    }
}

/// Tracks the active captions output device, monotonic recorder generation, and pinned-device
/// failures.
struct DeviceTracker {
    output_device_id: String,
    device_name: String,
    recorder_gen: u64,
    issue: Option<DeviceIssue>,
    loopback_retries: u8,
}

impl DeviceTracker {
    fn connected(output_device_id: String, device_name: String, recorder_gen: u64) -> Self {
        Self {
            output_device_id,
            device_name,
            recorder_gen,
            issue: None,
            loopback_retries: 0,
        }
    }

    fn paused(
        output_device_id: String,
        saved_name: &str,
        recorder_gen: u64,
        issue: DeviceIssue,
    ) -> Self {
        let device_name = pinned_device_label(&output_device_id, saved_name);
        Self {
            output_device_id,
            device_name,
            recorder_gen,
            issue: Some(issue),
            loopback_retries: 0,
        }
    }

    fn is_pinned(&self) -> bool {
        !self.output_device_id.is_empty()
    }

    fn is_paused(&self) -> bool {
        self.issue.is_some()
    }

    fn banner_message(&self) -> Option<String> {
        match self.issue.as_ref()? {
            DeviceIssue::Disconnected => Some(format!("{} disconnected", self.device_name)),
            DeviceIssue::CaptureError(err) => Some(format!("{}: {err}", self.device_name)),
        }
    }

    fn accepts_audio(&self, generation: u64) -> bool {
        self.recorder_gen == generation && self.issue.is_none()
    }

    fn accepts_open(&self, generation: u64) -> bool {
        self.recorder_gen == generation
    }

    fn on_failure(&mut self, generation: u64, err: &audio::Error) -> FailurePlan {
        if generation != self.recorder_gen || self.issue.is_some() {
            return FailurePlan::Ignore;
        }
        if err.is_stream_invalidated() && self.loopback_retries < MAX_LOOPBACK_RETRIES {
            self.loopback_retries += 1;
            self.recorder_gen += 1;
            return FailurePlan::Reopen {
                generation: self.recorder_gen,
                pause_on_error: self.is_pinned(),
            };
        }
        if self.is_pinned() {
            self.recorder_gen += 1;
            self.issue = Some(DeviceIssue::from_error(err));
            FailurePlan::PauseWithIssue
        } else {
            FailurePlan::StopWithError
        }
    }

    fn on_reopen_ok(&mut self, device_name: String) {
        self.device_name = device_name;
        self.issue = None;
    }

    fn on_open_err(&mut self, err: &audio::Error) -> bool {
        if self.is_pinned() {
            self.issue = Some(DeviceIssue::from_error(err));
            true
        } else {
            false
        }
    }

    fn begin_switch(&mut self, new_device_id: String, saved_name: &str) -> u64 {
        self.recorder_gen += 1;
        self.output_device_id = new_device_id;
        self.device_name = pinned_device_label(&self.output_device_id, saved_name);
        self.issue = None;
        self.loopback_retries = 0;
        self.recorder_gen
    }
}

/// Tracks pre-gain audio activity and caption progress for inactivity timeouts and overlay status.
struct CaptureMonitor {
    last_activity_at: Instant,
    last_non_silent_at: Instant,
    status_cleared_at: Instant,
    /// Start of the current stretch of non-silent audio.
    present_since: Option<Instant>,
    last_loud_at: Option<Instant>,
    /// Start of the current stretch of loud audio, which pauses shorter than [`LOUD_RUN_GAP`]
    /// don't break.
    loud_since: Option<Instant>,
}

impl CaptureMonitor {
    fn new(now: Instant, last_activity_at: Instant) -> Self {
        Self {
            last_activity_at,
            last_non_silent_at: now,
            status_cleared_at: now,
            present_since: None,
            last_loud_at: None,
            loud_since: None,
        }
    }

    /// Observes one loopback chunk's pre-gain level. Returns `true` when it met the raw
    /// audibility threshold.
    fn on_audio(&mut self, now: Instant, raw_dbfs: f32) -> bool {
        if raw_dbfs <= RAW_SILENT_DBFS {
            return false;
        }
        if now.saturating_duration_since(self.last_non_silent_at) >= WAITING_AUDIO_AFTER {
            self.present_since = None;
            self.last_loud_at = None;
            self.loud_since = None;
        }
        self.present_since.get_or_insert(now);
        self.last_non_silent_at = now;
        let audible = raw_dbfs >= RAW_AUDIBLE_DBFS;
        if audible {
            self.last_activity_at = now;
        }
        if raw_dbfs >= UI_QUIET_DBFS {
            if self
                .last_loud_at
                .is_none_or(|last| now.saturating_duration_since(last) > LOUD_RUN_GAP)
            {
                self.loud_since = Some(now);
            }
            self.last_loud_at = Some(now);
        }
        audible
    }

    fn on_caption_progress(&mut self, now: Instant) {
        self.last_activity_at = now;
        self.status_cleared_at = now;
    }

    fn on_device_changed(&mut self, now: Instant) {
        self.last_non_silent_at = now;
        self.status_cleared_at = now;
        self.present_since = None;
        self.last_loud_at = None;
        self.loud_since = None;
    }

    fn since_activity(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.last_activity_at)
    }

    fn status(&self, now: Instant) -> Option<CaptureStatus> {
        let since = |at: Instant| now.saturating_duration_since(at.max(self.status_cleared_at));
        if since(self.last_non_silent_at) >= WAITING_AUDIO_AFTER {
            return Some(CaptureStatus::WaitingForAudio);
        }
        if let Some(present) = self.present_since
            && since(self.last_loud_at.unwrap_or(present)) >= QUIET_AUDIO_AFTER
        {
            return Some(CaptureStatus::QuietAudio);
        }
        if let (Some(loud), Some(last)) = (self.loud_since, self.last_loud_at)
            && now.saturating_duration_since(last) <= LOUD_RUN_GAP
            && since(loud) >= WAITING_CAPTIONS_AFTER
        {
            return Some(CaptureStatus::WaitingForCaptions);
        }
        None
    }
}

/// Returns `true` only when a `CaptionUpdate::Live` delivers genuinely new, nonempty text.
/// Repeated cumulative text and clearing an interim do not count as progress.
fn is_caption_progress(
    prev_committed: &str,
    prev_interim: &str,
    next_committed: &str,
    next_interim: &str,
) -> bool {
    let next_committed = next_committed.trim();
    let next_interim = next_interim.trim();
    let committed_progressed =
        !next_committed.is_empty() && next_committed != prev_committed.trim();
    let interim_progressed = !next_interim.is_empty() && next_interim != prev_interim.trim();
    committed_progressed || interim_progressed
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuardrailAction {
    Continue,
    Stop(CaptionsStopReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveCaptionConfig {
    provider: String,
    translate_to: Option<String>,
    /// Populated only when translating so editing `translate_model` while transcribing doesn't
    /// restart the live stream.
    translate_model: Option<String>,
}

impl ActiveCaptionConfig {
    fn from_config(config: &Config) -> Self {
        let translate_model = config.captions_translate_to.as_ref().map(|_| {
            config
                .provider()
                .translate_model(&config.translate_model)
                .map(|m| m.id.to_owned())
                .unwrap_or_default()
        });
        Self {
            provider: config.provider.clone(),
            translate_to: config.captions_translate_to.clone(),
            translate_model,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptionsStopReason {
    User,
    LimitReached,
    SilenceTimeout,
    KeyCleared,
    Quit,
    Restart,
}

pub struct OpenedLoopbackStream {
    recorder: Recorder,
    relay: UnboundedReceiver<LoopbackChunk>,
    device_name: String,
}

pub(super) struct PendingCaptionsStart {
    id: u64,
    provider: &'static dyn Provider,
    request: CaptionRequest,
    active_config: ActiveCaptionConfig,
    carry: Option<CaptionsCarryOver>,
    output_device_id: String,
    saved_device_name: String,
}

impl PendingCaptionsStart {
    pub(super) fn has_carry(&self) -> bool {
        self.carry.is_some()
    }

    fn matches_config(&self, config: &Config) -> bool {
        config.captions_output_device == self.output_device_id
            && ActiveCaptionConfig::from_config(config) == self.active_config
            && config.key.as_ref().map(crate::keys::ApiKey::expose)
                == Some(self.request.key.expose())
    }
}

/// Guarantees `Event::LoopbackOpened` is enqueued on the FIFO event channel before any
/// `Event::LoopbackFailed` from the same recorder generation, without blocking the converter
/// worker thread.
struct LoopbackOpenGate {
    state: Mutex<LoopbackOpenState>,
}

enum LoopbackOpenState {
    Pending(Option<audio::Error>),
    Opened,
}

impl LoopbackOpenGate {
    fn new() -> Self {
        Self {
            state: Mutex::new(LoopbackOpenState::Pending(None)),
        }
    }

    fn emit_failure(&self, err: audio::Error, send: impl FnOnce(audio::Error)) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match &mut *state {
            LoopbackOpenState::Pending(slot) => *slot = Some(err),
            LoopbackOpenState::Opened => send(err),
        }
    }

    fn emit_opened<T>(
        &self,
        result: Result<T, audio::Error>,
        send_opened: impl FnOnce(Result<T, audio::Error>),
        send_failed: impl FnOnce(audio::Error),
    ) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let early_err = match &mut *state {
            LoopbackOpenState::Pending(slot) => slot.take(),
            LoopbackOpenState::Opened => None,
        };
        let opened_ok = result.is_ok();
        send_opened(result);
        if opened_ok && let Some(err) = early_err {
            send_failed(err);
        }
        *state = LoopbackOpenState::Opened;
    }
}

fn resolve_initial_loopback(
    id: u64,
    initial_gen: u64,
    output_device_id: String,
    saved_device_name: &str,
    result: Result<OpenedLoopbackStream, audio::Error>,
) -> Result<(Option<OpenedLoopbackStream>, DeviceTracker), audio::Error> {
    match result {
        Ok(opened) => {
            let device =
                DeviceTracker::connected(output_device_id, opened.device_name.clone(), initial_gen);
            Ok((Some(opened), device))
        }
        Err(err)
            if !output_device_id.is_empty()
                && !matches!(err, audio::Error::PipeWireUnavailable) =>
        {
            let issue = DeviceIssue::from_error(&err);
            tracing::warn!(
                captions_id = id,
                error = %err,
                disconnected = matches!(issue, DeviceIssue::Disconnected),
                "pinned captions output device failed to open at startup; starting paused"
            );
            Ok((
                None,
                DeviceTracker::paused(output_device_id, saved_device_name, initial_gen, issue),
            ))
        }
        Err(err) => Err(err),
    }
}

pub(super) struct CaptionsCarryOver {
    started_at: Instant,
    last_activity_at: Instant,
    text: String,
}

pub(super) struct CaptionsSession {
    id: u64,
    started_at: Instant,
    monitor: CaptureMonitor,
    device: DeviceTracker,
    carry_over: String,
    stream_committed: String,
    interim: String,
    notice: Option<String>,
    warning_soon: bool,
    active_config: ActiveCaptionConfig,
    /// Kept open across loopback device swaps so the WebSocket continues uninterrupted.
    audio_tx: Option<UnboundedSender<CaptionAudio>>,
    recorder: Option<Recorder>,
    relay_task: Option<JoinHandle<()>>,
    task: Option<JoinHandle<()>>,
    tick_task: JoinHandle<()>,
    drain_timer: Option<Task<()>>,
    stopping: Option<CaptionsStopReason>,
}

impl CaptionsSession {
    #[allow(
        clippy::too_many_arguments,
        reason = "constructs an active captions session from its owned handles"
    )]
    fn new(
        id: u64,
        started_at: Instant,
        monitor: CaptureMonitor,
        device: DeviceTracker,
        carry_over: String,
        notice: Option<String>,
        warning_soon: bool,
        active_config: ActiveCaptionConfig,
        audio_tx: UnboundedSender<CaptionAudio>,
        recorder: Option<Recorder>,
        relay_task: Option<JoinHandle<()>>,
        task: JoinHandle<()>,
        tick_task: JoinHandle<()>,
    ) -> Self {
        Self {
            id,
            started_at,
            monitor,
            device,
            carry_over,
            stream_committed: String::new(),
            interim: String::new(),
            notice,
            warning_soon,
            active_config,
            audio_tx: Some(audio_tx),
            recorder,
            relay_task,
            task: Some(task),
            tick_task,
            drain_timer: None,
            stopping: None,
        }
    }

    pub(super) fn is_stopping(&self) -> bool {
        self.stopping.is_some()
    }

    fn combined_committed(&self) -> String {
        join_transcript(&self.carry_over, &self.stream_committed)
    }

    fn final_transcript(&self, include_interim: bool) -> String {
        let committed = self.combined_committed();
        if include_interim {
            join_transcript(&committed, &self.interim)
        } else {
            committed
        }
    }

    fn stop_recorder_immediately(&mut self) {
        if let Some(relay) = self.relay_task.take() {
            relay.abort();
        }
        self.recorder = None;
    }
}

impl Drop for CaptionsSession {
    fn drop(&mut self) {
        self.stop_recorder_immediately();
        self.audio_tx = None;
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.tick_task.abort();
    }
}

impl Controller {
    /// Shows a captions notification immediately when dictation is idle, or defers it until the
    /// active dictation finishes so captions errors are never silently dropped.
    fn captions_message(&mut self, text: String, cx: &mut App) {
        if self.session.is_idle() {
            self.pending_captions_message = None;
            self.message(text, cx);
        } else {
            self.pending_captions_message = Some(text);
        }
    }

    pub(super) fn toggle_captions(&mut self, cx: &mut App) {
        if !LIVE_CAPTIONS_SUPPORTED {
            return;
        }
        if self.captions.is_some() {
            self.begin_captions_stop(CaptionsStopReason::User, cx);
        } else if let Some(pending) = self.pending_captions.take() {
            self.abort_pending_start(pending.carry, cx);
        } else {
            self.start_captions(None, cx);
        }
    }

    pub(super) fn stop_captions_for_quit(&mut self, cx: &mut App) {
        if let Some(pending) = self.pending_captions.take() {
            self.abort_pending_start(pending.carry, cx);
            cx.quit();
            return;
        }
        self.begin_captions_stop(CaptionsStopReason::Quit, cx);
    }

    pub(super) fn on_captions_config_changed(&mut self, cx: &mut App) {
        let Some(session) = self.captions.as_ref() else {
            if let Some(pending) = self.pending_captions.as_ref() {
                let config = cx.global::<Config>();
                if config.key.is_none() {
                    let pending = self
                        .pending_captions
                        .take()
                        .expect("checked pending_captions");
                    self.abort_pending_start(pending.carry, cx);
                    self.captions_message("Live captions stopped — API key removed".into(), cx);
                } else if !pending.matches_config(config) {
                    let pending = self
                        .pending_captions
                        .take()
                        .expect("checked pending_captions");
                    tracing::info!(
                        captions_id = pending.id,
                        "captions settings changed while opening; restarting startup"
                    );
                    self.start_captions(pending.carry, cx);
                }
            }
            return;
        };
        if session.stopping.is_some() {
            return;
        }
        let config = cx.global::<Config>();
        if config.key.is_none() {
            self.begin_captions_stop(CaptionsStopReason::KeyCleared, cx);
        } else if ActiveCaptionConfig::from_config(config) != session.active_config {
            tracing::info!(
                captions_id = session.id,
                "caption mode changed; restarting stream"
            );
            self.begin_captions_stop(CaptionsStopReason::Restart, cx);
        } else if config.captions_output_device != session.device.output_device_id {
            let new_id = config.captions_output_device.clone();
            let saved_name = config.captions_output_device_name.clone();
            self.switch_captions_device(&new_id, &saved_name, cx);
        } else if !self.check_captions_guardrails(cx) {
            self.refresh_captions_window(cx);
        }
    }

    fn allocate_captions_id(&mut self) -> u64 {
        self.next_captions_id += 1;
        self.next_captions_id
    }

    pub(super) fn start_captions(&mut self, carry: Option<CaptionsCarryOver>, cx: &mut App) {
        if !LIVE_CAPTIONS_SUPPORTED || self.captions.is_some() || self.pending_captions.is_some() {
            return;
        }
        let Some((provider, request, active_config)) = self.prepare_captions_request(cx) else {
            self.abort_pending_start(carry, cx);
            return;
        };
        let id = self.allocate_captions_id();
        let config = cx.global::<Config>();
        let output_device_id = config.captions_output_device.clone();
        let saved_device_name = config.captions_output_device_name.clone();
        self.pending_captions = Some(PendingCaptionsStart {
            id,
            provider,
            request,
            active_config,
            carry,
            output_device_id: output_device_id.clone(),
            saved_device_name,
        });
        self.spawn_loopback_open(id, 1, output_device_id);
    }

    fn abort_pending_start(&mut self, carry: Option<CaptionsCarryOver>, cx: &mut App) {
        if let Some(carry) = carry {
            self.finish_captions_session(&carry.text, carry.started_at, cx);
        } else if let Err(err) = self.tray.set_captions_active(false) {
            tracing::warn!(error = %err, "can't update the tray icon");
        }
    }

    fn reject_stale_pending_start(
        &mut self,
        pending: &mut PendingCaptionsStart,
        result: &mut Option<Result<OpenedLoopbackStream, audio::Error>>,
        cx: &mut App,
    ) -> bool {
        let config = cx.global::<Config>();
        let key_missing = config.key.is_none();
        if !key_missing && pending.matches_config(config) {
            return false;
        }
        if let Some(Ok(opened)) = result.take() {
            self.drop_recorder_async(opened.recorder);
        }
        let carry = pending.carry.take();
        if key_missing {
            self.abort_pending_start(carry, cx);
            self.captions_message("Live captions stopped — API key removed".into(), cx);
        } else {
            self.start_captions(carry, cx);
        }
        true
    }

    fn finish_captions_start(
        &mut self,
        mut pending: PendingCaptionsStart,
        result: Result<OpenedLoopbackStream, audio::Error>,
        cx: &mut App,
    ) {
        let mut result = Some(result);
        if self.reject_stale_pending_start(&mut pending, &mut result, cx) {
            return;
        }
        let id = pending.id;
        let result = result.expect("non-stale start kept result");
        let initial_gen = 1;
        let (opened_stream, device) = match resolve_initial_loopback(
            id,
            initial_gen,
            pending.output_device_id,
            &pending.saved_device_name,
            result,
        ) {
            Ok(resolved) => resolved,
            Err(err) => {
                tracing::warn!(captions_id = id, error = %err, "system audio capture failed");
                self.abort_pending_start(pending.carry, cx);
                self.captions_message(err.to_string(), cx);
                return;
            }
        };

        let now = Instant::now();
        let has_carry = pending.carry.is_some();
        let (started_at, last_activity_at, carry_over) =
            pending.carry.map_or((now, now, String::new()), |c| {
                (c.started_at, c.last_activity_at, c.text)
            });
        let monitor = CaptureMonitor::new(now, last_activity_at);
        let config = cx.global::<Config>();
        let (warning_soon, notice) = initial_warning_state(
            has_carry,
            now.saturating_duration_since(started_at),
            config.captions_max_duration,
        );
        let initial_view = build_captions_view(
            &pending.active_config,
            &device,
            &monitor,
            &carry_over,
            "",
            "",
            notice.as_deref(),
            warning_soon,
            started_at,
            config,
            now,
        );
        if let Err(err) = self.show_captions_window(initial_view, cx) {
            tracing::error!(captions_id = id, "can't open live captions window: {err:#}");
            if let Some(opened) = opened_stream {
                self.drop_recorder_async(opened.recorder);
            }
            self.finish_captions_session(&carry_over, started_at, cx);
            self.captions_message("Can't open live captions window".into(), cx);
            return;
        }

        self.pending_captions_message = None;
        let (stream_tx, stream_rx) = mpsc::unbounded_channel();
        let (recorder, relay_task) = opened_stream.map_or((None, None), |opened| {
            let relay_task =
                self.spawn_loopback_relay(id, initial_gen, opened.relay, stream_tx.clone());
            (Some(opened.recorder), Some(relay_task))
        });
        let (task, tick_task) = self.spawn_captions_tasks(
            id,
            pending.provider,
            pending.request,
            pending.active_config.translate_to.is_some(),
            stream_rx,
        );
        tracing::info!(
            captions_id = id,
            provider = pending.provider.id(),
            translating = pending.active_config.translate_to.is_some(),
            device = %device.device_name,
            pinned = device.is_pinned(),
            paused = device.is_paused(),
            "live captions started"
        );
        self.idle_id += 1;
        self.captions = Some(CaptionsSession::new(
            id,
            started_at,
            monitor,
            device,
            carry_over,
            notice,
            warning_soon,
            pending.active_config,
            stream_tx,
            recorder,
            relay_task,
            task,
            tick_task,
        ));
        if let Err(err) = self.tray.set_captions_active(true) {
            tracing::warn!(error = %err, "can't update the tray icon");
        }
        self.reposition_pill(cx);
    }

    fn prepare_captions_request(
        &mut self,
        cx: &mut App,
    ) -> Option<(&'static dyn Provider, CaptionRequest, ActiveCaptionConfig)> {
        let config = cx.global::<Config>();
        let provider = config.provider();
        let Some(key) = config.key.clone() else {
            tracing::warn!(
                provider = provider.id(),
                "captions blocked: no API key configured"
            );
            self.captions_message(
                format!("Add your {} API key in Settings", provider.name()),
                cx,
            );
            return None;
        };
        let mode = match &config.captions_translate_to {
            Some(target) => {
                let Some(model) = provider.translate_model(&config.translate_model) else {
                    self.captions_message(
                        format!("{} doesn't support live translation", provider.name()),
                        cx,
                    );
                    return None;
                };
                CaptionMode::Translate {
                    model: model.id,
                    target_language: target.clone(),
                }
            }
            None => CaptionMode::Transcribe {
                // System audio comes from arbitrary videos, meetings, and music; always auto-detect
                // instead of forwarding dictation language hints that bias live interim hypotheses.
                languages: Vec::new(),
                vocabulary: config.vocabulary(),
            },
        };
        Some((
            provider,
            CaptionRequest { key, mode },
            ActiveCaptionConfig::from_config(config),
        ))
    }

    fn spawn_captions_tasks(
        &self,
        id: u64,
        provider: &'static dyn Provider,
        request: CaptionRequest,
        translating: bool,
        stream_rx: UnboundedReceiver<CaptionAudio>,
    ) -> (JoinHandle<()>, JoinHandle<()>) {
        let events = self.events.clone();
        let span = tracing::info_span!(
            "captions",
            captions_id = id,
            provider = provider.id(),
            translating,
        );
        let task = self.runtime.spawn(
            async move {
                let updates = events.clone();
                let on_update =
                    Box::new(move |update| updates.send(Event::CaptionsUpdate(id, update)));
                let result = provider
                    .stream_captions(request, stream_rx, on_update)
                    .await;
                events.send(Event::CaptionsEnded(id, result));
            }
            .instrument(span),
        );
        let tick_events = self.events.clone();
        let tick_task = self.runtime.spawn(async move {
            let mut interval = tokio::time::interval(CAPTIONS_TICK);
            interval.tick().await;
            loop {
                interval.tick().await;
                tick_events.send(Event::CaptionsTick(id));
            }
        });
        (task, tick_task)
    }

    fn spawn_loopback_open(&self, id: u64, generation: u64, output_device: String) {
        let events = self.events.clone();
        self.runtime.spawn_blocking(move || {
            let (captured, relay) = mpsc::unbounded_channel::<LoopbackChunk>();
            let gate = Arc::new(LoopbackOpenGate::new());
            let err_gate = Arc::clone(&gate);
            let err_events = events.clone();
            let result =
                Recorder::start_loopback_with_error(id, &output_device, captured, move |err| {
                    err_gate.emit_failure(err, |err| {
                        err_events.send(Event::LoopbackFailed(id, generation, err));
                    });
                })
                .map(|(recorder, device_name)| OpenedLoopbackStream {
                    recorder,
                    relay,
                    device_name,
                });
            gate.emit_opened(
                result,
                |res| events.send(Event::LoopbackOpened(id, generation, res)),
                |err| events.send(Event::LoopbackFailed(id, generation, err)),
            );
        });
    }

    fn spawn_loopback_relay(
        &self,
        id: u64,
        generation: u64,
        mut relay: UnboundedReceiver<LoopbackChunk>,
        stream_tx: UnboundedSender<CaptionAudio>,
    ) -> JoinHandle<()> {
        let audio_events = self.events.clone();
        self.runtime.spawn(async move {
            while let Some(chunk) = relay.recv().await {
                audio_events.send(Event::CaptionsAudio(id, generation, chunk.raw_dbfs));
                let audible = chunk.raw_dbfs >= RAW_AUDIBLE_DBFS;
                if stream_tx
                    .send(CaptionAudio {
                        pcm: chunk.pcm,
                        audible,
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
    }

    fn drop_recorder_async(&self, recorder: Recorder) {
        self.runtime.spawn_blocking(move || drop(recorder));
    }

    fn show_captions_window(
        &mut self,
        view: captions::ViewState,
        cx: &mut App,
    ) -> anyhow::Result<()> {
        if let Some(handle) = self.captions_window {
            if captions::show(handle, view.clone(), cx) {
                return Ok(());
            }
            self.captions_window = None;
        }
        let events = self.events.clone();
        let handle = captions::open(view, move || events.send(Event::CaptionsMoved), cx)?;
        self.captions_window = Some(handle);
        Ok(())
    }

    fn refresh_captions_window(&mut self, cx: &mut App) {
        let Some(session) = self.captions.as_ref() else {
            return;
        };
        let id = session.id;
        let stopping = session.stopping.is_some();
        let view = captions_view(session, cx.global::<Config>(), Instant::now());
        if let Some(handle) = self.captions_window {
            if captions::update(handle, view.clone(), cx) {
                return;
            }
            self.captions_window = None;
        }
        if stopping {
            return;
        }
        tracing::warn!(
            captions_id = id,
            "captions overlay closed unexpectedly; reopening"
        );
        if let Err(err) = self.show_captions_window(view, cx) {
            tracing::error!(
                captions_id = id,
                "can't reopen live captions window: {err:#}"
            );
            self.stop_captions_after_error(id, "Live captions stopped — overlay closed".into(), cx);
        }
    }

    fn begin_captions_stop(&mut self, reason: CaptionsStopReason, cx: &mut App) {
        let Some(session) = self.captions.as_mut() else {
            if reason == CaptionsStopReason::Quit {
                cx.quit();
            }
            return;
        };
        if let Some(existing) = session.stopping {
            if let Some(next) = upgrade_stop_reason(existing, reason) {
                session.stopping = Some(next);
            }
            return;
        }
        let id = session.id;
        tracing::info!(captions_id = id, reason = ?reason, "draining live captions");
        session.stopping = Some(reason);
        // Drop loopback first so its tail flushes through the relay, then drop our audio_tx clone
        // so the stream sees channel closure, sends audioStreamEnd, and drains the final words.
        session.recorder = None;
        session.audio_tx = None;
        let events = self.events.clone();
        session.drain_timer = Some(cx.spawn(async move |cx| {
            cx.background_executor().timer(CAPTIONS_DRAIN_TIMEOUT).await;
            events.send(Event::CaptionsDrainTimeout(id));
        }));
    }

    pub(super) fn on_captions_update(&mut self, id: u64, update: CaptionUpdate, cx: &mut App) {
        let Some(session) = self.captions.as_mut().filter(|s| s.id == id) else {
            return;
        };
        match update {
            CaptionUpdate::Live { committed, interim } => {
                if is_caption_progress(
                    &session.stream_committed,
                    &session.interim,
                    &committed,
                    &interim,
                ) {
                    session.monitor.on_caption_progress(Instant::now());
                }
                session.stream_committed = committed;
                session.interim = interim;
            }
            CaptionUpdate::SegmentDone(finished) => {
                append_transcript(&mut session.carry_over, &finished);
                session.stream_committed.clear();
                session.interim.clear();
            }
            CaptionUpdate::Notice(notice) => {
                session.notice =
                    notice.or_else(|| session.warning_soon.then(|| WARNING_NOTICE.to_owned()));
            }
        }
        self.refresh_captions_window(cx);
    }

    pub(super) fn on_captions_audio(
        &mut self,
        id: u64,
        generation: u64,
        raw_dbfs: f32,
        cx: &mut App,
    ) {
        let now = Instant::now();
        let status_changed = {
            let Some(session) = self
                .captions
                .as_mut()
                .filter(|s| s.id == id && s.device.accepts_audio(generation))
            else {
                return;
            };
            let before = session.monitor.status(now);
            if session.monitor.on_audio(now, raw_dbfs) {
                session.device.loopback_retries = 0;
            }
            session.monitor.status(now) != before
        };
        if let Some(handle) = self.captions_window {
            captions::push_level(handle, audio::dbfs_to_level(raw_dbfs), cx);
        }
        if status_changed {
            self.refresh_captions_window(cx);
        }
    }

    pub(super) fn on_loopback_opened(
        &mut self,
        id: u64,
        generation: u64,
        result: Result<OpenedLoopbackStream, audio::Error>,
        cx: &mut App,
    ) {
        if self.pending_captions.as_ref().is_some_and(|p| p.id == id) {
            let pending = self
                .pending_captions
                .take()
                .expect("checked pending_captions id");
            self.finish_captions_start(pending, result, cx);
            return;
        }

        let Some(stream_tx) = self
            .captions
            .as_ref()
            .filter(|s| s.id == id && s.stopping.is_none() && s.device.accepts_open(generation))
            .and_then(|s| s.audio_tx.clone())
        else {
            if let Ok(opened) = result {
                self.drop_recorder_async(opened.recorder);
            }
            return;
        };

        match result {
            Ok(opened) => {
                let relay_task = self.spawn_loopback_relay(id, generation, opened.relay, stream_tx);
                if let Some(session) = self.captions.as_mut().filter(|s| s.id == id) {
                    tracing::info!(
                        captions_id = id,
                        device = %opened.device_name,
                        pinned = session.device.is_pinned(),
                        "captions loopback device opened"
                    );
                    session.recorder = Some(opened.recorder);
                    session.relay_task = Some(relay_task);
                    session.device.on_reopen_ok(opened.device_name);
                    session.monitor.on_device_changed(Instant::now());
                }
                self.refresh_captions_window(cx);
            }
            Err(err) => {
                let paused = !matches!(err, audio::Error::PipeWireUnavailable)
                    && self
                        .captions
                        .as_mut()
                        .filter(|s| s.id == id)
                        .is_some_and(|s| s.device.on_open_err(&err));
                if paused {
                    tracing::warn!(
                        captions_id = id,
                        error = %err,
                        disconnected = err.is_device_missing(),
                        "pinned captions output device failed to open; pausing capture"
                    );
                    self.refresh_captions_window(cx);
                } else {
                    tracing::error!(
                        captions_id = id,
                        error = %err,
                        "opening default captions output device failed"
                    );
                    self.stop_captions_after_error(id, err.to_string(), cx);
                }
            }
        }
    }

    pub(super) fn on_loopback_failed(
        &mut self,
        id: u64,
        generation: u64,
        err: &audio::Error,
        cx: &mut App,
    ) {
        let (plan, output_device_id, retry, has_stream) = {
            let Some(session) = self
                .captions
                .as_mut()
                .filter(|s| s.id == id && s.stopping.is_none())
            else {
                return;
            };
            let plan = session.device.on_failure(generation, err);
            if matches!(plan, FailurePlan::Ignore) {
                return;
            }
            session.stop_recorder_immediately();
            (
                plan,
                session.device.output_device_id.clone(),
                session.device.loopback_retries,
                session.audio_tx.is_some(),
            )
        };

        match plan {
            FailurePlan::Ignore => {}
            FailurePlan::Reopen {
                generation: next_gen,
                pause_on_error,
            } => {
                if has_stream {
                    tracing::info!(
                        captions_id = id,
                        retry,
                        pinned = pause_on_error,
                        "output device changed; reopening loopback"
                    );
                    self.spawn_loopback_open(id, next_gen, output_device_id);
                    return;
                }
                self.stop_captions_after_error(id, err.to_string(), cx);
            }
            FailurePlan::PauseWithIssue => {
                tracing::warn!(
                    captions_id = id,
                    error = %err,
                    disconnected = err.is_device_missing(),
                    "pinned captions output device capture failed; pausing capture"
                );
                self.refresh_captions_window(cx);
            }
            FailurePlan::StopWithError => {
                tracing::error!(captions_id = id, error = %err, "loopback capture failed");
                self.stop_captions_after_error(id, err.to_string(), cx);
            }
        }
    }

    pub(super) fn retry_captions_device(&mut self, cx: &mut App) {
        let Some((device_id, saved_name)) = self
            .captions
            .as_ref()
            .filter(|s| s.stopping.is_none() && s.device.is_paused())
            .map(|s| {
                (
                    s.device.output_device_id.clone(),
                    s.device.device_name.clone(),
                )
            })
        else {
            return;
        };
        self.switch_captions_device(&device_id, &saved_name, cx);
    }

    pub(super) fn use_default_captions_device(&mut self, cx: &mut App) {
        if self.captions.as_ref().is_none_or(|s| s.stopping.is_some()) {
            return;
        }
        config::update(cx, |c| {
            c.captions_output_device.clear();
            c.captions_output_device_name.clear();
        });
        self.switch_captions_device("", "", cx);
    }

    fn switch_captions_device(&mut self, new_device_id: &str, saved_name: &str, cx: &mut App) {
        let (id, next_gen, has_stream) = {
            let Some(session) = self.captions.as_mut().filter(|s| s.stopping.is_none()) else {
                return;
            };
            session.stop_recorder_immediately();
            let next_gen = session
                .device
                .begin_switch(new_device_id.to_owned(), saved_name);
            (session.id, next_gen, session.audio_tx.is_some())
        };
        if has_stream {
            self.spawn_loopback_open(id, next_gen, new_device_id.to_owned());
        }
        self.refresh_captions_window(cx);
    }

    fn stop_captions_after_error(&mut self, id: u64, message: String, cx: &mut App) {
        let Some(session) = self.captions.take_if(|s| s.id == id) else {
            return;
        };
        let transcript = session.final_transcript(true);
        let started_at = session.started_at;
        drop(session);
        self.finish_captions_session(&transcript, started_at, cx);
        self.captions_message(message, cx);
    }

    pub(super) fn on_captions_tick(&mut self, id: u64, cx: &mut App) {
        if !self
            .captions
            .as_ref()
            .is_some_and(|s| s.id == id && s.stopping.is_none())
        {
            return;
        }
        if self.check_captions_guardrails(cx) {
            return;
        }
        self.refresh_captions_window(cx);
    }

    fn check_captions_guardrails(&mut self, cx: &mut App) -> bool {
        let Some(session) = self.captions.as_mut() else {
            return false;
        };
        let config = cx.global::<Config>();
        let now = Instant::now();
        let action = eval_guardrails(
            session.stopping.is_some(),
            now.saturating_duration_since(session.started_at),
            session.monitor.since_activity(now),
            config.captions_max_duration,
            config.captions_silence_timeout,
            &mut session.warning_soon,
            &mut session.notice,
        );
        if let GuardrailAction::Stop(reason) = action {
            tracing::info!(
                captions_id = session.id,
                reason = ?reason,
                "live captions guardrail triggered"
            );
            self.begin_captions_stop(reason, cx);
            return true;
        }
        false
    }

    pub(super) fn on_captions_ended(
        &mut self,
        id: u64,
        result: Option<Result<(), provider::Error>>,
        cx: &mut App,
    ) {
        let Some(session) = self.captions.take_if(|s| s.id == id) else {
            return;
        };
        let reason = session.stopping;
        let include_interim = result.is_none() || matches!(result, Some(Err(_)));
        let transcript = session.final_transcript(include_interim);
        let started_at = session.started_at;
        let last_activity_at = session.monitor.last_activity_at;
        drop(session);

        if reason == Some(CaptionsStopReason::Restart) {
            self.start_captions(
                Some(CaptionsCarryOver {
                    started_at,
                    last_activity_at,
                    text: transcript,
                }),
                cx,
            );
            return;
        }

        self.finish_captions_session(&transcript, started_at, cx);
        match reason {
            Some(CaptionsStopReason::Quit) => cx.quit(),
            Some(CaptionsStopReason::LimitReached) => {
                self.captions_message("Live captions reached the time limit".into(), cx);
            }
            Some(CaptionsStopReason::SilenceTimeout) => {
                self.captions_message("Live captions stopped after silence".into(), cx);
            }
            Some(CaptionsStopReason::KeyCleared) => {
                self.captions_message("Live captions stopped — API key removed".into(), cx);
            }
            None if let Some(Err(err)) = result => {
                tracing::warn!(
                    captions_id = id,
                    category = err.category(),
                    "live captions stream failed"
                );
                self.captions_message(format!("Live captions stopped: {err}"), cx);
            }
            Some(CaptionsStopReason::User | CaptionsStopReason::Restart) | None => {}
        }
    }

    fn finish_captions_session(&mut self, transcript: &str, started_at: Instant, cx: &mut App) {
        let seconds = started_at.elapsed().as_secs_f64();
        let trimmed = transcript.trim();
        if !trimmed.is_empty() {
            history::record_captions(cx, trimmed, seconds);
        }
        tracing::info!(
            elapsed_secs = seconds,
            word_count = trimmed.split_whitespace().count(),
            "live captions ended"
        );
        if let Some(handle) = self.captions_window
            && !captions::hide(handle, cx)
        {
            self.captions_window = None;
        }
        if let Err(err) = self.tray.set_captions_active(false) {
            tracing::warn!(error = %err, "can't update the tray icon");
        }
        self.reposition_pill(cx);
        self.release_when_idle(cx);
    }
}

fn initial_warning_state(
    has_carry: bool,
    elapsed: Duration,
    max_duration: CaptionsMaxDuration,
) -> (bool, Option<String>) {
    let warning_soon =
        has_carry && max_duration.duration().saturating_sub(elapsed) <= CAPTIONS_WARNING_BEFORE;
    (
        warning_soon,
        warning_soon.then(|| WARNING_NOTICE.to_owned()),
    )
}

fn eval_guardrails(
    stopping: bool,
    elapsed: Duration,
    since_audible: Duration,
    max_duration: CaptionsMaxDuration,
    silence_timeout: SilenceTimeout,
    warning_soon: &mut bool,
    notice: &mut Option<String>,
) -> GuardrailAction {
    if stopping {
        return GuardrailAction::Continue;
    }
    let max = max_duration.duration();
    if elapsed >= max {
        return GuardrailAction::Stop(CaptionsStopReason::LimitReached);
    }
    if max.saturating_sub(elapsed) <= CAPTIONS_WARNING_BEFORE {
        *warning_soon = true;
        if notice.is_none() {
            *notice = Some(WARNING_NOTICE.to_owned());
        }
    } else if *warning_soon {
        *warning_soon = false;
        if notice.as_deref() == Some(WARNING_NOTICE) {
            *notice = None;
        }
    }
    if let Some(limit) = silence_timeout.duration()
        && since_audible >= limit
    {
        return GuardrailAction::Stop(CaptionsStopReason::SilenceTimeout);
    }
    GuardrailAction::Continue
}

fn captions_view(session: &CaptionsSession, config: &Config, now: Instant) -> captions::ViewState {
    build_captions_view(
        &session.active_config,
        &session.device,
        &session.monitor,
        &session.carry_over,
        &session.stream_committed,
        &session.interim,
        session.notice.as_deref(),
        session.warning_soon,
        session.started_at,
        config,
        now,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "renders captions view both before session activation and during updates"
)]
fn build_captions_view(
    active_config: &ActiveCaptionConfig,
    device: &DeviceTracker,
    monitor: &CaptureMonitor,
    carry_over: &str,
    stream_committed: &str,
    interim: &str,
    notice: Option<&str>,
    warning_soon: bool,
    started_at: Instant,
    config: &Config,
    now: Instant,
) -> captions::ViewState {
    let target_language = active_config.translate_to.as_deref().map(|code| {
        languages::translate_name(code)
            .unwrap_or(code)
            .to_owned()
            .into()
    });
    // Device issues and connection notices take priority over ordinary waiting/quiet capture status.
    let device_issue = device.banner_message().map(Into::into);
    let has_connection_notice = notice.is_some_and(|notice| notice != WARNING_NOTICE);
    let capture_status = if device_issue.is_some() || has_connection_notice {
        None
    } else {
        monitor
            .status(now)
            .map(|status| format_capture_status(status, &device.device_name).into())
    };
    captions::ViewState {
        committed: captions::tail_join(carry_over, stream_committed).into(),
        interim: interim.to_owned().into(),
        target_language,
        elapsed: format_elapsed(now.saturating_duration_since(started_at)),
        max_label: config.captions_max_duration.short_label().into(),
        warning_soon,
        notice: notice.map(|s| s.to_owned().into()),
        capture_status,
        device_issue,
        stop_hint: config
            .captions_keys
            .as_ref()
            .map(|s| format!("{s} to stop").into()),
        click_through: crate::os_window::CLICK_THROUGH_SUPPORTED && config.captions_click_through,
    }
}

fn append_transcript(target: &mut String, segment: &str) {
    let segment = segment.trim();
    if segment.is_empty() {
        return;
    }
    if !target.is_empty() && !target.chars().last().is_some_and(char::is_whitespace) {
        target.push(' ');
    }
    target.push_str(segment);
}

/// Returns the replacement stop reason if `incoming` outranks `existing` while draining.
fn upgrade_stop_reason(
    existing: CaptionsStopReason,
    incoming: CaptionsStopReason,
) -> Option<CaptionsStopReason> {
    if incoming == CaptionsStopReason::Quit {
        Some(CaptionsStopReason::Quit)
    } else if existing == CaptionsStopReason::Restart && incoming != CaptionsStopReason::Restart {
        Some(incoming)
    } else {
        None
    }
}

fn join_transcript(prefix: &str, suffix: &str) -> String {
    match (prefix.trim(), suffix.trim()) {
        ("", s) => s.to_owned(),
        (p, "") => p.to_owned(),
        (p, s) => format!("{p} {s}"),
    }
}

fn format_elapsed(elapsed: Duration) -> SharedString {
    let total = elapsed.as_secs();
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}").into()
    } else {
        format!("{minutes:02}:{seconds:02}").into()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{
        ActiveCaptionConfig, CaptionsStopReason, CaptureMonitor, CaptureStatus, DeviceIssue,
        DeviceTracker, FailurePlan, GuardrailAction, WARNING_NOTICE, eval_guardrails,
        format_capture_status, format_elapsed, is_caption_progress, join_transcript,
        upgrade_stop_reason,
    };
    use crate::audio;
    use crate::config::{CaptionsMaxDuration, Config, SilenceTimeout};

    #[test]
    fn active_caption_config_ignores_unrelated_edits_and_catches_mode_switches() {
        let mut config = Config::default();
        let base = ActiveCaptionConfig::from_config(&config);

        // Typing vocabulary, changing languages, moving, resizing or clicking through the overlay,
        // or editing translate_model while transcribing must NOT trigger a captions restart.
        config.vocabulary = "Typeaway, GPUI".into();
        config.languages = vec!["bn-BD".into()];
        config.captions_position = Some((100, 200));
        config.captions_size = Some((900, 240));
        config.captions_click_through = true;
        config.captions_output_device = "wasapi:headphones".into();
        config.captions_output_device_name = "Headphones".into();
        config.translate_model = "other-model".into();
        assert_eq!(ActiveCaptionConfig::from_config(&config), base);

        // Switching to translation DOES change ActiveCaptionConfig.
        config.captions_translate_to = Some("en".into());
        let translating = ActiveCaptionConfig::from_config(&config);
        assert_ne!(translating, base);

        // Changing target language DOES change ActiveCaptionConfig.
        config.captions_translate_to = Some("es".into());
        assert_ne!(ActiveCaptionConfig::from_config(&config), translating);
    }

    #[test]
    fn transcript_join_and_elapsed_formatting() {
        assert_eq!(join_transcript("", "hello"), "hello");
        assert_eq!(join_transcript("hello", ""), "hello");
        assert_eq!(join_transcript("hello", "world"), "hello world");
        assert_eq!(format_elapsed(Duration::from_secs(65)), "01:05");
        assert_eq!(format_elapsed(Duration::from_secs(3665)), "1:01:05");
    }

    #[test]
    fn user_stop_and_quit_override_pending_captions_restart() {
        assert_eq!(
            upgrade_stop_reason(CaptionsStopReason::Restart, CaptionsStopReason::User),
            Some(CaptionsStopReason::User)
        );
        assert_eq!(
            upgrade_stop_reason(CaptionsStopReason::Restart, CaptionsStopReason::Quit),
            Some(CaptionsStopReason::Quit)
        );
        assert_eq!(
            upgrade_stop_reason(CaptionsStopReason::User, CaptionsStopReason::Quit),
            Some(CaptionsStopReason::Quit)
        );
        assert_eq!(
            upgrade_stop_reason(CaptionsStopReason::User, CaptionsStopReason::Restart),
            None
        );
    }

    #[test]
    fn guardrails_prefer_max_duration_over_silence_and_respect_stopping() {
        let mut warning_soon = false;
        let mut notice = None;
        let action = eval_guardrails(
            false,
            Duration::from_mins(30),
            Duration::from_mins(10),
            CaptionsMaxDuration::Minutes30,
            SilenceTimeout::Minutes5,
            &mut warning_soon,
            &mut notice,
        );
        assert_eq!(
            action,
            GuardrailAction::Stop(CaptionsStopReason::LimitReached)
        );

        let stopped = eval_guardrails(
            true,
            Duration::from_mins(30),
            Duration::from_mins(10),
            CaptionsMaxDuration::Minutes30,
            SilenceTimeout::Minutes5,
            &mut warning_soon,
            &mut notice,
        );
        assert_eq!(stopped, GuardrailAction::Continue);
        assert!(!warning_soon);
        assert!(notice.is_none());
    }

    #[test]
    fn guardrails_warning_sets_and_clears_on_limit_raise_without_clobbering_other_notices() {
        let mut warning_soon = false;
        let mut notice = None;

        // Within 1 minute of 30m limit: sets warning_soon and WARNING_NOTICE.
        let action = eval_guardrails(
            false,
            Duration::from_secs(29 * 60 + 10),
            Duration::from_secs(5),
            CaptionsMaxDuration::Minutes30,
            SilenceTimeout::Minutes5,
            &mut warning_soon,
            &mut notice,
        );
        assert_eq!(action, GuardrailAction::Continue);
        assert!(warning_soon);
        assert_eq!(notice.as_deref(), Some(WARNING_NOTICE));

        // Raising max duration clears both warning_soon and WARNING_NOTICE.
        let action = eval_guardrails(
            false,
            Duration::from_secs(29 * 60 + 10),
            Duration::from_secs(5),
            CaptionsMaxDuration::Hour1,
            SilenceTimeout::Minutes5,
            &mut warning_soon,
            &mut notice,
        );
        assert_eq!(action, GuardrailAction::Continue);
        assert!(!warning_soon);
        assert!(notice.is_none());

        // When a transient notice is active, entering and leaving the warning window preserves it.
        notice = Some("Reconnecting…".into());
        let action = eval_guardrails(
            false,
            Duration::from_secs(29 * 60 + 30),
            Duration::from_secs(5),
            CaptionsMaxDuration::Minutes30,
            SilenceTimeout::Minutes5,
            &mut warning_soon,
            &mut notice,
        );
        assert_eq!(action, GuardrailAction::Continue);
        assert!(warning_soon);
        assert_eq!(notice.as_deref(), Some("Reconnecting…"));

        let action = eval_guardrails(
            false,
            Duration::from_secs(29 * 60 + 30),
            Duration::from_secs(5),
            CaptionsMaxDuration::Hour1,
            SilenceTimeout::Minutes5,
            &mut warning_soon,
            &mut notice,
        );
        assert_eq!(action, GuardrailAction::Continue);
        assert!(!warning_soon);
        assert_eq!(notice.as_deref(), Some("Reconnecting…"));
    }

    #[test]
    fn guardrails_silence_timeout_stops_unless_off() {
        let mut warning_soon = false;
        let mut notice = None;
        let action = eval_guardrails(
            false,
            Duration::from_mins(10),
            Duration::from_mins(5),
            CaptionsMaxDuration::Hour1,
            SilenceTimeout::Minutes5,
            &mut warning_soon,
            &mut notice,
        );
        assert_eq!(
            action,
            GuardrailAction::Stop(CaptionsStopReason::SilenceTimeout)
        );

        let action = eval_guardrails(
            false,
            Duration::from_mins(10),
            Duration::from_mins(20),
            CaptionsMaxDuration::Hour1,
            SilenceTimeout::Off,
            &mut warning_soon,
            &mut notice,
        );
        assert_eq!(action, GuardrailAction::Continue);
    }

    #[test]
    fn hiss_at_minus_55_dbfs_without_captions_times_out_while_minus_52_with_captions_stays_active()
    {
        let t0 = Instant::now();
        let mut hiss = CaptureMonitor::new(t0, t0);
        // 5 minutes of steady -55 dBFS hiss and inserted padding with no captions.
        for sec in 1..=300 {
            let now = t0 + Duration::from_secs(sec);
            assert!(!hiss.on_audio(now, -55.0));
            assert!(!hiss.on_audio(now, f32::NEG_INFINITY));
        }
        let t_end = t0 + Duration::from_secs(300);
        assert_eq!(hiss.since_activity(t_end), Duration::from_secs(300));
        assert_eq!(hiss.status(t_end), Some(CaptureStatus::QuietAudio));
        let mut warning_soon = false;
        let mut notice = None;
        assert_eq!(
            eval_guardrails(
                false,
                Duration::from_secs(300),
                hiss.since_activity(t_end),
                CaptionsMaxDuration::Hour1,
                SilenceTimeout::Minutes5,
                &mut warning_soon,
                &mut notice,
            ),
            GuardrailAction::Stop(CaptionsStopReason::SilenceTimeout)
        );

        // -52 dBFS speech with continuing captions stays active past 5 minutes and keeps status clear.
        let mut quiet_speech = CaptureMonitor::new(t0, t0);
        for sec in 1..=300 {
            let now = t0 + Duration::from_secs(sec);
            assert!(!quiet_speech.on_audio(now, -52.0));
            if sec % 4 == 0 {
                quiet_speech.on_caption_progress(now);
            }
        }
        assert!(quiet_speech.since_activity(t_end) < Duration::from_secs(5));
        assert_eq!(quiet_speech.status(t_end), None);
        assert_eq!(
            eval_guardrails(
                false,
                Duration::from_secs(300),
                quiet_speech.since_activity(t_end),
                CaptionsMaxDuration::Hour1,
                SilenceTimeout::Minutes5,
                &mut warning_soon,
                &mut notice,
            ),
            GuardrailAction::Continue
        );
    }

    #[test]
    fn caption_progress_ignores_repeats_and_cleared_interims() {
        assert!(!is_caption_progress("", "", "", ""));
        assert!(!is_caption_progress("Hello.", "", "Hello.", ""));
        assert!(!is_caption_progress("Hello.", "", "  Hello.  ", ""));
        assert!(!is_caption_progress("Hello.", "draft", "Hello.", ""));
        assert!(!is_caption_progress("", "draft", "", "   "));

        assert!(is_caption_progress("", "", "", "Hel"));
        assert!(is_caption_progress("", "Hel", "", "Hello"));
        assert!(is_caption_progress("", "Hello", "Hello.", ""));
        assert!(is_caption_progress("Hello.", "", "Hello. Next.", ""));
    }

    #[test]
    fn overlay_capture_status_transitions_and_device_names() {
        let t0 = Instant::now();
        let mut monitor = CaptureMonitor::new(t0, t0);

        // Absent or <= -80 dBFS real frames for 5 s -> Waiting for audio on <device>.
        assert_eq!(monitor.status(t0 + Duration::from_secs(4)), None);
        assert!(!monitor.on_audio(t0 + Duration::from_secs(4), -80.0));
        assert!(!monitor.on_audio(t0 + Duration::from_secs(5), f32::NEG_INFINITY));
        assert_eq!(
            monitor.status(t0 + Duration::from_secs(5)),
            Some(CaptureStatus::WaitingForAudio)
        );
        assert_eq!(
            format_capture_status(CaptureStatus::WaitingForAudio, "Headphones"),
            "Waiting for audio on Headphones"
        );

        // -45 dBFS audio resets inactivity (>= -47.5) and clears waiting immediately. The leveler
        // fully raises it, so it never counts as quiet.
        let t6 = t0 + Duration::from_secs(6);
        assert!(monitor.on_audio(t6, -45.0));
        assert_eq!(monitor.since_activity(t6), Duration::ZERO);
        assert_eq!(monitor.status(t6), None);

        // Audio below the leveler's full range (-50 dBFS) for 5 s -> quiet.
        for sec in 7..=11 {
            assert!(!monitor.on_audio(t0 + Duration::from_secs(sec), -55.0));
        }
        assert_eq!(monitor.status(t0 + Duration::from_secs(10)), None);
        assert_eq!(
            monitor.status(t0 + Duration::from_secs(11)),
            Some(CaptureStatus::QuietAudio)
        );
        assert_eq!(
            format_capture_status(CaptureStatus::QuietAudio, "Headphones"),
            "Audio on Headphones is quiet"
        );

        // New caption text clears the temporary status immediately.
        monitor.on_caption_progress(t0 + Duration::from_secs(12));
        assert_eq!(monitor.status(t0 + Duration::from_secs(12)), None);

        // Loud audio (-20 dBFS) for 10 s without new captions -> Hearing audio, waiting for captions.
        for sec in 13..=23 {
            assert!(monitor.on_audio(t0 + Duration::from_secs(sec), -20.0));
        }
        assert_eq!(monitor.status(t0 + Duration::from_secs(22)), None);
        assert_eq!(
            monitor.status(t0 + Duration::from_secs(23)),
            Some(CaptureStatus::WaitingForCaptions)
        );
        assert_eq!(
            format_capture_status(CaptureStatus::WaitingForCaptions, "Headphones"),
            "Hearing audio, waiting for captions"
        );

        // A 5 s silence gap switches back to WaitingForAudio and resets the 10 s loud clock on resume.
        assert_eq!(
            monitor.status(t0 + Duration::from_secs(28)),
            Some(CaptureStatus::WaitingForAudio)
        );
        for sec in 29..=38 {
            assert!(monitor.on_audio(t0 + Duration::from_secs(sec), -20.0));
        }
        assert_eq!(monitor.status(t0 + Duration::from_secs(38)), None);
        assert!(monitor.on_audio(t0 + Duration::from_secs(39), -20.0));
        assert_eq!(
            monitor.status(t0 + Duration::from_secs(39)),
            Some(CaptureStatus::WaitingForCaptions)
        );
    }

    #[test]
    fn speech_with_pauses_counts_as_one_stretch_and_working_captions_hide_status() {
        let t0 = Instant::now();
        let mut monitor = CaptureMonitor::new(t0, t0);
        let at = |ms: u64| t0 + Duration::from_millis(ms);

        // Words at -20 dBFS with quieter gaps and a 1 s pause of digital silence: the pauses don't
        // restart the stretch, so 10 s without captions shows "waiting for captions".
        for step in 0..=120_u64 {
            let ms = step * 100;
            let raw = match step {
                40..=49 => f32::NEG_INFINITY,
                _ if step % 4 == 0 => -20.0,
                _ => -65.0,
            };
            monitor.on_audio(at(ms), raw);
        }
        assert_eq!(monitor.status(at(9_900)), None);
        assert_eq!(
            monitor.status(at(10_000)),
            Some(CaptureStatus::WaitingForCaptions)
        );

        // The same audio with captions arriving every 8 s keeps the overlay free of status lines.
        let mut captioned = CaptureMonitor::new(t0, t0);
        for step in 0..=300_u64 {
            let ms = step * 100;
            captioned.on_audio(at(ms), if step % 4 == 0 { -45.0 } else { -65.0 });
            if ms % 8_000 == 0 {
                captioned.on_caption_progress(at(ms));
            }
            assert_eq!(captioned.status(at(ms)), None, "at {ms} ms");
        }
    }

    fn device_error(kind: cpal::ErrorKind, message: &'static str) -> audio::Error {
        audio::Error::Device {
            kind: audio::Source::SystemAudio,
            source: cpal::Error::with_message(kind, message),
        }
    }

    #[test]
    fn default_follow_reopens_on_route_change_and_ignores_stale_generations() {
        let mut tracker = DeviceTracker::connected(String::new(), "Speakers".into(), 1);
        assert!(!tracker.is_pinned());
        assert!(tracker.accepts_audio(1));

        let invalidated = device_error(cpal::ErrorKind::StreamInvalidated, "route changed");
        let busy = device_error(cpal::ErrorKind::DeviceBusy, "device busy");

        // Route change invalidates gen 1 -> reopen default on gen 2 without pausing on error.
        assert_eq!(
            tracker.on_failure(1, &invalidated),
            FailurePlan::Reopen {
                generation: 2,
                pause_on_error: false,
            }
        );
        tracker.on_reopen_ok("Headphones".into());
        assert_eq!(tracker.device_name, "Headphones");
        assert!(!tracker.is_paused());
        assert!(!tracker.accepts_audio(1));
        assert!(tracker.accepts_audio(2));

        // A late error from gen 1 cannot disturb gen 2.
        assert_eq!(tracker.on_failure(1, &busy), FailurePlan::Ignore);
        assert!(!tracker.is_paused());

        // A non-invalidated fatal error on Follow system default stops with error.
        assert_eq!(tracker.on_failure(2, &busy), FailurePlan::StopWithError);
    }

    #[test]
    fn pinned_device_loss_at_startup_during_playback_retry_and_live_switch() {
        let missing = audio::Error::NoOutputDevice;
        let invalidated = device_error(cpal::ErrorKind::StreamInvalidated, "unplugged");
        let removed = device_error(cpal::ErrorKind::DeviceNotAvailable, "removed");
        let busy = device_error(cpal::ErrorKind::DeviceBusy, "exclusive mode");
        let bad_format = audio::Error::Format {
            kind: audio::Source::SystemAudio,
            format: cpal::SampleFormat::U8,
        };

        // Missing at startup: paused as disconnected, names the missing device, rejects audio.
        let mut startup_missing = DeviceTracker::paused(
            "dev-1".into(),
            "Headphones",
            1,
            DeviceIssue::from_error(&missing),
        );
        assert!(startup_missing.is_pinned());
        assert!(startup_missing.is_paused());
        assert_eq!(
            startup_missing.banner_message().as_deref(),
            Some("Headphones disconnected")
        );
        assert!(!startup_missing.accepts_audio(1));

        // Retry after plugging back in bumps generation and resumes on success.
        let retry_gen = startup_missing.begin_switch("dev-1".into(), "Headphones");
        assert_eq!(retry_gen, 2);
        startup_missing.on_reopen_ok("Headphones".into());
        assert!(!startup_missing.is_paused());
        assert_eq!(startup_missing.banner_message(), None);
        assert!(startup_missing.accepts_audio(2));

        // Unplugging during playback (StreamInvalidated): attempts reopening the pinned device
        // with `pause_on_error = true`, and pauses as disconnected when the device is gone.
        assert_eq!(
            startup_missing.on_failure(2, &invalidated),
            FailurePlan::Reopen {
                generation: 3,
                pause_on_error: true,
            }
        );
        assert!(startup_missing.on_open_err(&missing));
        assert_eq!(
            startup_missing.banner_message().as_deref(),
            Some("Headphones disconnected")
        );
        assert!(!startup_missing.accepts_audio(3));

        // Non-invalidated device removal on a pinned device also reports disconnected.
        let mut mid_play = DeviceTracker::connected("dev-1".into(), "Headphones".into(), 1);
        assert_eq!(
            mid_play.on_failure(1, &removed),
            FailurePlan::PauseWithIssue
        );
        assert_eq!(
            mid_play.banner_message().as_deref(),
            Some("Headphones disconnected")
        );
        assert_eq!(mid_play.on_failure(1, &removed), FailurePlan::Ignore);

        // Deliberate switch while captioning bumps generation so late events or stale async opens
        // from an older generation cannot affect the new one.
        let switch_gen = mid_play.begin_switch("dev-2".into(), "USB DAC");
        assert!(switch_gen > 2);
        assert!(!mid_play.accepts_open(1));
        assert!(!mid_play.accepts_open(2));
        assert!(mid_play.accepts_open(switch_gen));
        assert_eq!(mid_play.on_failure(1, &removed), FailurePlan::Ignore);
        assert_eq!(mid_play.on_failure(2, &invalidated), FailurePlan::Ignore);
        mid_play.on_reopen_ok("USB DAC".into());
        assert!(!mid_play.is_paused());
        assert_eq!(mid_play.device_name, "USB DAC");
        assert!(mid_play.accepts_audio(switch_gen));

        // Present pinned device whose stream fails to open (busy / unsupported format): keeps the
        // pin, surfaces the real capture error instead of "disconnected", and allows Retry.
        let startup_busy = DeviceTracker::paused(
            "dev-busy".into(),
            "Studio Monitor",
            1,
            DeviceIssue::from_error(&busy),
        );
        assert!(startup_busy.is_pinned());
        assert!(startup_busy.is_paused());
        let busy_banner = startup_busy.banner_message().expect("capture error banner");
        assert!(busy_banner.starts_with("Studio Monitor: "), "{busy_banner}");
        assert!(busy_banner.contains("exclusive mode"), "{busy_banner}");
        assert!(!busy_banner.contains("disconnected"), "{busy_banner}");

        let _ = mid_play.begin_switch("dev-bad-fmt".into(), "Studio Monitor");
        assert!(mid_play.on_open_err(&bad_format));
        let fmt_banner = mid_play.banner_message().expect("format error banner");
        assert!(fmt_banner.starts_with("Studio Monitor: "), "{fmt_banner}");
        assert!(fmt_banner.contains("sample format"), "{fmt_banner}");
        assert!(!fmt_banner.contains("disconnected"), "{fmt_banner}");
        // Retry after the issue resolves clears the error and resumes capture.
        let recovered_gen = mid_play.begin_switch("dev-bad-fmt".into(), "Studio Monitor");
        assert!(mid_play.accepts_open(recovered_gen));
        mid_play.on_reopen_ok("Studio Monitor".into());
        assert!(!mid_play.is_paused());
        assert!(mid_play.accepts_audio(recovered_gen));

        // Switching to default that fails is fatal (`on_open_err` returns false).
        let _ = mid_play.begin_switch(String::new(), "");
        assert!(!mid_play.on_open_err(&missing));
    }

    #[test]
    fn loopback_open_gate_always_orders_open_before_early_or_late_failure() {
        use std::cell::RefCell;

        use super::LoopbackOpenGate;

        // Early failure before open finishes is held and emitted right after Ok(open).
        let early_gate = LoopbackOpenGate::new();
        let order = RefCell::new(Vec::new());
        early_gate.emit_failure(audio::Error::NoOutputDevice, |_| {
            order.borrow_mut().push("unexpected-early");
        });
        assert!(order.borrow().is_empty());
        early_gate.emit_opened(
            Ok(()),
            |_| order.borrow_mut().push("opened"),
            |_| order.borrow_mut().push("failed-after-open"),
        );
        assert_eq!(*order.borrow(), vec!["opened", "failed-after-open"]);

        // Early failure when open itself fails is suppressed (only Err(open) is emitted).
        let failed_open_gate = LoopbackOpenGate::new();
        let order = RefCell::new(Vec::new());
        failed_open_gate.emit_failure(audio::Error::NoOutputDevice, |_| {
            order.borrow_mut().push("unexpected-early");
        });
        failed_open_gate.emit_opened::<()>(
            Err(audio::Error::NoOutputDevice),
            |_| order.borrow_mut().push("open-err"),
            |_| order.borrow_mut().push("redundant-failed"),
        );
        assert_eq!(*order.borrow(), vec!["open-err"]);

        // Late failure after open finishes is emitted immediately.
        let late_gate = LoopbackOpenGate::new();
        let order = RefCell::new(Vec::new());
        late_gate.emit_opened(
            Ok(()),
            |_| order.borrow_mut().push("opened"),
            |_| order.borrow_mut().push("unexpected-early"),
        );
        late_gate.emit_failure(audio::Error::NoOutputDevice, |_| {
            order.borrow_mut().push("late-failed");
        });
        assert_eq!(*order.borrow(), vec!["opened", "late-failed"]);
    }

    #[test]
    fn pending_captions_start_detects_output_mode_and_key_changes() {
        use super::PendingCaptionsStart;
        use crate::keys::ApiKey;
        use crate::provider::{self, CaptionMode, CaptionRequest};

        let mut config = Config {
            key: Some(ApiKey::new("key-1".into())),
            captions_output_device: "speakers".into(),
            ..Config::default()
        };
        let pending = PendingCaptionsStart {
            id: 1,
            provider: provider::ALL[0],
            request: CaptionRequest {
                key: ApiKey::new("key-1".into()),
                mode: CaptionMode::Transcribe {
                    languages: Vec::new(),
                    vocabulary: Vec::new(),
                },
            },
            active_config: ActiveCaptionConfig::from_config(&config),
            carry: None,
            output_device_id: "speakers".into(),
            saved_device_name: "Speakers".into(),
        };
        assert!(pending.matches_config(&config));

        // Changing output device while open is pending invalidates the pending start.
        config.captions_output_device = "headphones".into();
        assert!(!pending.matches_config(&config));

        // Restoring output device but changing mode invalidates it.
        config.captions_output_device = "speakers".into();
        config.captions_translate_to = Some("es".into());
        assert!(!pending.matches_config(&config));

        // Restoring mode but replacing key invalidates it.
        config.captions_translate_to = None;
        config.key = Some(ApiKey::new("key-2".into()));
        assert!(!pending.matches_config(&config));
    }

    #[test]
    fn pinned_device_stream_invalidation_keeps_capture_error_when_endpoint_remains() {
        let mut tracker = DeviceTracker::connected("dev-inv".into(), "Studio Monitor".into(), 1);
        let resources_invalidated = device_error(
            cpal::ErrorKind::StreamInvalidated,
            "audio resources invalidated",
        );

        // Stream invalidation still triggers a reopen attempt.
        assert_eq!(
            tracker.on_failure(1, &resources_invalidated),
            FailurePlan::Reopen {
                generation: 2,
                pause_on_error: true,
            }
        );
        // When reopening also fails with StreamInvalidated (connected endpoint), keep the pin and
        // surface the real error rather than misreporting "disconnected".
        assert!(tracker.on_open_err(&resources_invalidated));
        let banner = tracker.banner_message().expect("invalidated reopen banner");
        assert!(banner.starts_with("Studio Monitor: "), "{banner}");
        assert!(banner.contains("audio resources invalidated"), "{banner}");
        assert!(!banner.contains("disconnected"), "{banner}");
    }

    #[test]
    fn begin_switch_while_paused_clears_issue_and_updates_device_label() {
        // Switching while paused back to default output ("") clears the stale issue immediately
        // and resets device_name to "system audio" instead of keeping the old pinned label.
        let mut to_default =
            DeviceTracker::paused("dev-1".into(), "Headphones", 1, DeviceIssue::Disconnected);
        assert!(to_default.is_paused());
        assert!(to_default.banner_message().is_some());

        let next_gen = to_default.begin_switch(String::new(), "");
        assert_eq!(next_gen, 2);
        assert!(!to_default.is_pinned());
        assert!(!to_default.is_paused());
        assert_eq!(to_default.banner_message(), None);
        assert_eq!(to_default.device_name, "system audio");
        assert!(!to_default.accepts_open(1));
        assert!(to_default.accepts_open(2));

        // Switching while paused to a different pinned device clears the stale issue immediately
        // and adopts the new device's label.
        let mut to_pinned = DeviceTracker::paused(
            "dev-1".into(),
            "Headphones",
            1,
            DeviceIssue::CaptureError("device busy".into()),
        );
        assert!(to_pinned.is_paused());
        assert!(to_pinned.banner_message().is_some());

        let pinned_gen = to_pinned.begin_switch("dev-2".into(), "USB DAC");
        assert_eq!(pinned_gen, 2);
        assert!(to_pinned.is_pinned());
        assert!(!to_pinned.is_paused());
        assert_eq!(to_pinned.banner_message(), None);
        assert_eq!(to_pinned.device_name, "USB DAC");
        assert!(!to_pinned.accepts_open(1));
        assert!(to_pinned.accepts_open(2));

        // Empty saved_name for a pinned device falls back to "Selected output device".
        let unnamed_gen = to_pinned.begin_switch("dev-3".into(), "  ");
        assert_eq!(unnamed_gen, 3);
        assert_eq!(to_pinned.device_name, "Selected output device");
        assert!(!to_pinned.is_paused());
    }

    #[test]
    fn initial_warning_state_preserves_stopping_notice_on_restart() {
        use super::initial_warning_state;

        assert_eq!(
            initial_warning_state(
                false,
                Duration::from_secs(29 * 60 + 30),
                CaptionsMaxDuration::Minutes30
            ),
            (false, None)
        );
        assert_eq!(
            initial_warning_state(
                true,
                Duration::from_mins(28),
                CaptionsMaxDuration::Minutes30
            ),
            (false, None)
        );
        assert_eq!(
            initial_warning_state(
                true,
                Duration::from_mins(29),
                CaptionsMaxDuration::Minutes30
            ),
            (true, Some(WARNING_NOTICE.to_owned()))
        );
        assert_eq!(
            initial_warning_state(
                true,
                Duration::from_secs(30 * 60 + 5),
                CaptionsMaxDuration::Minutes30
            ),
            (true, Some(WARNING_NOTICE.to_owned()))
        );
    }
}
