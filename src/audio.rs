//! Microphone capture as 16 kHz mono 16-bit PCM, the format the Gemini Live API expects.

use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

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

/// Trailing zero-PCM ticks (~1.5 s at 100 ms each) fed through the resampler when system audio
/// loopback pauses on silence so server-side VAD commits the final utterance.
const LOOPBACK_PAD_CHUNKS: usize = 15;
const LOOPBACK_PAD_TICK: Duration = Duration::from_millis(100);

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
}

/// Input devices as `(id, name)` pairs, for the settings picker.
pub fn microphones() -> Result<Vec<(String, String)>, Error> {
    Ok(cpal::default_host()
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
    ((db + 50.) / 50.).clamp(0., 1.)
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
        let host = cpal::default_host();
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
            chunks,
            on_error,
        )
    }

    /// Captures the system's default output device via loopback (e.g. WASAPI loopback on Windows).
    pub fn start_loopback_with_error(
        job_id: u64,
        chunks: UnboundedSender<Chunk>,
        on_error: impl FnOnce(Error) + Send + 'static,
    ) -> Result<Self, Error> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or(Error::NoOutputDevice)?;
        let supported = device
            .default_output_config()
            .map_err(|source| Error::Device {
                kind: Source::SystemAudio,
                source,
            })?;
        let pad_samples =
            (supported.sample_rate() as usize / 10) * usize::from(supported.channels());
        Self::start_device(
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
            chunks,
            on_error,
        )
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
        chunks: UnboundedSender<Chunk>,
        on_error: impl FnOnce(Error) + Send + 'static,
    ) -> Result<Self, Error> {
        let rate = supported.sample_rate() as usize;
        let converter = Converter::new(job_id, rate, supported.channels(), chunks)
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
                        converter.push(zeros);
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
                converter.push(&samples);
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

struct Converter {
    job_id: u64,
    channels: usize,
    channel_scale: f32,
    rate: usize,
    chunks: UnboundedSender<Chunk>,
    pcm_pending: Vec<u8>,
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
        pcm_pending: &mut Vec<u8>,
        chunks: &UnboundedSender<Chunk>,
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
        push_pcm(&valid[..take], pcm_pending, chunks)
    }
}

