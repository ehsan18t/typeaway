//! Microphone capture as 16 kHz mono 16-bit PCM, the format the Gemini Live API expects.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Indexing, Resampler as _};
use tokio::sync::mpsc::UnboundedSender;

const SAMPLE_RATE: usize = 16_000;

/// 16-bit mono at [`SAMPLE_RATE`].
pub const BYTES_PER_SECOND: usize = SAMPLE_RATE * 2;
/// Bytes in 100 ms of audio, the chunk size Gemini recommends.
pub const CHUNK_BYTES: usize = BYTES_PER_SECOND / 10;

/// Little-endian PCM bytes, about 100 ms of audio.
pub type Chunk = Vec<u8>;

/// One chunk of system audio paired with its level before leveling.
#[derive(Debug, Clone)]
pub struct LoopbackChunk {
    pub pcm: Chunk,
    /// Pre-gain mono RMS in dBFS. Digital silence and inserted padding read far below -80 dBFS
    /// (`-inf`, or resampler float noise).
    pub raw_dbfs: f32,
}

/// Trailing zero-PCM ticks (~1.5 s at 100 ms each) fed through the resampler when system audio
/// loopback pauses on silence so server-side VAD commits the final utterance.
const LOOPBACK_PAD_CHUNKS: usize = 15;
const LOOPBACK_PAD_TICK: Duration = Duration::from_millis(100);

// System-audio leveler starting values (applied to 16 kHz mono float before i16), pending
// calibration against recorded fixtures.
const LEVELER_TARGET_DBFS: f32 = -20.0;
const LEVELER_MIN_GAIN_DB: f32 = -12.0;
const LEVELER_MAX_GAIN_DB: f32 = 30.0;
/// Quietest pre-gain level the leveler can still raise all the way to its target.
pub const LEVELER_FULL_RANGE_DBFS: f32 = LEVELER_TARGET_DBFS - LEVELER_MAX_GAIN_DB;
const LEVELER_GATE_DBFS: f32 = -60.0;
const LEVELER_ATTACK_SECS: f32 = 0.1;
const LEVELER_RELEASE_SECS: f32 = 1.5;
/// How fast applied gain falls back to unity below the gate. Reopening is immediate (ramped over
/// one block) so the first words after a pause aren't left quiet.
const LEVELER_GATE_CLOSE_SECS: f32 = 0.2;
const LEVELER_CEILING: f32 = 0.9;
const LEVELER_WINDOW_SAMPLES: usize = CHUNK_BYTES / 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Microphone,
    SystemAudio,
}

impl Source {
    fn label(self) -> &'static str {
        match self {
            Self::Microphone => "microphone",
            Self::SystemAudio => "system audio",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("microphone not found; pick one in Settings")]
    NoDevice,
    #[error("system audio unavailable; check your output device")]
    NoOutputDevice,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    #[error("live captions on Linux require PipeWire; start PipeWire and try again")]
    PipeWireUnavailable,
    #[error("{} unavailable: {source}", kind.label())]
    Device {
        kind: Source,
        #[source]
        source: cpal::Error,
    },
    #[error("{} sample format {format} isn't supported", kind.label())]
    Format { kind: Source, format: SampleFormat },
    #[error("can't convert the {}'s sample rate: {source}", kind.label())]
    Resampler {
        kind: Source,
        #[source]
        source: rubato::ResamplerConstructionError,
    },
}

impl Error {
    pub fn is_stream_invalidated(&self) -> bool {
        matches!(
            self,
            Self::Device { source, .. } if source.kind() == cpal::ErrorKind::StreamInvalidated
        )
    }

    /// Whether the output device is missing or was removed, rather than present but failing to
    /// open or invalidated in place (e.g. busy, unsupported config/format, or resource
    /// invalidation).
    pub fn is_device_missing(&self) -> bool {
        matches!(self, Self::NoOutputDevice)
            || matches!(
                self,
                Self::Device { source, .. } if source.kind() == cpal::ErrorKind::DeviceNotAvailable
            )
    }
}

/// Input devices as `(id, name)` pairs, for the settings picker.
pub fn microphones() -> Result<Vec<(String, String)>, Error> {
    Ok(host::microphone_host()?
        .input_devices()
        .map_err(|source| Error::Device {
            kind: Source::Microphone,
            source,
        })?
        .filter_map(|device| {
            let id = device.id().ok()?.to_string();
            Some((id, device.description().ok()?.name().to_owned()))
        })
        .collect())
}

/// Output playback devices as `(id, name)` pairs, for the captions audio picker.
pub fn output_devices() -> Result<Vec<(String, String)>, Error> {
    host::output_devices()
}

/// Maps a level in dBFS onto the 0..=1 UI meter range (`<= -50 dBFS` is 0, `0 dBFS` is 1).
pub fn dbfs_to_level(dbfs: f32) -> f32 {
    if dbfs.is_nan() {
        return 0.;
    }
    ((dbfs + 50.) / 50.).clamp(0., 1.)
}

/// How loud a chunk of PCM is, from 0 (silence, or below -50 dBFS) to 1 (full scale).
pub fn level(chunk: &[u8]) -> f32 {
    let samples = chunk.as_chunks::<2>().0;
    if samples.is_empty() {
        return 0.;
    }
    #[allow(
        clippy::cast_precision_loss,
        reason = "a chunk holds about 1,600 samples"
    )]
    let power = samples
        .iter()
        .map(|&pair| f32::from(i16::from_le_bytes(pair)) / f32::from(i16::MAX))
        .map(|s| s * s)
        .sum::<f32>()
        / samples.len() as f32;
    let db = 10. * power.max(1e-10).log10();
    dbfs_to_level(db)
}

// Levels are counted in steps of 0.01 (`level` × 100).
/// Never speech below level 0.08, about -46 dBFS, however quiet the room.
const SPEECH_LEVEL_STEP: usize = 8;
/// Speech must stand 0.10 (about 5 dB) above the recording's background level. A fan's steady
/// noise sets that floor, so it never counts as speech on its own, while a quiet laptop mic's
/// voice (0.10-0.30 over a room below 0.01) still does.
const SPEECH_ABOVE_FLOOR_STEPS: usize = 10;
/// About 200 ms of speech, long enough to ignore key clicks and accidental taps.
const MIN_SPEECH_WINDOWS: u32 = 2;

/// Tracks whether streamed 16 kHz mono PCM holds speech, judged against its own background noise.
pub struct SpeechDetector {
    /// How many 100 ms windows fell at each level, in steps of 0.01, so memory and work per chunk
    /// stay fixed however long the stream runs.
    counts: [u32; 101],
    /// Once found, speech stays found: speech already heard doesn't stop counting.
    found: bool,
}

impl Default for SpeechDetector {
    fn default() -> Self {
        Self {
            counts: [0; 101],
            found: false,
        }
    }
}

impl SpeechDetector {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "levels are 0..=1, so steps are 0..=100"
    )]
    pub fn push(&mut self, chunk: &[u8]) {
        if self.found {
            return;
        }
        // Inspect in 100 ms windows so a short remark inside a larger chunk isn't averaged out.
        for window in chunk.chunks(CHUNK_BYTES) {
            self.counts[(level(window) * 100.) as usize] += 1;
        }
        // The background is the quietest tenth of the windows, never the single quietest one: a
        // Bluetooth or noise-suppression dropout to near silence would otherwise make a fan look
        // like speech.
        let total: u32 = self.counts.iter().sum();
        let rank = total / 10 + 1;
        let mut seen = 0;
        let floor_step = self
            .counts
            .iter()
            .position(|&count| {
                seen += count;
                seen >= rank
            })
            .unwrap_or(0);
        let first = (floor_step + SPEECH_ABOVE_FLOOR_STEPS)
            .max(SPEECH_LEVEL_STEP)
            .min(self.counts.len());
        self.found = self.counts[first..].iter().sum::<u32>() >= MIN_SPEECH_WINDOWS;
    }

    pub fn detected(&self) -> bool {
        self.found
    }
}

/// Returns whether a 16 kHz mono PCM recording contains speech rather than silence or a brief tap.
pub fn has_speech(pcm: &[u8]) -> bool {
    let mut detector = SpeechDetector::default();
    detector.push(pcm);
    detector.detected()
}

