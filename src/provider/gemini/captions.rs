use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

use super::ws::{
    self, ActivityKind, ServerMessage, Socket, connect_socket, receive, send, send_audio,
};
use super::{LIVE_MODEL, SETUP_TIMEOUT, elapsed_ms};
use crate::audio;
use crate::provider::{CaptionAudio, CaptionMode, CaptionRequest, CaptionUpdate, Error};

const CAPTION_ROLLOVER: Duration = Duration::from_mins(9);
const CAPTION_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const ROLLOVER_MAX_WAIT: Duration = Duration::from_secs(30);
const ROLLOVER_DRAIN_RESERVE: Duration = Duration::from_secs(2);
const TRANSLATE_SILENCE_BOUNDARY: Duration = Duration::from_millis(700);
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
}

enum SocketExit {
    AudioClosed,
    Rollover,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MessageBoundary {
    None,
    GenerationEnd,
    TurnEnd,
}

enum StreamMode {
    Transcribe { heard_interim: bool },
    Translate { turn_boundary: bool },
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
    speech: audio::SpeechDetector,
    last_audible: tokio::time::Instant,
    last_emitted: (String, String),
}

impl CaptionState {
    fn new(mode: &CaptionMode) -> Self {
        let mode = match mode {
            CaptionMode::Transcribe { .. } => StreamMode::Transcribe {
                heard_interim: false,
            },
            CaptionMode::Translate { .. } => StreamMode::Translate {
                turn_boundary: false,
            },
        };
        Self {
            mode,
            socket_final: String::new(),
            interim: String::new(),
            speech: audio::SpeechDetector::default(),
            last_audible: tokio::time::Instant::now(),
            last_emitted: (String::new(), String::new()),
        }
    }

    fn is_translate(&self) -> bool {
        matches!(self.mode, StreamMode::Translate { .. })
    }

    fn observe_audio(&mut self, chunk: &CaptionAudio) {
        self.speech.push(&chunk.pcm);
        if chunk.audible {
            self.last_audible = tokio::time::Instant::now();
        }
    }