impl Converter {
    fn new(
        job_id: u64,
        rate: usize,
        channels: u16,
        chunks: UnboundedSender<Chunk>,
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
            chunks,
            pcm_pending: Vec::with_capacity(CHUNK_BYTES * 2),
            output_bytes: 0,
            mode,
        })
    }

    fn push(&mut self, samples: &[f32]) {
        match &mut self.mode {
            Mode::Passthrough => {
                if self.channels == 1 {
                    self.output_bytes += push_pcm(samples, &mut self.pcm_pending, &self.chunks);
                } else {
                    self.pcm_pending.extend(
                        samples
                            .chunks_exact(self.channels)
                            .map(|frame| frame.iter().sum::<f32>() * self.channel_scale)
                            .flat_map(sample_to_le_bytes),
                    );
                    self.output_bytes += drain_pcm(&mut self.pcm_pending, &self.chunks);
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

                while mono.len() >= state.resampler.input_frames_next() {
                    let needed = state.resampler.input_frames_next();
                    self.output_bytes += state.process_block(
                        &mono[..needed],
                        None,
                        usize::MAX,
                        &mut self.pcm_pending,
                        &self.chunks,
                    );
                    mono.drain(..needed);
                }
            }
        }
    }

    fn finish(mut self) {
        if let Mode::Resample { state, mono } = &mut self.mode
            && state.total_input_frames > 0
        {
            let expected = expected_output_frames(state.total_input_frames, self.rate);

            if !mono.is_empty() {
                let indexing = Indexing {
                    partial_len: Some(mono.len()),
                    ..Indexing::default()
                };
                self.output_bytes += state.process_block(
                    mono,
                    Some(&indexing),
                    expected,
                    &mut self.pcm_pending,
                    &self.chunks,
                );
                mono.clear();
            }

            let zero_indexing = Indexing {
                partial_len: Some(0),
                ..Indexing::default()
            };
            while state.emitted_frames < expected {
                self.output_bytes += state.process_block(
                    &[],
                    Some(&zero_indexing),
                    expected,
                    &mut self.pcm_pending,
                    &self.chunks,
                );
            }
        }

        if !self.pcm_pending.is_empty() {
            self.output_bytes += self.pcm_pending.len();
            let _ = self.chunks.send(self.pcm_pending);
        }
        tracing::debug!(
            job_id = self.job_id,
            output_bytes = self.output_bytes,
            "audio capture finished"
        );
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

fn push_pcm(samples: &[f32], pcm_pending: &mut Vec<u8>, chunks: &UnboundedSender<Chunk>) -> usize {
    pcm_pending.extend(samples.iter().copied().flat_map(sample_to_le_bytes));
    drain_pcm(pcm_pending, chunks)
}

fn drain_pcm(pcm_pending: &mut Vec<u8>, chunks: &UnboundedSender<Chunk>) -> usize {
    let mut sent = 0;
    while pcm_pending.len() >= CHUNK_BYTES {
        let chunk: Chunk = pcm_pending.drain(..CHUNK_BYTES).collect();
        sent += chunk.len();
        let _ = chunks.send(chunk);
    }
    sent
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
        CHUNK_BYTES, Chunk, Converter, Error, LoopbackPad, Mode, RawEvent, Source, SpeechDetector,
        WAV_HEADER, has_speech, level, run_converter, to_pcm, wav,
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
        let mut converter = Converter::new(1, 48_000, 1, tx).expect("valid converter");
        let input = sine_wave(48_000, 4_320, 440.0, 0.5);
        for block in input.chunks(480) {
            converter.push(block);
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
        let mut converter = Converter::new(1, 48_000, 2, tx).expect("valid converter");
        // 100 ms silence followed by 99 ms tone in stereo, verifying downmix and tail flush.
        let mut mono = vec![0.0; 4_800];
        mono.extend(sine_wave(48_000, 4_752, 440.0, 0.5));
        let stereo: Vec<f32> = mono.into_iter().flat_map(|s| [s, s]).collect();

        for block in stereo.chunks(960) {
            converter.push(block);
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
        let mut converter = Converter::new(1, 16_000, 1, tx).expect("valid converter");
        assert!(matches!(converter.mode, Mode::Passthrough));

        let input = sine_wave(16_000, 2_000, 440.0, 0.6);
        converter.push(&input[..500]);
        converter.push(&input[500..1_600]);
        converter.push(&input[1_600..]);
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
            let mut cancel = Converter::new(1, rate, 2, tx).expect("valid converter");
            let opposite: Vec<f32> = mono.iter().flat_map(|&s| [s, -s]).collect();
            cancel.push(&opposite);
            cancel.finish();
            let cancelled = collect_chunks(rx).concat();
            assert_eq!(cancelled.len(), CHUNK_BYTES);
            assert_eq!(peak_pcm_amplitude(&cancelled), 0);

            let (tx, rx) = unbounded_channel();
            let mut single = Converter::new(1, rate, 2, tx).expect("valid converter");
            let left_only: Vec<f32> = mono.iter().flat_map(|&s| [s, 0.0]).collect();
            single.push(&left_only);
            single.finish();
            let halved = collect_chunks(rx).concat();
            assert_eq!(halved.len(), CHUNK_BYTES);

            if rate == 16_000 {
                let expected: Vec<f32> = mono.iter().map(|&s| s * 0.5).collect();
                assert_eq!(halved, to_pcm(&expected));
            } else {
                let (tx, rx) = unbounded_channel();
                let mut dual = Converter::new(1, rate, 2, tx).expect("valid converter");
                let both: Vec<f32> = mono.iter().flat_map(|&s| [s, s]).collect();
                dual.push(&both);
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
        let mut converter = Converter::new(1, 44_100, 1, tx).expect("valid 44.1 kHz converter");
        // 100 ms silence + 5,590 frames (~126.8 ms) of tone = 10,000 frames, leaving a partial tail
        // block for finish().
        let mut input = vec![0.0; 4_410];
        input.extend(sine_wave(44_100, 5_590, 440.0, 0.5));
        for block in input.chunks(512) {
            converter.push(block);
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
        let converter = Converter::new(1, 16_000, 1, chunks_tx).expect("valid converter");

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
        let converter = Converter::new(1, 16_000, 1, chunks_tx).expect("valid converter");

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
        let converter = Converter::new(1, 48_000, 1, chunks_tx).expect("48 kHz converter");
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

        let chunks = collect_chunks(chunks_rx);
        // 1 initial silent + 1 audible + 3 padded = 5 × 100 ms chunks (approx, accounting for FFT delay).
        assert!(
            chunks.len() >= 4 && chunks.len() <= 6,
            "expected bounded trailing silence flush, got {} chunks",
            chunks.len()
        );
        assert!(chunks.iter().any(|c| level(c) > 0.2));
    }
}