/// Records until dropped. Dropping it stops the stream and flushes remaining audio before closing
/// the chunk channel.
pub struct Recorder {
    stream: Option<Stream>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // Drop the stream first so its callbacks release the raw-sample channel and unblock the
        // converter thread to flush and exit.
        drop(self.stream.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Recorder {
    /// `microphone` is an id from [`microphones`], or empty for the system default.
    /// Stream errors are delivered to `on_error` off the real-time audio callback.
    pub fn start_with_error(
        job_id: u64,
        microphone: &str,
        chunks: UnboundedSender<Chunk>,
        on_error: impl FnOnce(Error) + Send + 'static,
    ) -> Result<Self, Error> {
        let host = host::microphone_host()?;
        let device = if microphone.is_empty() {
            host.default_input_device()
        } else {
            microphone
                .parse()
                .ok()
                .and_then(|id| host.device_by_id(&id))
        }
        .ok_or(Error::NoDevice)?;
        let supported = device
            .default_input_config()
            .map_err(|source| Error::Device {
                kind: Source::Microphone,
                source,
            })?;
        Self::start_device(
            job_id,
            Source::Microphone,
            &device,
            &supported,
            "audio-convert",
            None,
            ChunkSink::Mic {
                tx: chunks,
                pcm_pending: Vec::with_capacity(CHUNK_BYTES * 2),
            },
            on_error,
        )
    }

    /// Captures an output playback device via loopback (WASAPI loopback on Windows, `PipeWire` sink
    /// monitor on Linux). `output_device` is a CPAL id from [`output_devices`], or empty for the
    /// system default. Returns the active recorder and the human-readable name of the opened device.
    pub fn start_loopback_with_error(
        job_id: u64,
        output_device: &str,
        chunks: UnboundedSender<LoopbackChunk>,
        on_error: impl FnOnce(Error) + Send + 'static,
    ) -> Result<(Self, String), Error> {
        let (device, supported, device_name) = host::open_loopback_device(output_device)?;
        let pad_samples =
            (supported.sample_rate() as usize / 10) * usize::from(supported.channels());
        let recorder = Self::start_device(
            job_id,
            Source::SystemAudio,
            &device,
            &supported,
            "audio-loopback",
            Some(LoopbackPad {
                chunk_samples: pad_samples,
                max_chunks: LOOPBACK_PAD_CHUNKS,
                tick: LOOPBACK_PAD_TICK,
            }),
            ChunkSink::Loopback {
                tx: chunks,
                device_name: device_name.clone(),
                stats: LoopbackStats::default(),
                float_pending: Vec::with_capacity(LEVELER_WINDOW_SAMPLES * 2),
                leveler: Some(Leveler::new()),
            },
            on_error,
        )?;
        Ok((recorder, device_name))
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal shared constructor for mic and loopback"
    )]
    fn start_device(
        job_id: u64,
        kind: Source,
        device: &cpal::Device,
        supported: &cpal::SupportedStreamConfig,
        thread_name: &str,
        pad: Option<LoopbackPad>,
        sink: ChunkSink,
        on_error: impl FnOnce(Error) + Send + 'static,
    ) -> Result<Self, Error> {
        let rate = supported.sample_rate() as usize;
        let converter = Converter::new(job_id, rate, supported.channels(), sink)
            .map_err(|source| Error::Resampler { kind, source })?;

        let (raw_tx, raw_rx) = mpsc::channel();
        let config = supported.config();
        let stream = match supported.sample_format() {
            SampleFormat::I8 => build::<i8>(device, config, raw_tx),
            SampleFormat::I16 => build::<i16>(device, config, raw_tx),
            SampleFormat::I24 => build::<cpal::I24>(device, config, raw_tx),
            SampleFormat::I32 => build::<i32>(device, config, raw_tx),
            SampleFormat::I64 => build::<i64>(device, config, raw_tx),
            SampleFormat::U8 => build::<u8>(device, config, raw_tx),
            SampleFormat::U16 => build::<u16>(device, config, raw_tx),
            SampleFormat::U24 => build::<cpal::U24>(device, config, raw_tx),
            SampleFormat::U32 => build::<u32>(device, config, raw_tx),
            SampleFormat::U64 => build::<u64>(device, config, raw_tx),
            SampleFormat::F32 => build::<f32>(device, config, raw_tx),
            SampleFormat::F64 => build::<f64>(device, config, raw_tx),
            format => return Err(Error::Format { kind, format }),
        }
        .map_err(|source| Error::Device { kind, source })?;

        let worker = thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || run_converter(&raw_rx, converter, kind, pad, on_error))
            .expect("spawn audio converter thread");
        if let Err(source) = stream.play() {
            drop(stream);
            let _ = worker.join();
            return Err(Error::Device { kind, source });
        }
        tracing::debug!(
            job_id,
            source = kind.label(),
            sample_rate = rate,
            channels = supported.channels(),
            format = ?supported.sample_format(),
            resampled = rate != SAMPLE_RATE,
            "audio capture started"
        );
        Ok(Self {
            stream: Some(stream),
            worker: Some(worker),
        })
    }
}

#[derive(Clone, Copy)]
struct LoopbackPad {
    chunk_samples: usize,
    max_chunks: usize,
    tick: Duration,
}

enum RawEvent {
    Samples(Vec<f32>),
    Error(cpal::Error),
}

fn build<T>(
    device: &cpal::Device,
    config: StreamConfig,
    raw_tx: mpsc::Sender<RawEvent>,
) -> Result<Stream, cpal::Error>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let err_tx = raw_tx.clone();
    device.build_input_stream(
        config,
        move |data: &[T], _: &_| {
            if !data.is_empty() {
                let samples = data.iter().map(|&s| s.to_sample::<f32>()).collect();
                let _ = raw_tx.send(RawEvent::Samples(samples));
            }
        },
        move |err| {
            let _ = err_tx.send(RawEvent::Error(err));
        },
        None,
    )
}

fn run_converter(
    raw_rx: &mpsc::Receiver<RawEvent>,
    mut converter: Converter,
    kind: Source,
    pad: Option<LoopbackPad>,
    on_error: impl FnOnce(Error) + Send + 'static,
) {
    let mut on_error = Some(on_error);
    let mut pad_remaining = 0usize;
    let zeros = pad.map(|p| vec![0.0_f32; p.chunk_samples]);

    loop {
        let next = match (pad, pad_remaining) {
            (Some(cfg), n) if n > 0 => match raw_rx.recv_timeout(cfg.tick) {
                Ok(event) => Some(event),
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(zeros) = zeros.as_deref() {
                        converter.push(zeros, false);
                    }
                    pad_remaining -= 1;
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => None,
            },
            _ => raw_rx.recv().ok(),
        };
        let Some(event) = next else {
            break;
        };
        match event {
            RawEvent::Samples(samples) => {
                if let Some(cfg) = pad
                    && samples.iter().any(|s| s.abs() > 1e-5)
                {
                    pad_remaining = cfg.max_chunks;
                }
                converter.push(&samples, true);
            }
            RawEvent::Error(err) if is_non_fatal(&err) => {
                tracing::debug!(
                    job_id = converter.job_id,
                    source = kind.label(),
                    kind = ?err.kind(),
                    error = %err,
                    "ignoring non-fatal audio stream notice"
                );
            }
            RawEvent::Error(source) if let Some(cb) = on_error.take() => {
                cb(Error::Device { kind, source });
            }
            RawEvent::Error(_) => {}
        }
    }
    converter.finish();
}

/// Stream notices that cpal recovers from or delivers while continuing to stream audio.
/// In particular, Windows WASAPI sets `DATA_DISCONTINUITY` (`Xrun`) on the first packet when
/// another app is already sharing the microphone and `device_position` is non-zero.
fn is_non_fatal(err: &cpal::Error) -> bool {
    matches!(
        err.kind(),
        cpal::ErrorKind::Xrun | cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied
    )
}

/// Session totals for the debug log. Per-chunk decisions use [`LoopbackChunk::raw_dbfs`] instead:
/// padding is digital silence, so it never needs telling apart from silent device frames there.
#[derive(Default)]
struct LoopbackStats {
    real_frames: u64,
    padded_frames: u64,
    last_real_at: Option<Instant>,
    total_real_sum_sq: f64,
    raw_peak: f32,
}

impl LoopbackStats {
    fn record(&mut self, mono: &[f32], is_real: bool) {
        let count = u64::try_from(mono.len()).expect("frame count fits u64");
        if is_real {
            let (sum_sq, peak) = mono_energy(mono);
            self.real_frames += count;
            self.last_real_at = Some(Instant::now());
            self.total_real_sum_sq += sum_sq;
            self.raw_peak = self.raw_peak.max(peak);
        } else {
            self.padded_frames += count;
        }
    }
}

fn rms_dbfs(sum_sq: f64, frames: f64) -> f32 {
    if frames <= 0.0 || frames.is_nan() || sum_sq <= 0.0 || sum_sq.is_nan() {
        return f32::NEG_INFINITY;
    }
    #[allow(
        clippy::cast_possible_truncation,
        reason = "dBFS fits comfortably in f32"
    )]
    let db = (10.0 * (sum_sq / frames).log10()) as f32;
    db
}