    fn apply(
        &mut self,
        message: ServerMessage,
        metrics: &mut DeliveryStats,
        on_update: &impl Fn(CaptionUpdate),
    ) -> MessageBoundary {
        metrics.rx_messages += 1;
        if message.voice_activity.is_some() {
            metrics.vad_events += 1;
        }
        let mut boundary = MessageBoundary::None;
        match &mut self.mode {
            StreamMode::Transcribe { heard_interim } => {
                if let Some(content) = message.server_content {
                    if let Some(interim) = content.interim_input_transcription {
                        let trimmed = interim.text.trim();
                        if !trimmed.is_empty() {
                            *heard_interim = true;
                            metrics.interim_events += 1;
                        }
                        trimmed.clone_into(&mut self.interim);
                    }
                    if let Some(segment) = content.input_transcription {
                        if *heard_interim || self.speech.detected() {
                            if !segment.text.trim().is_empty() {
                                metrics.final_events += 1;
                                self.socket_final = segment.text;
                                self.interim.clear();
                            }
                        } else if !segment.text.trim().is_empty() {
                            metrics.discarded_finals += 1;
                            tracing::debug!(
                                had_interim = false,
                                heard_speech = false,
                                dropped_chars = segment.text.len(),
                                "dropped Gemini live captions SMART silence reply"
                            );
                        }
                    }
                }
                if message
                    .voice_activity
                    .is_some_and(|activity| activity.kind == ActivityKind::ActivityEnd)
                {
                    self.interim.clear();
                    boundary = MessageBoundary::TurnEnd;
                }
            }
            StreamMode::Translate { turn_boundary }
                if let Some(content) = message.server_content =>
            {
                if let Some(output) = content.output_transcription
                    && !output.text.is_empty()
                {
                    if !output.text.trim().is_empty() {
                        metrics.translation_events += 1;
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
        if !self.interim.is_empty() {
            append_boundary(&mut self.socket_final, &self.interim);
            self.interim.clear();
            self.emit_text(on_update);
        }
    }

    fn archive_socket(&mut self, on_update: &impl Fn(CaptionUpdate)) {
        if !self.interim.is_empty() {
            append_boundary(&mut self.socket_final, &self.interim);
            self.interim.clear();
        }
        let finished = self.socket_final.trim().to_owned();
        self.socket_final.clear();
        self.last_emitted.0.clear();
        self.last_emitted.1.clear();
        // `speech` carries over: it's the same system audio, and a fresh connection that starts
        // mid-sentence has no quiet moment of its own to measure speech against.
        match &mut self.mode {
            StreamMode::Transcribe { heard_interim } => *heard_interim = false,
            StreamMode::Translate { turn_boundary } => *turn_boundary = false,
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

    fn push(&mut self, chunk: CaptionAudio, on_update: &impl Fn(CaptionUpdate)) {
        if self.chunks.len() >= RECONNECT_BUFFER_MAX_CHUNKS {
            self.chunks.pop_front();
            if !self.overflowed {
                self.overflowed = true;
                self.notice_active = true;
                on_update(CaptionUpdate::Notice(Some(
                    "Reconnecting — some audio skipped".into(),
                )));
            }
        }
        self.chunks.push_back(chunk);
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
            Err((err, made_progress)) => {
                state.archive_socket(on_update);
                if matches!(err, Error::Idle) {
                    // Gemini ends a session that hears nothing for two minutes, and silence is
                    // normal in a meeting: wait for sound, then reconnect without a notice.
                    if audio_closed || !wait_for_sound(&mut audio, &mut pending, on_update).await {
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

/// Waits for the next chunk of sound and queues it. Returns `false` if captions stopped first.
async fn wait_for_sound(
    audio: &mut UnboundedReceiver<CaptionAudio>,
    pending: &mut PendingAudio,
    on_update: &impl Fn(CaptionUpdate),
) -> bool {
    loop {
        match audio.recv().await {
            Some(chunk) if chunk.pcm.is_empty() => {}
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

    while let Some(chunk) = pending.chunks.front() {
        if !chunk.pcm.is_empty() {
            state.observe_audio(chunk);
            if let Err(err) = send_audio(&mut socket, &chunk.pcm, "captions_stream").await {
                return Err(fail(err, made_progress));
            }
            metrics.ws_bytes_sent += chunk.pcm.len();
        }
        pending.chunks.pop_front();
    }

    let exit_reason = if *audio_closed {
        SocketExit::AudioClosed
    } else {
        stream_until_boundary(
            &mut socket,
            state,
            audio,
            audio_closed,
            &mut made_progress,
            timings.rollover,
            metrics,
            on_update,
        )
        .await
        .map_err(|err| fail(err, made_progress))?
    };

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
    if *audio_closed {
        state.commit_interim(on_update);
        Ok(SocketExit::AudioClosed)
    } else {
        Ok(exit_reason)
    }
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
    made_progress: &mut bool,
    rollover: Duration,
    metrics: &mut DeliveryStats,
    on_update: &impl Fn(CaptionUpdate),
) -> Result<SocketExit, Error> {
    let rollover_at = tokio::time::Instant::now() + rollover;
    let mut rollover_deadline: Option<tokio::time::Instant> = None;
    let is_translate = state.is_translate();

    loop {
        let hard_deadline = rollover_deadline.unwrap_or(rollover_at);
        let silence_deadline = state.last_audible + TRANSLATE_SILENCE_BOUNDARY;
        tokio::select! {
            chunk = audio.recv() => match chunk {
                Some(chunk) if !chunk.pcm.is_empty() => {
                    state.observe_audio(&chunk);
                    send_audio(socket, &chunk.pcm, "captions_stream").await?;
                    metrics.ws_bytes_sent += chunk.pcm.len();
                }
                Some(_) => {}
                None => {
                    *audio_closed = true;
                    return Ok(SocketExit::AudioClosed);
                }
            },
            message = receive(socket, "captions_stream") => {
                let message = message?;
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
                    rollover_deadline = Some(rollover_deadline.map_or(capped, |d| d.min(capped)));
                    tracing::debug!(
                        time_left_ms = u64::try_from(time_left.as_millis()).unwrap_or(u64::MAX),
                        "Gemini GoAway received; armed live captions rollover"
                    );
                }
                let boundary = state.apply(message, metrics, on_update);
                if let Some(deadline) = rollover_deadline
                    && (boundary != MessageBoundary::None
                        || tokio::time::Instant::now() >= deadline)
                {
                    return Ok(SocketExit::Rollover);
                }
            }
            () = tokio::time::sleep_until(rollover_at), if rollover_deadline.is_none() => {
                rollover_deadline = Some(tokio::time::Instant::now() + ROLLOVER_MAX_WAIT);
                tracing::debug!("Gemini live captions rollover timer reached");
            }
            () = tokio::time::sleep_until(hard_deadline), if rollover_deadline.is_some() => {
                return Ok(SocketExit::Rollover);
            }
            () = tokio::time::sleep_until(silence_deadline), if is_translate && rollover_deadline.is_some() => {
                return Ok(SocketExit::Rollover);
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
    let deadline = tokio::time::Instant::now() + drain_timeout;
    loop {
        tokio::select! {
            chunk = audio.recv(), if !*audio_closed => match chunk {
                Some(chunk) if !chunk.pcm.is_empty() => pending.push(chunk, on_update),
                Some(_) => {}
                None => *audio_closed = true,
            },
            message = receive(socket, "captions_drain") => match message {
                Ok(message) => {
                    if state.apply(message, metrics, on_update) == MessageBoundary::TurnEnd {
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
}