fn mono_energy(samples: &[f32]) -> (f64, f32) {
    let mut sum_sq = 0.0_f64;
    let mut peak = 0.0_f32;
    for &sample in samples {
        let s = f64::from(sample);
        sum_sq += s * s;
        peak = peak.max(sample.abs());
    }
    (sum_sq, peak)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct LevelerStats {
    pub(crate) min_gain_db: f32,
    pub(crate) max_gain_db: f32,
    pub(crate) limited_samples: u64,
}

/// Automatic loudness leveler and soft peak limiter for 16 kHz mono system audio.
struct Leveler {
    /// `None` until the first block above the gate, which sets it directly so a quiet session
    /// isn't left under-leveled while the slow release catches up.
    held_gain_db: Option<f32>,
    gate_blend: f32,
    applied_gain_db: f32,
    min_gain_db: f32,
    max_gain_db: f32,
    limited_samples: u64,
}

impl Leveler {
    fn new() -> Self {
        Self {
            held_gain_db: None,
            gate_blend: 0.0,
            applied_gain_db: 0.0,
            min_gain_db: f32::INFINITY,
            max_gain_db: f32::NEG_INFINITY,
            limited_samples: 0,
        }
    }

    /// `block_dbfs` is the block's RMS before any gain.
    fn process_block(&mut self, samples: &mut [f32], block_dbfs: f32) {
        if samples.is_empty() {
            return;
        }
        #[allow(
            clippy::cast_precision_loss,
            reason = "100 ms block length is at most 1,600 samples"
        )]
        let dt = samples.len() as f32 / SAMPLE_RATE as f32;

        if block_dbfs >= LEVELER_GATE_DBFS {
            let desired_db =
                (LEVELER_TARGET_DBFS - block_dbfs).clamp(LEVELER_MIN_GAIN_DB, LEVELER_MAX_GAIN_DB);
            let held = self.held_gain_db.get_or_insert(desired_db);
            let tau = if desired_db < *held {
                LEVELER_ATTACK_SECS
            } else {
                LEVELER_RELEASE_SECS
            };
            *held += (1.0 - (-dt / tau).exp()) * (desired_db - *held);
            self.gate_blend = 1.0;
        } else {
            // Below the gate, hold the gain estimate and ease applied gain back to unity so hiss
            // isn't boosted.
            self.gate_blend *= (-dt / LEVELER_GATE_CLOSE_SECS).exp();
        }

        let start_gain_db = self.applied_gain_db;
        let end_gain_db = self.held_gain_db.unwrap_or(0.0) * self.gate_blend;
        self.applied_gain_db = end_gain_db;
        self.min_gain_db = self.min_gain_db.min(end_gain_db);
        self.max_gain_db = self.max_gain_db.max(end_gain_db);

        let start_lin = db_to_linear(start_gain_db);
        let end_lin = db_to_linear(end_gain_db);
        let len = samples.len();
        for (idx, sample) in samples.iter_mut().enumerate() {
            #[allow(clippy::cast_precision_loss, reason = "sample index <= 1,600")]
            let frac = (idx + 1) as f32 / len as f32;
            let gain = start_lin + (end_lin - start_lin) * frac;
            let boosted = *sample * gain;
            if boosted.abs() > LEVELER_CEILING {
                self.limited_samples += 1;
                let headroom = 1.0 - LEVELER_CEILING;
                let excess = (boosted.abs() - LEVELER_CEILING) / headroom;
                *sample = boosted.signum() * (LEVELER_CEILING + headroom * excess.tanh());
            } else {
                *sample = boosted;
            }
        }
    }

    fn stats(&self) -> LevelerStats {
        if self.min_gain_db.is_infinite() {
            LevelerStats {
                min_gain_db: 0.0,
                max_gain_db: 0.0,
                limited_samples: self.limited_samples,
            }
        } else {
            LevelerStats {
                min_gain_db: self.min_gain_db,
                max_gain_db: self.max_gain_db,
                limited_samples: self.limited_samples,
            }
        }
    }
}

fn db_to_linear(db: f32) -> f32 {
    10_f32.powf(db / 20.0)
}

enum ChunkSink {
    Mic {
        tx: UnboundedSender<Chunk>,
        pcm_pending: Vec<u8>,
    },
    Loopback {
        tx: UnboundedSender<LoopbackChunk>,
        device_name: String,
        stats: LoopbackStats,
        float_pending: Vec<f32>,
        leveler: Option<Leveler>,
    },
}

/// Measures `block` before gain, levels it, and sends it as one [`LoopbackChunk`].
fn send_loopback_block(
    block: &mut [f32],
    leveler: Option<&mut Leveler>,
    tx: &UnboundedSender<LoopbackChunk>,
) -> usize {
    let (sum_sq, _) = mono_energy(block);
    #[allow(clippy::cast_precision_loss, reason = "block length fits f64")]
    let raw_dbfs = rms_dbfs(sum_sq, block.len() as f64);
    if let Some(leveler) = leveler {
        leveler.process_block(block, raw_dbfs);
    }
    let pcm: Chunk = block.iter().copied().flat_map(sample_to_le_bytes).collect();
    let len = pcm.len();
    let _ = tx.send(LoopbackChunk { pcm, raw_dbfs });
    len
}

impl ChunkSink {
    fn push_mono(&mut self, samples: &[f32]) -> usize {
        match self {
            Self::Mic { tx, pcm_pending } => {
                pcm_pending.extend(samples.iter().copied().flat_map(sample_to_le_bytes));
                let mut sent = 0;
                while pcm_pending.len() >= CHUNK_BYTES {
                    let chunk: Chunk = pcm_pending.drain(..CHUNK_BYTES).collect();
                    sent += chunk.len();
                    let _ = tx.send(chunk);
                }
                sent
            }
            Self::Loopback {
                tx,
                float_pending,
                leveler,
                ..
            } => {
                float_pending.extend_from_slice(samples);
                let mut sent = 0;
                while float_pending.len() >= LEVELER_WINDOW_SAMPLES {
                    sent += send_loopback_block(
                        &mut float_pending[..LEVELER_WINDOW_SAMPLES],
                        leveler.as_mut(),
                        tx,
                    );
                    float_pending.drain(..LEVELER_WINDOW_SAMPLES);
                }
                sent
            }
        }
    }

    fn flush(&mut self) -> usize {
        match self {
            Self::Mic { tx, pcm_pending } => {
                if pcm_pending.is_empty() {
                    return 0;
                }
                let len = pcm_pending.len();
                let _ = tx.send(std::mem::take(pcm_pending));
                len
            }
            Self::Loopback {
                tx,
                float_pending,
                leveler,
                ..
            } => {
                if float_pending.is_empty() {
                    return 0;
                }
                let sent = send_loopback_block(float_pending, leveler.as_mut(), tx);
                float_pending.clear();
                sent
            }
        }
    }
}

struct Converter {
    job_id: u64,
    channels: usize,
    channel_scale: f32,
    rate: usize,
    sink: ChunkSink,
    output_bytes: usize,
    mode: Mode,
}

enum Mode {
    Passthrough,
    Resample {
        state: Box<ResamplerState>,
        mono: Vec<f32>,
    },
}

struct ResamplerState {
    resampler: Fft<f32>,
    buffer: Vec<f32>,
    delay_to_trim: usize,
    total_input_frames: usize,
    emitted_frames: usize,
}

impl ResamplerState {
    fn process_block(
        &mut self,
        frames: &[f32],
        indexing: Option<&Indexing>,
        max_total_frames: usize,
        sink: &mut ChunkSink,
    ) -> usize {
        let input = InterleavedSlice::new(frames, 1, frames.len())
            .expect("slice holds `frames.len()` mono frames");
        let capacity = self.buffer.len();
        let mut output = InterleavedSlice::new_mut(&mut self.buffer, 1, capacity)
            .expect("buffer sized by output_frames_max");
        let (_, produced) = self
            .resampler
            .process_into_buffer(&input, &mut output, indexing)
            .expect("buffers sized by the resampler");

        let skip = self.delay_to_trim.min(produced);
        self.delay_to_trim -= skip;
        let valid = &self.buffer[skip..produced];
        let take = valid
            .len()
            .min(max_total_frames.saturating_sub(self.emitted_frames));
        self.emitted_frames += take;
        sink.push_mono(&valid[..take])
    }
}

impl Converter {
    fn new(
        job_id: u64,
        rate: usize,
        channels: u16,
        sink: ChunkSink,
    ) -> Result<Self, rubato::ResamplerConstructionError> {
        let mode = if rate == SAMPLE_RATE {
            Mode::Passthrough
        } else {
            // 100 ms input chunks match the chunk size Gemini recommends.
            let resampler =
                Fft::<f32>::new(rate, SAMPLE_RATE, (rate / 10).max(1), 1, FixedSync::Input)?;
            let delay_to_trim = resampler.output_delay();
            let buffer = vec![0.0; resampler.output_frames_max()];
            Mode::Resample {
                state: Box::new(ResamplerState {
                    resampler,
                    buffer,
                    delay_to_trim,
                    total_input_frames: 0,
                    emitted_frames: 0,
                }),
                mono: Vec::with_capacity(rate / 5),
            }
        };
        Ok(Self {
            job_id,
            channels: usize::from(channels),
            channel_scale: 1.0 / f32::from(channels),
            rate,
            sink,
            output_bytes: 0,
            mode,
        })
    }

    fn record_raw(&mut self, mono: &[f32], is_real: bool) {
        if let ChunkSink::Loopback { stats, .. } = &mut self.sink {
            stats.record(mono, is_real);
        }
    }

    fn push(&mut self, samples: &[f32], is_real: bool) {
        match &mut self.mode {
            Mode::Passthrough => {
                if self.channels == 1 {
                    self.record_raw(samples, is_real);
                    self.output_bytes += self.sink.push_mono(samples);
                } else {
                    let mono: Vec<f32> = samples
                        .chunks_exact(self.channels)
                        .map(|frame| frame.iter().sum::<f32>() * self.channel_scale)
                        .collect();
                    self.record_raw(&mono, is_real);
                    self.output_bytes += self.sink.push_mono(&mono);
                }
            }
            Mode::Resample { state, mono } => {
                let before = mono.len();
                if self.channels == 1 {
                    mono.extend_from_slice(samples);
                } else {
                    mono.extend(
                        samples
                            .chunks_exact(self.channels)
                            .map(|frame| frame.iter().sum::<f32>() * self.channel_scale),
                    );
                }
                state.total_input_frames += mono.len() - before;
                if let ChunkSink::Loopback { stats, .. } = &mut self.sink {
                    stats.record(&mono[before..], is_real);
                }

                while mono.len() >= state.resampler.input_frames_next() {
                    let needed = state.resampler.input_frames_next();
                    self.output_bytes +=
                        state.process_block(&mono[..needed], None, usize::MAX, &mut self.sink);
                    mono.drain(..needed);
                }
            }
        }
    }

    fn finish(mut self) -> Option<LevelerStats> {
        if let Mode::Resample { state, mono } = &mut self.mode
            && state.total_input_frames > 0
        {
            let expected = expected_output_frames(state.total_input_frames, self.rate);

            if !mono.is_empty() {
                let indexing = Indexing {
                    partial_len: Some(mono.len()),
                    ..Indexing::default()
                };
                self.output_bytes +=
                    state.process_block(mono, Some(&indexing), expected, &mut self.sink);
                mono.clear();
            }

            let zero_indexing = Indexing {
                partial_len: Some(0),
                ..Indexing::default()
            };
            while state.emitted_frames < expected {
                self.output_bytes +=
                    state.process_block(&[], Some(&zero_indexing), expected, &mut self.sink);
            }
        }

        self.output_bytes += self.sink.flush();
        match &self.sink {
            ChunkSink::Mic { .. } => {
                tracing::debug!(
                    job_id = self.job_id,
                    output_bytes = self.output_bytes,
                    "audio capture finished"
                );
                None
            }
            ChunkSink::Loopback {
                device_name,
                stats,
                leveler,
                ..
            } => {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "session frame counts fit f64 for RMS logging"
                )]
                let raw_rms_dbfs = rms_dbfs(stats.total_real_sum_sq, stats.real_frames as f64);
                let since_last_real_ms = stats
                    .last_real_at
                    .map(|t| u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX));
                let leveler_stats = leveler.as_ref().map(Leveler::stats);
                tracing::debug!(
                    job_id = self.job_id,
                    device = %device_name,
                    real_frames = stats.real_frames,
                    padded_frames = stats.padded_frames,
                    output_bytes = self.output_bytes,
                    raw_rms_dbfs,
                    raw_peak = stats.raw_peak,
                    since_last_real_ms,
                    min_gain_db = leveler_stats.map(|s| s.min_gain_db),
                    max_gain_db = leveler_stats.map(|s| s.max_gain_db),
                    limited_samples = leveler_stats.map(|s| s.limited_samples),
                    "loopback capture finished"
                );
                leveler_stats
            }
        }
    }
}

fn expected_output_frames(input_frames: usize, input_rate: usize) -> usize {
    let total = u64::try_from(input_frames).expect("frame count fits u64")
        * u64::try_from(SAMPLE_RATE).expect("sample rate fits u64");
    let rate = u64::try_from(input_rate).expect("sample rate fits u64");
    usize::try_from(total.div_ceil(rate)).expect("output frame count fits usize")
}

#[allow(clippy::cast_possible_truncation)] // clamped to the i16 range first
fn sample_to_le_bytes(sample: f32) -> [u8; 2] {
    ((sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16).to_le_bytes()
}

#[cfg(test)]
pub(crate) fn convert_loopback_for_test(
    rate: usize,
    channels: u16,
    samples: &[f32],
    leveled: bool,
) -> (Vec<LoopbackChunk>, Option<LevelerStats>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut converter = Converter::new(
        0,
        rate,
        channels,
        ChunkSink::Loopback {
            tx,
            device_name: "fixture".into(),
            stats: LoopbackStats::default(),
            float_pending: Vec::with_capacity(LEVELER_WINDOW_SAMPLES * 2),
            leveler: leveled.then(Leveler::new),
        },
    )
    .expect("valid loopback converter");
    let block_samples = (rate / 10).max(1) * usize::from(channels);
    for block in samples.chunks(block_samples) {
        converter.push(block, true);
    }
    let stats = converter.finish();
    let mut out = Vec::new();
    while let Ok(chunk) = rx.try_recv() {
        out.push(chunk);
    }
    (out, stats)
}

#[cfg(test)]
pub(crate) fn float_to_pcm_for_test(samples: &[f32]) -> Chunk {
    to_pcm(samples)
}

#[cfg(test)]
pub(crate) fn open_loopback_device_for_test(
    output_device: &str,
) -> Result<(cpal::Device, cpal::SupportedStreamConfig, String), Error> {
    host::open_loopback_device(output_device)
}

#[cfg(test)]
fn to_pcm(samples: &[f32]) -> Chunk {
    samples
        .iter()
        .copied()
        .flat_map(sample_to_le_bytes)
        .collect()
}

/// Bytes before the samples in a [`wav`] file.
pub const WAV_HEADER: usize = 44;

#[cfg(any(target_os = "linux", test))]
const PIPEWIRE_RESERVED_IDS: [&str; 3] = ["sink_default", "input_default", "output_default"];

#[cfg(any(target_os = "linux", test))]
fn is_pipewire_sink_class(media_class: &str) -> bool {
    matches!(media_class, "Audio/Sink" | "Audio/Sink/Internal")
}

/// Collects unambiguous `PipeWire` playback sink `node.name`s, rejecting CPAL's reserved synthetic
/// IDs and any name shared by multiple nodes.
#[cfg(any(target_os = "linux", test))]
#[derive(Default)]
struct PipeWireSinkNames {
    sinks: std::collections::HashSet<String>,
    seen: std::collections::HashSet<String>,
}

#[cfg(any(target_os = "linux", test))]
impl PipeWireSinkNames {
    fn observe_node(&mut self, node_name: &str, media_class: Option<&str>) {
        if node_name.is_empty() || PIPEWIRE_RESERVED_IDS.contains(&node_name) {
            return;
        }
        if !self.seen.insert(node_name.to_owned()) {
            self.sinks.remove(node_name);
            return;
        }
        if media_class.is_some_and(is_pipewire_sink_class) {
            self.sinks.insert(node_name.to_owned());
        }
    }

    fn into_verified(self) -> std::collections::HashSet<String> {
        self.sinks
    }
}

#[cfg(target_os = "linux")]
mod host {
    use std::cell::{Cell, RefCell};
    use std::collections::{HashMap, HashSet};
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use cpal::traits::{DeviceTrait as _, HostTrait as _};
    use cpal::{Device, DeviceId, Host, HostId, SupportedStreamConfig};
    use pipewire::{
        self as pw, context::ContextRc, core::PW_ID_CORE, main_loop::MainLoopRc,
        properties::PropertiesBox, types::ObjectType,
    };

    use super::{Error, PipeWireSinkNames, Source};

    // CPAL 0.18.2's synthetic default sink monitor node name on PipeWire.
    const PIPEWIRE_DEFAULT_SINK: &str = "sink_default";
    const PIPEWIRE_SYNC_TIMEOUT: Duration = Duration::from_secs(2);

    pub(super) fn microphone_host() -> Result<Host, Error> {
        // Keep microphones on ALSA so existing Linux ALSA device IDs and dictation routing stay
        // unchanged when PipeWire is enabled for captions.
        cpal::host_from_id(HostId::Alsa).map_err(|source| Error::Device {
            kind: Source::Microphone,
            source,
        })
    }

    fn loopback_host() -> Result<Host, Error> {
        // Hold a permanent libpipewire init reference before CPAL creates any `PwInitGuard` so
        // concurrent enumeration and stream drops never race `pw_init`/`pw_deinit`.
        pw::init();
        cpal::host_from_id(HostId::PipeWire).map_err(|_| Error::PipeWireUnavailable)
    }

    fn pipewire_remote_props() -> Option<PropertiesBox> {
        if std::env::var_os("PIPEWIRE_REMOTE").is_some() {
            return None;
        }
        let socket_in = |dir: &Path| {
            let path = dir.join("pipewire-0");
            path.exists().then_some(path)
        };
        let socket = std::env::var_os("PIPEWIRE_RUNTIME_DIR")
            .and_then(|dir| socket_in(Path::new(&dir)))
            .or_else(|| {
                let xdg = std::env::var_os("XDG_RUNTIME_DIR")?;
                let path = Path::new(&xdg);
                // Match CPAL's Snap fallback: check the parent of `XDG_RUNTIME_DIR` too.
                socket_in(path).or_else(|| path.parent().and_then(socket_in))
            })?;
        let mut props = PropertiesBox::new();
        props.insert(*pw::keys::REMOTE_NAME, socket.to_string_lossy().as_ref());
        Some(props)
    }

    /// Queries the `PipeWire` registry for unambiguous node names whose `media.class` is a
    /// playback sink.
    ///
    /// CPAL exposes both `Audio/Sink` and `Audio/Duplex` as input-capable output devices, only
    /// sets `STREAM_CAPTURE_SINK` for actual sinks, and prepends synthetic `input_default` ahead
    /// of real nodes; filtering by this set prevents capturing microphone/line input.
    fn verified_sink_names() -> Option<HashSet<String>> {
        let mainloop = MainLoopRc::new(None).ok()?;
        let context = ContextRc::new(&mainloop, None).ok()?;
        let core = context.connect_rc(pipewire_remote_props()).ok()?;
        let registry = core.get_registry_rc().ok()?;

        let sinks: Rc<RefCell<PipeWireSinkNames>> =
            Rc::new(RefCell::new(PipeWireSinkNames::default()));
        let synced = Rc::new(Cell::new(false));
        let pending = core.sync(0).ok()?;

        let _core_listener = core
            .add_listener_local()
            .done({
                let loop_quit = mainloop.clone();
                let synced = Rc::clone(&synced);
                move |id, seq| {
                    if id == PW_ID_CORE && seq == pending {
                        synced.set(true);
                        loop_quit.quit();
                    }
                }
            })
            .register();

        let _registry_listener = registry
            .add_listener_local()
            .global({
                let sinks = Rc::clone(&sinks);
                move |global| {
                    if global.type_ != ObjectType::Node {
                        return;
                    }
                    let Some(props) = global.props else {
                        return;
                    };
                    if let Some(node_name) = props.get(*pw::keys::NODE_NAME) {
                        sinks
                            .borrow_mut()
                            .observe_node(node_name, props.get(*pw::keys::MEDIA_CLASS));
                    }
                }
            })
            .register();

        let (cancel_tx, cancel_rx) = mpsc::channel::<()>();
        let (timeout_tx, timeout_rx) = pw::channel::channel::<()>();
        let _timeout_watcher = timeout_rx.attach(mainloop.loop_(), {
            let loop_quit = mainloop.clone();
            move |()| loop_quit.quit()
        });
        thread::spawn(move || {
            if cancel_rx.recv_timeout(PIPEWIRE_SYNC_TIMEOUT).is_err() {
                let _ = timeout_tx.send(());
            }
        });

        mainloop.run();
        let _ = cancel_tx.send(());

        synced.get().then(|| sinks.take().into_verified())
    }

    pub(super) fn output_devices() -> Result<Vec<(String, String)>, Error> {
        let host = loopback_host()?;
        let verified_sinks = verified_sink_names().ok_or(Error::PipeWireUnavailable)?;
        let mut id_counts: HashMap<String, usize> = HashMap::new();
        for device in host.devices().map_err(|source| Error::Device {
            kind: Source::SystemAudio,
            source,
        })? {
            if let Ok(id) = device.id() {
                *id_counts.entry(id.id().to_owned()).or_default() += 1;
            }
        }
        Ok(host
            .output_devices()
            .map_err(|source| Error::Device {
                kind: Source::SystemAudio,
                source,
            })?
            .filter_map(|device| {
                if !device.supports_input() {
                    return None;
                }
                let id = device.id().ok()?;
                if id_counts.get(id.id()) != Some(&1) || !verified_sinks.contains(id.id()) {
                    return None;
                }
                Some((id.to_string(), device.description().ok()?.name().to_owned()))
            })
            .collect())
    }

    pub(super) fn open_loopback_device(
        output_device: &str,
    ) -> Result<(Device, SupportedStreamConfig, String), Error> {
        let host = loopback_host()?;
        let (device, default_selected) = if output_device.is_empty() {
            let default_sink_id = DeviceId::new(HostId::PipeWire, PIPEWIRE_DEFAULT_SINK);
            let dev = host
                .device_by_id(&default_sink_id)
                .ok_or(Error::NoOutputDevice)?;
            (dev, true)
        } else {
            let verified_sinks = verified_sink_names().ok_or(Error::PipeWireUnavailable)?;
            let id: DeviceId = output_device.parse().map_err(|_| Error::NoOutputDevice)?;
            if id.host() != HostId::PipeWire || !verified_sinks.contains(id.id()) {
                return Err(Error::NoOutputDevice);
            }
            let mut matches = host
                .devices()
                .map_err(|source| Error::Device {
                    kind: Source::SystemAudio,
                    source,
                })?
                .filter(|device| device.id().ok().as_ref() == Some(&id));
            let dev = matches
                .next()
                .filter(|_| matches.next().is_none())
                .filter(|device| device.supports_input() && device.supports_output())
                .ok_or(Error::NoOutputDevice)?;
            (dev, false)
        };
        let device_name = if default_selected {
            "default output".to_owned()
        } else {
            device
                .description()
                .ok()
                .map_or_else(|| "system audio".into(), |d| d.name().to_owned())
        };
        let supported = device
            .default_input_config()
            .map_err(|source| Error::Device {
                kind: Source::SystemAudio,
                source,
            })?;
        Ok((device, supported, device_name))
    }
}

#[cfg(not(target_os = "linux"))]
mod host {
    use cpal::traits::{DeviceTrait as _, HostTrait as _};
    use cpal::{Device, Host, SupportedStreamConfig};

    use super::{Error, Source};

    #[allow(
        clippy::unnecessary_wraps,
        reason = "matches Linux ALSA host lookup signature"
    )]
    pub(super) fn microphone_host() -> Result<Host, Error> {
        Ok(cpal::default_host())
    }

    pub(super) fn output_devices() -> Result<Vec<(String, String)>, Error> {
        Ok(cpal::default_host()
            .output_devices()
            .map_err(|source| Error::Device {
                kind: Source::SystemAudio,
                source,
            })?
            .filter_map(|device| {
                let id = device.id().ok()?.to_string();
                Some((id, device.description().ok()?.name().to_owned()))
            })
            .collect())
    }

    pub(super) fn open_loopback_device(
        output_device: &str,
    ) -> Result<(Device, SupportedStreamConfig, String), Error> {
        let host = cpal::default_host();
        let device = if output_device.is_empty() {
            host.default_output_device()
        } else {
            output_device
                .parse()
                .ok()
                .and_then(|id| host.device_by_id(&id))
        }
        .ok_or(Error::NoOutputDevice)?;
        let device_name = device
            .description()
            .ok()
            .map_or_else(|| "system audio".into(), |d| d.name().to_owned());
        let supported = device
            .default_output_config()
            .map_err(|source| Error::Device {
                kind: Source::SystemAudio,
                source,
            })?;
        Ok((device, supported, device_name))
    }
}

/// Wraps 16 kHz mono 16-bit PCM in a WAV header, so recordings open in any player.
pub fn wav(pcm: &[u8]) -> Vec<u8> {
    #[allow(clippy::cast_possible_truncation, reason = "16 kHz fits a u32")]
    const RATE: u32 = SAMPLE_RATE as u32;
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

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::sync::mpsc;

    use tokio::sync::mpsc::unbounded_channel;

    use super::{
        CHUNK_BYTES, Chunk, ChunkSink, Converter, Error, LEVELER_WINDOW_SAMPLES, Leveler,
        LoopbackChunk, LoopbackPad, LoopbackStats, Mode, RawEvent, Source, SpeechDetector,
        WAV_HEADER, convert_loopback_for_test, dbfs_to_level, has_speech, level, mono_energy,
        rms_dbfs, run_converter, to_pcm, wav,
    };

    #[test]
    fn has_speech_ignores_silence_and_brief_taps_but_catches_short_speech() {
        assert!(!has_speech(&[]));
        assert!(!has_speech(&vec![0u8; CHUNK_BYTES * 10]));
        // A single 100 ms click or tap isn't enough to count as speech.
        let tap = to_pcm(&sine_wave(16_000, 1_600, 440., 0.1));
        assert!(!has_speech(&tap));
        // Room hiss below -50 dBFS isn't speech, however long it lasts.
        let hiss = to_pcm(&sine_wave(16_000, 16_000, 440., 0.004));
        assert!(!has_speech(&hiss));
        // 300 ms of voice from a quiet laptop mic (~-44 dBFS, level ~0.12) counts as speech.
        let mut short = vec![0u8; CHUNK_BYTES * 5];
        short.extend_from_slice(&to_pcm(&sine_wave(16_000, 4_800, 440., 0.009)));
        short.extend_from_slice(&vec![0u8; CHUNK_BYTES * 5]);
        assert!(has_speech(&short));

        // A steady fan (~-42 dBFS, level ~0.16) is the floor, not speech, however long it runs...
        let fan = to_pcm(&sine_wave(16_000, 32_000, 120., 0.0112));
        assert!(!has_speech(&fan));
        // A 100 ms dropout to silence (Bluetooth, noise suppression) doesn't lower the floor.
        let mut fan_with_dropout = fan.clone();
        fan_with_dropout[..CHUNK_BYTES].fill(0);
        assert!(!has_speech(&fan_with_dropout));
        // ...while a voice clearly above it (~-34 dBFS) still counts.
        let mut over_fan = fan.clone();
        over_fan.extend_from_slice(&to_pcm(&sine_wave(16_000, 3_200, 440., 0.03)));
        assert!(has_speech(&over_fan));

        // Streaming chunk by chunk agrees with whole-buffer inspection.
        let mut detector = SpeechDetector::default();
        for chunk in short.chunks(CHUNK_BYTES) {
            detector.push(chunk);
        }
        assert!(detector.detected());
    }

    #[test]
    fn level_maps_silence_speech_and_full_scale() {
        assert!(level(&[]).abs() < f32::EPSILON);
        assert!(level(&to_pcm(&[0.; 1600])).abs() < f32::EPSILON);
        let full = level(&to_pcm(&[1.; 1600]));
        assert!((full - 1.).abs() < 0.01, "full scale is {full}");
        // A quiet voice, around -30 dBFS, sits in the lower half.
        let quiet = level(&to_pcm(&sine_wave(16_000, 1600, 440., 0.045)));
        assert!((0.2..0.5).contains(&quiet), "quiet voice is {quiet}");
    }

    fn sine_wave(rate: usize, frames: usize, hz: f32, amp: f32) -> Vec<f32> {
        #[allow(clippy::cast_precision_loss)]
        (0..frames)
            .map(|i| amp * (TAU * hz * i as f32 / rate as f32).sin())
            .collect()
    }

    fn peak_pcm_amplitude(pcm: &[u8]) -> i16 {
        pcm.as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| i16::from_le_bytes(pair).saturating_abs())
            .max()
            .unwrap_or(0)
    }

    fn collect_chunks(mut rx: tokio::sync::mpsc::UnboundedReceiver<Chunk>) -> Vec<Chunk> {
        let mut out = Vec::new();
        while let Ok(chunk) = rx.try_recv() {
            out.push(chunk);
        }
        out
    }

    fn collect_loopback_chunks(
        mut rx: tokio::sync::mpsc::UnboundedReceiver<LoopbackChunk>,
    ) -> Vec<LoopbackChunk> {
        let mut out = Vec::new();
        while let Ok(chunk) = rx.try_recv() {
            out.push(chunk);
        }
        out
    }

    fn mic_converter(
        rate: usize,
        channels: u16,
        tx: tokio::sync::mpsc::UnboundedSender<Chunk>,
    ) -> Converter {
        Converter::new(
            1,
            rate,
            channels,
            ChunkSink::Mic {
                tx,
                pcm_pending: Vec::with_capacity(CHUNK_BYTES * 2),
            },
        )
        .expect("valid converter")
    }

    fn loopback_converter(
        rate: usize,
        channels: u16,
        tx: tokio::sync::mpsc::UnboundedSender<LoopbackChunk>,
    ) -> Converter {
        Converter::new(
            1,
            rate,
            channels,
            ChunkSink::Loopback {
                tx,
                device_name: "Test Headphones".into(),
                stats: LoopbackStats::default(),
                float_pending: Vec::with_capacity(LEVELER_WINDOW_SAMPLES * 2),
                leveler: Some(Leveler::new()),
            },
        )
        .expect("valid loopback converter")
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
    fn pcm_is_little_endian_and_clamped() {
        assert_eq!(
            to_pcm(&[0.0, 1.0, -1.0, 2.0]),
            [0, 0, 0xff, 0x7f, 0x01, 0x80, 0xff, 0x7f]
        );
    }

    #[test]
    fn flushes_90ms_at_48khz() {
        let (tx, rx) = unbounded_channel();
        let mut converter = mic_converter(48_000, 1, tx);
        let input = sine_wave(48_000, 4_320, 440.0, 0.5);
        for block in input.chunks(480) {
            converter.push(block, true);
        }
        converter.finish();

        let chunks = collect_chunks(rx);
        let pcm: Vec<u8> = chunks.concat();
        // 90 ms at 16 kHz mono 16-bit = 1,440 frames = 2,880 bytes.
        assert_eq!(pcm.len(), 2_880);
        assert!(peak_pcm_amplitude(&pcm) > 10_000);
    }

    #[test]
    fn flushes_199ms_at_48khz_preserving_tail() {
        let (tx, rx) = unbounded_channel();
        let mut converter = mic_converter(48_000, 2, tx);
        // 100 ms silence followed by 99 ms tone in stereo, verifying downmix and tail flush.
        let mut mono = vec![0.0; 4_800];
        mono.extend(sine_wave(48_000, 4_752, 440.0, 0.5));
        let stereo: Vec<f32> = mono.into_iter().flat_map(|s| [s, s]).collect();

        for block in stereo.chunks(960) {
            converter.push(block, true);
        }
        converter.finish();

        let chunks = collect_chunks(rx);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), CHUNK_BYTES);
        assert_eq!(chunks[1].len(), 3_168);

        let pcm: Vec<u8> = chunks.concat();
        // 199 ms at 16 kHz mono 16-bit = 3,184 frames = 6,368 bytes.
        assert_eq!(pcm.len(), 6_368);
        assert!(peak_pcm_amplitude(&pcm[CHUNK_BYTES..]) > 10_000);
    }

    #[test]
    fn passthrough_at_16khz_emits_exact_pcm_without_resampling() {
        let (tx, rx) = unbounded_channel();
        let mut converter = mic_converter(16_000, 1, tx);
        assert!(matches!(converter.mode, Mode::Passthrough));

        let input = sine_wave(16_000, 2_000, 440.0, 0.6);
        converter.push(&input[..500], true);
        converter.push(&input[500..1_600], true);
        converter.push(&input[1_600..], true);
        converter.finish();

        let chunks = collect_chunks(rx);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].len(), CHUNK_BYTES);
        assert_eq!(chunks[1].len(), 800);
        assert_eq!(chunks.concat(), to_pcm(&input));
    }

    #[test]
    fn asymmetric_stereo_downmix_cancels_opposite_and_halves_single_channel() {
        for rate in [16_000, 48_000] {
            let frames = rate / 10;
            let mono = sine_wave(rate, frames, 440.0, 0.8);

            let (tx, rx) = unbounded_channel();
            let mut cancel = mic_converter(rate, 2, tx);
            let opposite: Vec<f32> = mono.iter().flat_map(|&s| [s, -s]).collect();
            cancel.push(&opposite, true);
            cancel.finish();
            let cancelled = collect_chunks(rx).concat();
            assert_eq!(cancelled.len(), CHUNK_BYTES);
            assert_eq!(peak_pcm_amplitude(&cancelled), 0);

            let (tx, rx) = unbounded_channel();
            let mut single = mic_converter(rate, 2, tx);
            let left_only: Vec<f32> = mono.iter().flat_map(|&s| [s, 0.0]).collect();
            single.push(&left_only, true);
            single.finish();
            let halved = collect_chunks(rx).concat();
            assert_eq!(halved.len(), CHUNK_BYTES);

            if rate == 16_000 {
                let expected: Vec<f32> = mono.iter().map(|&s| s * 0.5).collect();
                assert_eq!(halved, to_pcm(&expected));
            } else {
                let (tx, rx) = unbounded_channel();
                let mut dual = mic_converter(rate, 2, tx);
                let both: Vec<f32> = mono.iter().flat_map(|&s| [s, s]).collect();
                dual.push(&both, true);
                dual.finish();
                let full = collect_chunks(rx).concat();

                let half_peak = i32::from(peak_pcm_amplitude(&halved));
                let full_peak = i32::from(peak_pcm_amplitude(&full));
                assert!(full_peak > 20_000, "full_peak={full_peak}");
                assert!(
                    (half_peak * 2 - full_peak).abs() <= 4,
                    "half_peak={half_peak}, full_peak={full_peak}"
                );
            }
        }
    }

    #[test]
    fn resamples_44100hz_fractional_ratio_and_flushes_tail() {
        let (tx, rx) = unbounded_channel();
        let mut converter = mic_converter(44_100, 1, tx);
        // 100 ms silence + 5,590 frames (~126.8 ms) of tone = 10,000 frames, leaving a partial tail
        // block for finish().
        let mut input = vec![0.0; 4_410];
        input.extend(sine_wave(44_100, 5_590, 440.0, 0.5));
        for block in input.chunks(512) {
            converter.push(block, true);
        }
        converter.finish();

        let chunks = collect_chunks(rx);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].len(), CHUNK_BYTES);
        assert_eq!(chunks[1].len(), CHUNK_BYTES);

        let pcm = chunks.concat();
        // ceil(10_000 * 16_000 / 44_100) = 3,629 frames = 7,258 bytes.
        assert_eq!(pcm.len(), 7_258);
        assert!(peak_pcm_amplitude(&pcm[CHUNK_BYTES..]) > 10_000);
    }

    #[test]
    fn stream_error_notifies_callback_without_closing_chunk_channel() {
        let (chunks_tx, mut chunks_rx) = unbounded_channel();
        let (raw_tx, raw_rx) = mpsc::channel();
        let (err_tx, err_rx) = mpsc::channel();
        let converter = mic_converter(16_000, 1, chunks_tx);

        let worker = std::thread::spawn(move || {
            run_converter(&raw_rx, converter, Source::Microphone, None, move |err| {
                let _ = err_tx.send(err);
            });
        });

        raw_tx
            .send(RawEvent::Samples(vec![0.25; 100]))
            .expect("send samples");
        raw_tx
            .send(RawEvent::Error(cpal::Error::new(
                cpal::ErrorKind::DeviceNotAvailable,
            )))
            .expect("send error");

        let err = err_rx.recv().expect("receive stream error");
        assert!(matches!(err, Error::Device { .. }));
        assert!(!chunks_rx.is_closed());

        drop(raw_tx);
        worker.join().expect("join worker");
        assert_eq!(chunks_rx.try_recv().expect("flushed tail").len(), 200);
        assert!(chunks_rx.is_closed());
    }

    #[test]
    fn non_fatal_xrun_does_not_fail_stream_or_stop_audio() {
        let (chunks_tx, mut chunks_rx) = unbounded_channel();
        let (raw_tx, raw_rx) = mpsc::channel();
        let (err_tx, err_rx) = mpsc::channel();
        let converter = mic_converter(16_000, 1, chunks_tx);

        let worker = std::thread::spawn(move || {
            run_converter(&raw_rx, converter, Source::Microphone, None, move |err| {
                let _ = err_tx.send(err);
            });
        });

        raw_tx
            .send(RawEvent::Error(cpal::Error::new(cpal::ErrorKind::Xrun)))
            .expect("send xrun");
        raw_tx
            .send(RawEvent::Samples(vec![0.25; 100]))
            .expect("send samples");
        drop(raw_tx);

        worker.join().expect("join worker");
        assert!(err_rx.try_recv().is_err());
        assert_eq!(chunks_rx.try_recv().expect("flushed audio").len(), 200);
    }

    #[test]
    fn loopback_trailing_silence_flushes_resampler_tail_and_stops() {
        use std::time::Duration;

        let (chunks_tx, chunks_rx) = unbounded_channel();
        let (raw_tx, raw_rx) = mpsc::channel();
        let converter = loopback_converter(48_000, 1, chunks_tx);
        let pad = LoopbackPad {
            chunk_samples: 4_800,
            max_chunks: 3,
            tick: Duration::from_millis(10),
        };
        let worker = std::thread::spawn(move || {
            run_converter(&raw_rx, converter, Source::SystemAudio, Some(pad), |_| {});
        });

        // Pure-zero samples do not arm trailing silence padding.
        raw_tx
            .send(RawEvent::Samples(vec![0.0; 4_800]))
            .expect("send silent");
        std::thread::sleep(Duration::from_millis(45));
        // Real audible samples arm padding; waiting > 3 ticks flushes the tail + 3 silent ticks.
        raw_tx
            .send(RawEvent::Samples(sine_wave(48_000, 4_800, 440., 0.25)))
            .expect("send audible");
        std::thread::sleep(Duration::from_millis(80));
        drop(raw_tx);
        worker.join().expect("join worker");

        let chunks = collect_loopback_chunks(chunks_rx);
        // 1 initial silent + 1 audible + 3 padded = 5 × 100 ms chunks.
        assert!(
            chunks.len() >= 4 && chunks.len() <= 6,
            "expected bounded trailing silence flush, got {} chunks",
            chunks.len()
        );
        // Device silence and inserted padding both read as silence before gain (resampling leaves
        // only float noise far below the -80 dBFS silence line).
        assert!(chunks[0].raw_dbfs < -90.0);
        assert!(chunks.iter().any(|c| c.raw_dbfs > -20.0));
        assert!(chunks.last().expect("padded tail").raw_dbfs < -90.0);
    }

    #[test]
    fn loopback_raw_dbfs_distinguishes_silence_hiss_quiet_and_normal_levels() {
        for (rate, channels) in [(16_000, 1), (16_000, 2), (48_000, 2)] {
            let (tx, rx) = unbounded_channel();
            let mut converter = loopback_converter(rate, channels, tx);
            let frames = rate / 10;
            // Sine peak = 10^(target_dbfs/20) * sqrt(2) gives exact `target_dbfs` RMS.
            let cases: &[(Option<f32>, f32)] = &[
                (None, 0.0),
                (
                    Some(-80.0),
                    10_f32.powf(-80.0 / 20.0) * std::f32::consts::SQRT_2,
                ),
                (
                    Some(-55.0),
                    10_f32.powf(-55.0 / 20.0) * std::f32::consts::SQRT_2,
                ),
                (
                    Some(-45.0),
                    10_f32.powf(-45.0 / 20.0) * std::f32::consts::SQRT_2,
                ),
                (
                    Some(-20.0),
                    10_f32.powf(-20.0 / 20.0) * std::f32::consts::SQRT_2,
                ),
            ];
            for &(_, amp) in cases {
                let mono = if amp == 0.0 {
                    vec![0.0; frames]
                } else {
                    sine_wave(rate, frames, 440.0, amp)
                };
                let interleaved: Vec<f32> = if channels == 1 {
                    mono
                } else {
                    mono.into_iter().flat_map(|s| [s, s]).collect()
                };
                converter.push(&interleaved, true);
            }
            // Inserted padding reads as digital silence.
            converter.push(&vec![0.0; frames * usize::from(channels)], false);
            converter.finish();

            let chunks = collect_loopback_chunks(rx);
            assert_eq!(chunks.len(), cases.len() + 1, "rate={rate}, ch={channels}");
            for (idx, &(expected_db, _)) in cases.iter().enumerate() {
                let chunk = &chunks[idx];
                match expected_db {
                    None => assert!(
                        chunk.raw_dbfs < -90.0,
                        "expected silence, got {}",
                        chunk.raw_dbfs
                    ),
                    Some(target) => assert!(
                        (chunk.raw_dbfs - target).abs() < 0.25,
                        "rate={rate} ch={channels} case {idx}: expected {target} dBFS, got {}",
                        chunk.raw_dbfs
                    ),
                }
            }
            // Padding right after a hard cut carries the resampler's ringing, still far below the
            // audible threshold.
            let padded = chunks.last().expect("padded chunk").raw_dbfs;
            assert!(padded < -60.0, "rate={rate} ch={channels} padded={padded}");
        }
        assert_eq!(dbfs_to_level(f32::NEG_INFINITY), 0.0);
        assert_eq!(dbfs_to_level(-55.0), 0.0);
        assert!((dbfs_to_level(-47.5) - 0.05).abs() < 1e-5);
        assert!((dbfs_to_level(0.0) - 1.0).abs() < 1e-5);
    }

    fn level_block(leveler: &mut Leveler, block: &mut [f32]) {
        let (sum_sq, _) = mono_energy(block);
        #[allow(clippy::cast_precision_loss, reason = "block length fits f64")]
        leveler.process_block(block, rms_dbfs(sum_sq, block.len() as f64));
    }

    fn pcm_rms_dbfs(pcm: &[u8]) -> f32 {
        let samples = pcm.as_chunks::<2>().0;
        if samples.is_empty() {
            return f32::NEG_INFINITY;
        }
        let sum_sq: f64 = samples
            .iter()
            .map(|&pair| {
                let s = f64::from(i16::from_le_bytes(pair)) / f64::from(i16::MAX);
                s * s
            })
            .sum();
        if sum_sq <= 0.0 {
            return f32::NEG_INFINITY;
        }
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            reason = "test RMS check"
        )]
        let db = (10.0 * (sum_sq / samples.len() as f64).log10()) as f32;
        db
    }

    #[test]
    fn leveler_reaches_target_from_the_start_of_a_session_and_after_silence() {
        let amp_for_dbfs = |db: f32| 10_f32.powf(db / 20.0) * std::f32::consts::SQRT_2;

        // The first chunk above the gate sets the gain directly, so a quiet session is at target
        // from its second chunk instead of waiting on the slow release.
        for (rate, channels) in [(16_000, 1_u16), (48_000, 2_u16)] {
            let mono = sine_wave(rate, rate * 2, 440.0, amp_for_dbfs(-45.0));
            let interleaved: Vec<f32> = if channels == 1 {
                mono
            } else {
                mono.into_iter().flat_map(|s| [s, s]).collect()
            };
            let (chunks, _) = convert_loopback_for_test(rate, channels, &interleaved, true);
            for (idx, chunk) in chunks.iter().enumerate().skip(1).take(10) {
                let db = pcm_rms_dbfs(&chunk.pcm);
                assert!(
                    (-23.0..=-17.0).contains(&db),
                    "rate={rate} chunk {idx} not at target at session start: {db}"
                );
            }
        }

        // After 5 s of silence, the held gain applies from the first chunk of the next phrase,
        //    ramped across that chunk, and is at target by the second.
        let mut gap = sine_wave(16_000, 16_000 * 4, 440.0, amp_for_dbfs(-45.0));
        gap.extend(vec![0.0_f32; 16_000 * 5]);
        gap.extend(sine_wave(16_000, 4_800, 440.0, amp_for_dbfs(-45.0)));
        let (gap_chunks, _) = convert_loopback_for_test(16_000, 1, &gap, true);
        let first_after_gap = pcm_rms_dbfs(&gap_chunks[90].pcm);
        let second_after_gap = pcm_rms_dbfs(&gap_chunks[91].pcm);
        assert!(
            first_after_gap > -27.0,
            "first chunk after silence left quiet: {first_after_gap}"
        );
        assert!(
            (-23.0..=-17.0).contains(&second_after_gap),
            "second chunk after silence not at target: {second_after_gap}"
        );
    }

    #[test]
    fn system_audio_leveler_covers_quiet_noise_silence_peaks_transitions_and_tails() {
        let amp_for_dbfs = |db: f32| 10_f32.powf(db / 20.0) * std::f32::consts::SQRT_2;

        // 1. -45 dBFS speech is raised smoothly toward -20 dBFS on both passthrough (16 kHz) and
        //    resampled (48 kHz stereo), while raw_dbfs stays near -45 dBFS independent of gain.
        for (rate, channels) in [(16_000, 1_u16), (48_000, 2_u16)] {
            let mono = sine_wave(rate, rate * 5, 440.0, amp_for_dbfs(-45.0));
            let interleaved: Vec<f32> = if channels == 1 {
                mono
            } else {
                mono.into_iter().flat_map(|s| [s, s]).collect()
            };
            let (chunks, stats) = convert_loopback_for_test(rate, channels, &interleaved, true);
            let stats = stats.expect("leveler stats");
            assert!(
                stats.max_gain_db > 20.0,
                "rate={rate} max_gain={}",
                stats.max_gain_db
            );
            let last = chunks.last().expect("last chunk");
            assert!(
                (last.raw_dbfs - (-45.0)).abs() < 0.5,
                "raw_dbfs must stay pre-gain, got {}",
                last.raw_dbfs
            );
            let out_db = pcm_rms_dbfs(&last.pcm);
            assert!(
                (-23.0..=-18.0).contains(&out_db),
                "rate={rate} expected leveled tail near -20 dBFS, got {out_db}"
            );
        }

        // 2. -70 dBFS noise stays below the -60 dBFS gate at unity; digital silence stays zero.
        let sub_gate = sine_wave(16_000, 16_000 * 3, 440.0, amp_for_dbfs(-70.0));
        let (_, sub_stats) = convert_loopback_for_test(16_000, 1, &sub_gate, true);
        assert!(sub_stats.expect("stats").max_gain_db.abs() < 1e-4);

        let silence = vec![0.0_f32; 16_000 * 2];
        let (sil_chunks, sil_stats) = convert_loopback_for_test(16_000, 1, &silence, true);
        assert!(sil_chunks.iter().all(|c| peak_pcm_amplitude(&c.pcm) == 0));
        assert_eq!(sil_stats.expect("stats").limited_samples, 0);

        // 3. -55 dBFS noise is boosted safely without clipping while raw_dbfs stays -55 dBFS.
        let hiss = sine_wave(16_000, 16_000 * 3, 440.0, amp_for_dbfs(-55.0));
        let (hiss_chunks, hiss_stats) = convert_loopback_for_test(16_000, 1, &hiss, true);
        assert!(hiss_stats.expect("stats").max_gain_db > 20.0);
        assert!((hiss_chunks[10].raw_dbfs - (-55.0)).abs() < 0.5);

        // 4. Peaks above 1.0 are softly limited below full scale and counted.
        let mut loud = vec![1.5_f32; LEVELER_WINDOW_SAMPLES];
        let mut leveler = Leveler::new();
        level_block(&mut leveler, &mut loud);
        assert!(loud.iter().all(|&s| s.abs() < 1.0));
        assert!(leveler.stats().limited_samples > 0);

        // 5. Phrase rising and falling across -60 dBFS has smooth sample transitions.
        let frames = 16_000 * 4;
        let mut ramp = Vec::with_capacity(frames);
        for i in 0..frames {
            #[allow(clippy::cast_precision_loss, reason = "test ramp")]
            let t = i as f32 / frames as f32;
            let tri = 1.0 - (2.0 * t - 1.0).abs();
            let db = -75.0 + 30.0 * tri;
            #[allow(clippy::cast_precision_loss, reason = "test ramp")]
            let s = amp_for_dbfs(db) * (TAU * 330.0 * i as f32 / 16_000.0).sin();
            ramp.push(s);
        }
        let mut ramp_samples = ramp;
        let mut ramp_leveler = Leveler::new();
        for block in ramp_samples.chunks_mut(LEVELER_WINDOW_SAMPLES) {
            level_block(&mut ramp_leveler, block);
        }
        let max_step = ramp_samples
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0_f32, f32::max);
        assert!(max_step < 0.08, "abrupt cutoff jump: max_step={max_step}");

        // 6. Quiet (-45 dBFS) -> loud (-6 dBFS) reduces gain rapidly (~100 ms attack).
        let mut q2l = sine_wave(16_000, 16_000 * 4, 440.0, amp_for_dbfs(-45.0));
        q2l.extend(sine_wave(16_000, 16_000, 440.0, amp_for_dbfs(-6.0)));
        let (q2l_chunks, q2l_stats) = convert_loopback_for_test(16_000, 1, &q2l, true);
        let q2l_stats = q2l_stats.expect("stats");
        assert!(q2l_stats.max_gain_db > 20.0);
        assert!(
            q2l_stats.min_gain_db < -8.0,
            "expected fast attenuation, got {}",
            q2l_stats.min_gain_db
        );
        let loud_tail_db = pcm_rms_dbfs(&q2l_chunks.last().expect("tail").pcm);
        assert!(
            (-23.0..=-16.0).contains(&loud_tail_db),
            "expected quiet->loud tail attenuated near -20 dBFS, got {loud_tail_db}"
        );

        // 7. Final partial buffer at 48 kHz drains completely and is leveled.
        let partial = sine_wave(48_000, 4_320, 440.0, amp_for_dbfs(-45.0)); // 90 ms
        let (raw_p, _) = convert_loopback_for_test(48_000, 1, &partial, false);
        let (lev_p, _) = convert_loopback_for_test(48_000, 1, &partial, true);
        assert_eq!(raw_p.iter().map(|c| c.pcm.len()).sum::<usize>(), 2_880);
        assert_eq!(lev_p.iter().map(|c| c.pcm.len()).sum::<usize>(), 2_880);
        assert!(
            pcm_rms_dbfs(&lev_p[0].pcm) > pcm_rms_dbfs(&raw_p[0].pcm),
            "final partial buffer must be leveled"
        );
    }

    #[test]
    fn pipewire_sink_filter_rejects_duplex_sources_reserved_and_duplicates() {
        assert!(super::is_pipewire_sink_class("Audio/Sink"));
        assert!(super::is_pipewire_sink_class("Audio/Sink/Internal"));
        assert!(!super::is_pipewire_sink_class("Audio/Duplex"));
        assert!(!super::is_pipewire_sink_class("Audio/Duplex/Internal"));
        assert!(!super::is_pipewire_sink_class("Audio/Source"));
        assert!(!super::is_pipewire_sink_class("Audio/Source/Internal"));
        assert!(!super::is_pipewire_sink_class("Stream/Output/Audio"));
        assert!(!super::is_pipewire_sink_class(""));

        let mut collector = super::PipeWireSinkNames::default();
        // Genuine unique sinks pass.
        collector.observe_node("alsa_output.usb-dac", Some("Audio/Sink"));
        collector.observe_node("alsa_output.internal", Some("Audio/Sink/Internal"));
        // Duplex and source nodes are excluded.
        collector.observe_node("alsa_duplex.interface", Some("Audio/Duplex"));
        collector.observe_node("alsa_input.mic", Some("Audio/Source"));
        // Reserved synthetic CPAL IDs are rejected even when advertised as real Audio/Sink nodes.
        collector.observe_node("input_default", Some("Audio/Sink"));
        collector.observe_node("output_default", Some("Audio/Sink"));
        collector.observe_node("sink_default", Some("Audio/Sink"));
        // Duplicate names are rejected regardless of sink/source order.
        collector.observe_node("colliding_sink_first", Some("Audio/Sink"));
        collector.observe_node("colliding_sink_first", Some("Audio/Source"));
        collector.observe_node("colliding_source_first", Some("Audio/Source"));
        collector.observe_node("colliding_source_first", Some("Audio/Sink"));
        collector.observe_node("colliding_two_sinks", Some("Audio/Sink"));
        collector.observe_node("colliding_two_sinks", Some("Audio/Sink"));

        let verified = collector.into_verified();
        assert!(verified.contains("alsa_output.usb-dac"));
        assert!(verified.contains("alsa_output.internal"));
        assert_eq!(verified.len(), 2);
    }

    #[test]
    fn rms_dbfs_and_dbfs_to_level_handle_non_finite_values() {
        assert_eq!(rms_dbfs(0.0, 1600.0), f32::NEG_INFINITY);
        assert_eq!(rms_dbfs(1.0, 0.0), f32::NEG_INFINITY);
        assert_eq!(rms_dbfs(1.0, f64::NAN), f32::NEG_INFINITY);
        assert_eq!(rms_dbfs(f64::NAN, 1600.0), f32::NEG_INFINITY);
        assert_eq!(rms_dbfs(f64::NEG_INFINITY, 1600.0), f32::NEG_INFINITY);
        assert_eq!(rms_dbfs(f64::INFINITY, 1600.0), f32::INFINITY);

        let (sum_sq, _) = mono_energy(&[0.5, f32::NAN, 0.25]);
        assert!(sum_sq.is_nan());
        assert_eq!(rms_dbfs(sum_sq, 3.0), f32::NEG_INFINITY);

        let mut samples_with_nan = vec![0.1_f32; LEVELER_WINDOW_SAMPLES];
        samples_with_nan[10] = f32::NAN;
        let (chunks, _) = convert_loopback_for_test(16_000, 1, &samples_with_nan, true);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].raw_dbfs, f32::NEG_INFINITY);

        assert_eq!(dbfs_to_level(f32::NAN), 0.0);
        assert_eq!(dbfs_to_level(f32::NEG_INFINITY), 0.0);
        assert_eq!(dbfs_to_level(f32::INFINITY), 1.0);
    }
}
