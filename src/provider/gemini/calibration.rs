//! Phase 2 offline replay and calibration harness for live captions.
//!
//! Keeps local WAV fixtures out of git and lets us compare raw loopback capture against the
//! Phase 3 prototype leveler on identical native-rate recordings across real Gemini Live runs.

use std::f32::consts::{SQRT_2, TAU};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use tokio::sync::mpsc;

use super::captions::{DeliveryStats, stream_captions_with_stats};
use super::test_support::install_crypto_provider;
use super::{TRANSLATE_MODEL, ws};
use crate::audio::{
    self, CHUNK_BYTES, convert_loopback_for_test, float_to_pcm_for_test,
    resample_to_16k_mono_for_test,
};
use crate::keys::{self, ApiKey};
use crate::provider::{CaptionAudio, CaptionMode, CaptionRequest, CaptionUpdate};

const TARGET_DBFS: f32 = -20.0;
const MIN_GAIN_DB: f32 = -12.0;
const MAX_GAIN_DB: f32 = 30.0;
const GATE_DBFS: f32 = -60.0;
const ATTACK_SECS: f32 = 0.1;
const RELEASE_SECS: f32 = 1.5;
const GATE_TRANSITION_SECS: f32 = 0.2;
const LIMITER_CEILING: f32 = 0.9;
const WINDOW_SAMPLES: usize = CHUNK_BYTES / 2;
const RAW_AUDIBLE_DBFS: f32 = -47.5;

#[derive(Debug, Clone)]
struct WavAudio {
    sample_rate: u32,
    channels: u16,
    /// Interleaved normalized float samples in `-1.0..=1.0`.
    samples: Vec<f32>,
}

impl WavAudio {
    fn duration_secs(&self) -> f64 {
        let frames = self.samples.len() / usize::from(self.channels.max(1));
        #[allow(clippy::cast_precision_loss, reason = "fixture durations fit f64")]
        let secs = frames as f64 / f64::from(self.sample_rate.max(1));
        secs
    }

    fn raw_mono_stats(&self) -> (f32, f32) {
        let ch = usize::from(self.channels.max(1));
        let scale = 1.0 / f32::from(self.channels.max(1));
        let mut sum_sq = 0.0_f64;
        let mut peak = 0.0_f32;
        let mut frames = 0_u64;
        for frame in self.samples.chunks_exact(ch) {
            let mono = frame.iter().sum::<f32>() * scale;
            let s = f64::from(mono);
            sum_sq += s * s;
            peak = peak.max(mono.abs());
            frames += 1;
        }
        if frames == 0 || sum_sq <= 0.0 {
            return (f32::NEG_INFINITY, 0.0);
        }
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            reason = "fixture frame counts fit f64 and dBFS fits f32"
        )]
        let rms = (10.0 * (sum_sq / frames as f64).log10()) as f32;
        (rms, peak)
    }
}

/// Writes an IEEE 32-bit float WAV (format tag 3), preserving full dynamic range below -50 dBFS.
fn write_float_wav(path: &Path, audio: &WavAudio) -> std::io::Result<()> {
    let data_bytes = u32::try_from(audio.samples.len() * 4).expect("fixture fits 32-bit WAV");
    let block_align = audio.channels * 4;
    let byte_rate = audio.sample_rate * u32::from(block_align);
    let mut out = Vec::with_capacity(44 + audio.samples.len() * 4);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16_u32.to_le_bytes());
    out.extend_from_slice(&3_u16.to_le_bytes()); // IEEE float
    out.extend_from_slice(&audio.channels.to_le_bytes());
    out.extend_from_slice(&audio.sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&32_u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &sample in &audio.samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, out)
}

/// Reads either 32-bit IEEE float WAV (tag 3) or 16-bit PCM WAV (tag 1).
fn read_wav(path: &Path) -> Result<WavAudio, String> {
    let bytes = fs::read(path).map_err(|err| format!("read {}: {err}", path.display()))?;
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }
    let mut offset = 12usize;
    let mut format_tag = 0_u16;
    let mut channels = 0_u16;
    let mut sample_rate = 0_u32;
    let mut bits_per_sample = 0_u16;
    let mut data_slice: Option<&[u8]> = None;

    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes(
            bytes[offset + 4..offset + 8]
                .try_into()
                .expect("4-byte chunk size"),
        ) as usize;
        let body_start = offset + 8;
        let body_end = body_start.saturating_add(size).min(bytes.len());
        let body = &bytes[body_start..body_end];
        if id == b"fmt " && body.len() >= 16 {
            format_tag = u16::from_le_bytes([body[0], body[1]]);
            channels = u16::from_le_bytes([body[2], body[3]]);
            sample_rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
            bits_per_sample = u16::from_le_bytes([body[14], body[15]]);
            if format_tag == 0xFFFE && body.len() >= 26 {
                format_tag = u16::from_le_bytes([body[24], body[25]]);
            }
        } else if id == b"data" {
            data_slice = Some(body);
        }
        offset = body_end + (size % 2);
    }

    if channels == 0 || sample_rate == 0 {
        return Err("WAV has zero channels or sample rate".into());
    }
    let data = data_slice.ok_or_else(|| "WAV missing data chunk".to_owned())?;
    let samples = match (format_tag, bits_per_sample) {
        (3, 32) => data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&chunk| f32::from_le_bytes(chunk))
            .collect(),
        (1, 16) => data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&chunk| f32::from(i16::from_le_bytes(chunk)) / f32::from(i16::MAX))
            .collect(),
        _ => {
            return Err(format!(
                "unsupported WAV format tag {format_tag} ({bits_per_sample}-bit)"
            ));
        }
    };
    Ok(WavAudio {
        sample_rate,
        channels,
        samples,
    })
}

#[derive(Debug, Clone, Copy)]
struct LevelerStats {
    min_gain_db: f32,
    max_gain_db: f32,
    limited_samples: u64,
}

/// Phase 2 prototype leveler matching the Phase 3 starting specification:
/// - 100 ms RMS windows on 16 kHz mono float before i16 quantization
/// - -20 dBFS target, -12 to +30 dB gain, ~100 ms attack / 1.5 s release
/// - Below -60 dBFS raw: hold gain estimate and smoothly move applied gain toward unity
/// - Soft peak limiter with 0.9 ceiling
struct PrototypeLeveler {
    held_gain_db: f32,
    gate_blend: f32,
    applied_gain_db: f32,
    min_gain_db: f32,
    max_gain_db: f32,
    limited_samples: u64,
}

impl PrototypeLeveler {
    fn new() -> Self {
        Self {
            held_gain_db: 0.0,
            gate_blend: 0.0,
            applied_gain_db: 0.0,
            min_gain_db: f32::INFINITY,
            max_gain_db: f32::NEG_INFINITY,
            limited_samples: 0,
        }
    }

    fn process_block(&mut self, samples: &mut [f32]) {
        if samples.is_empty() {
            return;
        }
        #[allow(clippy::cast_precision_loss, reason = "block length <= 1600 samples")]
        let dt = samples.len() as f32 / 16_000.0;
        let sum_sq: f64 = samples
            .iter()
            .map(|&s| {
                let d = f64::from(s);
                d * d
            })
            .sum();
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            reason = "block length fits f64 and dBFS fits f32"
        )]
        let raw_dbfs = if sum_sq <= 0.0 {
            f32::NEG_INFINITY
        } else {
            (10.0 * (sum_sq / samples.len() as f64).log10()) as f32
        };

        let gate_alpha = 1.0 - (-dt / GATE_TRANSITION_SECS).exp();
        if raw_dbfs >= GATE_DBFS {
            let desired_db = (TARGET_DBFS - raw_dbfs).clamp(MIN_GAIN_DB, MAX_GAIN_DB);
            let tau = if desired_db < self.held_gain_db {
                ATTACK_SECS
            } else {
                RELEASE_SECS
            };
            let alpha = 1.0 - (-dt / tau).exp();
            self.held_gain_db += alpha * (desired_db - self.held_gain_db);
            self.gate_blend += gate_alpha * (1.0 - self.gate_blend);
        } else {
            // Below -60 dBFS: hold the gain estimate and smoothly blend applied gain to unity.
            self.gate_blend += gate_alpha * (0.0 - self.gate_blend);
        }

        let start_gain_db = self.applied_gain_db;
        let end_gain_db = self.held_gain_db * self.gate_blend;
        self.applied_gain_db = end_gain_db;

        self.min_gain_db = self.min_gain_db.min(end_gain_db);
        self.max_gain_db = self.max_gain_db.max(end_gain_db);

        let start_lin = db_to_linear(start_gain_db);
        let end_lin = db_to_linear(end_gain_db);
        let len = samples.len();
        for (idx, sample) in samples.iter_mut().enumerate() {
            #[allow(clippy::cast_precision_loss, reason = "sample index <= 1600")]
            let frac = (idx + 1) as f32 / len as f32;
            let gain = start_lin + (end_lin - start_lin) * frac;
            let boosted = *sample * gain;
            if boosted.abs() > LIMITER_CEILING {
                self.limited_samples += 1;
                let headroom = 1.0 - LIMITER_CEILING;
                let excess = (boosted.abs() - LIMITER_CEILING) / headroom;
                *sample = boosted.signum() * (LIMITER_CEILING + headroom * excess.tanh());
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

fn build_raw_and_leveled_streams(
    audio: &WavAudio,
) -> (Vec<CaptionAudio>, Vec<CaptionAudio>, LevelerStats) {
    let raw_chunks =
        convert_loopback_for_test(audio.sample_rate as usize, audio.channels, &audio.samples);
    let raw_stream: Vec<CaptionAudio> = raw_chunks
        .iter()
        .map(|chunk| CaptionAudio {
            pcm: chunk.pcm.clone(),
            audible: chunk.has_real_audio && chunk.raw_dbfs >= RAW_AUDIBLE_DBFS,
        })
        .collect();

    let mut mono_16k =
        resample_to_16k_mono_for_test(audio.sample_rate as usize, audio.channels, &audio.samples);
    let mut leveler = PrototypeLeveler::new();
    let mut leveled_stream = Vec::with_capacity(raw_chunks.len());
    for (idx, block) in mono_16k.chunks_mut(WINDOW_SAMPLES).enumerate() {
        leveler.process_block(block);
        let audible = raw_chunks
            .get(idx)
            .is_some_and(|c| c.has_real_audio && c.raw_dbfs >= RAW_AUDIBLE_DBFS);
        leveled_stream.push(CaptionAudio {
            pcm: float_to_pcm_for_test(block),
            audible,
        });
    }
    (raw_stream, leveled_stream, leveler.stats())
}

fn generate_hiss(rate: u32, channels: u16, secs: usize, target_dbfs: f32) -> WavAudio {
    let frames = rate as usize * secs;
    let mut state = 0x1234_5678_9abc_def0_u64;
    let mut mono = Vec::with_capacity(frames);
    let mut sum_sq = 0.0_f64;
    for _ in 0..frames {
        // xorshift64* deterministic white noise in [-1, 1].
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let bits = state.wrapping_mul(0x2545_f491_4f6c_dd1d);
        #[allow(clippy::cast_precision_loss, reason = "pseudo-random noise sample")]
        let sample = ((bits >> 40) as f32 / ((1_u32 << 23) as f32)) - 1.0;
        sum_sq += f64::from(sample) * f64::from(sample);
        mono.push(sample);
    }
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "fixture normalization fits f64/f32"
    )]
    let current_rms = (sum_sq / frames as f64).sqrt() as f32;
    let gain = db_to_linear(target_dbfs) / current_rms;
    let mut samples = Vec::with_capacity(frames * usize::from(channels));
    for sample in mono {
        let scaled = sample * gain;
        for _ in 0..channels {
            samples.push(scaled);
        }
    }
    WavAudio {
        sample_rate: rate,
        channels,
        samples,
    }
}

fn generate_crossing_ramp(rate: u32, channels: u16, secs: usize) -> WavAudio {
    let frames = rate as usize * secs;
    let mut samples = Vec::with_capacity(frames * usize::from(channels));
    for idx in 0..frames {
        #[allow(clippy::cast_precision_loss, reason = "fixture generation")]
        let t = idx as f32 / frames as f32;
        // Triangle envelope in dBFS: -75 -> -45 -> -75, crossing -60 dBFS twice.
        let triangle = 1.0 - (2.0 * t - 1.0).abs();
        let db = -75.0 + 30.0 * triangle;
        let amp = db_to_linear(db) * SQRT_2;
        #[allow(clippy::cast_precision_loss, reason = "fixture generation")]
        let s = amp * (TAU * 330.0 * idx as f32 / rate as f32).sin();
        for _ in 0..channels {
            samples.push(s);
        }
    }
    WavAudio {
        sample_rate: rate,
        channels,
        samples,
    }
}

fn load_probe_api_key() -> ApiKey {
    if let Ok(key) = std::env::var("TYPEAWAY_API_KEY")
        && !key.trim().is_empty()
    {
        return ApiKey::new(key.trim().to_owned());
    }
    let _ = keys::init();
    keys::load("gemini")
        .expect("read OS keychain")
        .expect("set TYPEAWAY_API_KEY or save a Gemini API key in Typeaway")
}

struct ReplayOutcome {
    stats: DeliveryStats,
    first_caption_ms: Option<u64>,
    transcript: String,
    result: Result<(), crate::provider::Error>,
}

async fn replay_chunks_realtime(
    request: &CaptionRequest,
    chunks: Vec<CaptionAudio>,
) -> ReplayOutcome {
    let (tx, rx) = mpsc::unbounded_channel();
    let started = Instant::now();
    let first_caption_ms = Arc::new(Mutex::new(None::<u64>));
    let archived = Arc::new(Mutex::new(String::new()));
    let current = Arc::new(Mutex::new(String::new()));

    let first_cb = Arc::clone(&first_caption_ms);
    let archived_cb = Arc::clone(&archived);
    let current_cb = Arc::clone(&current);

    let feeder = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        for chunk in chunks {
            interval.tick().await;
            if tx.send(chunk).is_err() {
                break;
            }
        }
        // Trailing 1.5 s silence matching LoopbackPad so VAD closes the final turn.
        for _ in 0..15 {
            interval.tick().await;
            if tx
                .send(CaptionAudio {
                    pcm: vec![0u8; CHUNK_BYTES],
                    audible: false,
                })
                .is_err()
            {
                break;
            }
        }
    });

    let (result, stats) = stream_captions_with_stats(
        ws::URL,
        request,
        rx,
        &move |update| match update {
            CaptionUpdate::Live { committed, interim } => {
                if (!committed.trim().is_empty() || !interim.trim().is_empty())
                    && let Ok(mut first) = first_caption_ms.lock()
                    && first.is_none()
                {
                    *first = Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
                }
                if let Ok(mut cur) = current_cb.lock() {
                    let combined = match (committed.trim(), interim.trim()) {
                        ("", i) => i.to_owned(),
                        (c, "") => c.to_owned(),
                        (c, i) => format!("{c} {i}"),
                    };
                    *cur = combined;
                }
            }
            CaptionUpdate::SegmentDone(seg) => {
                if let Ok(mut arch) = archived_cb.lock() {
                    if !arch.is_empty() && !seg.trim().is_empty() {
                        arch.push(' ');
                    }
                    arch.push_str(seg.trim());
                }
                if let Ok(mut cur) = current_cb.lock() {
                    cur.clear();
                }
            }
            CaptionUpdate::Notice(_) => {}
        },
        Duration::from_mins(9),
        Duration::from_secs(2),
    )
    .await;

    let _ = feeder.await;
    let arch = archived.lock().expect("lock").clone();
    let cur = current.lock().expect("lock").clone();
    let transcript = match (arch.trim(), cur.trim()) {
        ("", c) => c.to_owned(),
        (a, "") => a.to_owned(),
        (a, c) => format!("{a} {c}"),
    };
    ReplayOutcome {
        stats,
        first_caption_ms: *first_cb.lock().expect("lock"),
        transcript,
        result,
    }
}

fn build_capture_stream<T>(
    device: &cpal::Device,
    config: StreamConfig,
    tx: std::sync::mpsc::Sender<Vec<f32>>,
) -> Result<Stream, cpal::Error>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    device.build_input_stream(
        config,
        move |data: &[T], _: &_| {
            if !data.is_empty() {
                let _ = tx.send(data.iter().map(|&s| s.to_sample::<f32>()).collect());
            }
        },
        |_| {},
        None,
    )
}

#[test]
fn wav_float32_and_pcm16_round_trip() {
    let dir = std::env::temp_dir().join("typeaway-phase2-wav-test");
    let path = dir.join("roundtrip.wav");
    let original = generate_hiss(48_000, 2, 1, -55.0);
    write_float_wav(&path, &original).expect("write float wav");
    let loaded = read_wav(&path).expect("read float wav");
    assert_eq!(loaded.sample_rate, 48_000);
    assert_eq!(loaded.channels, 2);
    assert_eq!(loaded.samples.len(), original.samples.len());
    let (rms, _) = loaded.raw_mono_stats();
    assert!((rms - (-55.0)).abs() < 0.2, "got {rms} dBFS");

    let pcm_path = dir.join("pcm16.wav");
    let pcm = float_to_pcm_for_test(&[0.0, 0.5, -0.5, 0.25]);
    fs::write(&pcm_path, audio::wav(&pcm)).expect("write pcm16");
    let loaded_pcm = read_wav(&pcm_path).expect("read pcm16");
    assert_eq!(loaded_pcm.sample_rate, 16_000);
    assert_eq!(loaded_pcm.channels, 1);
    assert_eq!(loaded_pcm.samples.len(), 4);
    assert!((loaded_pcm.samples[1] - 0.5).abs() < 1e-3);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn prototype_leveler_handles_quiet_speech_hiss_silence_peaks_and_cutoff_crossing() {
    // Digital silence stays exact zero at unity.
    let mut silence = vec![0.0_f32; WINDOW_SAMPLES * 5];
    let mut leveler = PrototypeLeveler::new();
    for block in silence.chunks_mut(WINDOW_SAMPLES) {
        leveler.process_block(block);
    }
    assert!(silence.iter().all(|&s| s == 0.0));
    assert_eq!(leveler.stats().limited_samples, 0);

    // -45 dBFS speech is raised smoothly toward -20 dBFS without clipping.
    let quiet_wav = generate_hiss(16_000, 1, 5, -45.0);
    let mut quiet = quiet_wav.samples;
    let mut leveler = PrototypeLeveler::new();
    for block in quiet.chunks_mut(WINDOW_SAMPLES) {
        leveler.process_block(block);
    }
    let tail = &quiet[quiet.len() - WINDOW_SAMPLES..];
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "test RMS check"
    )]
    let tail_db = (10.0
        * (tail
            .iter()
            .map(|&s| f64::from(s) * f64::from(s))
            .sum::<f64>()
            / tail.len() as f64)
            .log10()) as f32;
    assert!(
        (-24.0..=-18.0).contains(&tail_db),
        "expected leveled -45 dBFS tail near -20 dBFS, got {tail_db}"
    );
    assert!(leveler.stats().max_gain_db > 20.0);

    // -70 dBFS noise stays below -60 dBFS gate at unity (no gain boost).
    let sub_gate_wav = generate_hiss(16_000, 1, 3, -70.0);
    let mut sub_gate = sub_gate_wav.samples;
    let mut leveler = PrototypeLeveler::new();
    for block in sub_gate.chunks_mut(WINDOW_SAMPLES) {
        leveler.process_block(block);
    }
    assert!(leveler.stats().max_gain_db.abs() < 1e-4);

    // Peaks above 1.0 are softly limited below 1.0 and counted.
    let mut loud = vec![1.5_f32; WINDOW_SAMPLES];
    let mut leveler = PrototypeLeveler::new();
    leveler.process_block(&mut loud);
    assert!(loud.iter().all(|&s| s.abs() < 1.0));
    assert!(leveler.stats().limited_samples > 0);

    // Smooth crossing across -60 dBFS has no abrupt block-boundary jump.
    let crossing = generate_crossing_ramp(16_000, 1, 4);
    let mut ramped = crossing.samples;
    let mut leveler = PrototypeLeveler::new();
    for block in ramped.chunks_mut(WINDOW_SAMPLES) {
        leveler.process_block(block);
    }
    let max_step = ramped
        .windows(2)
        .map(|w| (w[1] - w[0]).abs())
        .fold(0.0_f32, f32::max);
    assert!(
        max_step < 0.08,
        "expected smooth transition across -60 dBFS cutoff, got max_step={max_step}"
    );
}

#[test]
#[ignore = "on-demand Phase 2 local synthetic fixture generator"]
#[allow(clippy::print_stdout, reason = "on-demand Phase 2 calibration report")]
fn phase2_generate_synthetic_fixtures() {
    let dir = std::env::var("TYPEAWAY_FIXTURES_DIR")
        .map_or_else(|_| PathBuf::from("target/phase2-fixtures"), PathBuf::from);
    let silence = WavAudio {
        sample_rate: 48_000,
        channels: 2,
        samples: vec![0.0_f32; 48_000 * 2 * 6],
    };
    let hiss = generate_hiss(48_000, 2, 8, -55.0);
    let crossing = generate_crossing_ramp(48_000, 2, 4);

    for (name, audio) in [
        ("digital_silence.wav", &silence),
        ("hiss_minus_55_dbfs.wav", &hiss),
        ("crossing_minus_60_dbfs.wav", &crossing),
    ] {
        let path = dir.join(name);
        write_float_wav(&path, audio).expect("write synthetic fixture");
        let (rms, peak) = audio.raw_mono_stats();
        println!(
            "wrote {} ({:.1}s, {}Hz {}ch, raw_rms={rms:.1} dBFS, raw_peak={peak:.5})",
            path.display(),
            audio.duration_secs(),
            audio.sample_rate,
            audio.channels
        );
    }
}

#[test]
#[ignore = "on-demand Phase 2 native-rate loopback recorder"]
#[allow(clippy::print_stdout, reason = "on-demand Phase 2 calibration report")]
fn phase2_record_loopback_fixture() {
    let out_path = PathBuf::from(
        std::env::var("TYPEAWAY_FIXTURE_PATH")
            .unwrap_or_else(|_| "target/phase2-fixtures/recorded_loopback.wav".into()),
    );
    let duration_secs: u64 = std::env::var("TYPEAWAY_DURATION_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(15);
    let output_id = std::env::var("TYPEAWAY_OUTPUT_DEVICE").unwrap_or_default();

    let host = cpal::default_host();
    let device = if output_id.is_empty() {
        host.default_output_device()
    } else {
        output_id.parse().ok().and_then(|id| host.device_by_id(&id))
    }
    .expect("output device found");
    let device_name = device
        .description()
        .map_or_else(|_| "unknown".into(), |d| d.name().to_owned());
    let supported = device
        .default_output_config()
        .expect("default output config");
    let config = supported.config();
    let (tx, rx) = std::sync::mpsc::channel::<Vec<f32>>();
    let stream = match supported.sample_format() {
        SampleFormat::I8 => build_capture_stream::<i8>(&device, config, tx),
        SampleFormat::I16 => build_capture_stream::<i16>(&device, config, tx),
        SampleFormat::I24 => build_capture_stream::<cpal::I24>(&device, config, tx),
        SampleFormat::I32 => build_capture_stream::<i32>(&device, config, tx),
        SampleFormat::I64 => build_capture_stream::<i64>(&device, config, tx),
        SampleFormat::U8 => build_capture_stream::<u8>(&device, config, tx),
        SampleFormat::U16 => build_capture_stream::<u16>(&device, config, tx),
        SampleFormat::U24 => build_capture_stream::<cpal::U24>(&device, config, tx),
        SampleFormat::U32 => build_capture_stream::<u32>(&device, config, tx),
        SampleFormat::U64 => build_capture_stream::<u64>(&device, config, tx),
        SampleFormat::F32 => build_capture_stream::<f32>(&device, config, tx),
        SampleFormat::F64 => build_capture_stream::<f64>(&device, config, tx),
        other => panic!("unsupported format {other}"),
    }
    .expect("build loopback stream");

    println!(
        "recording {duration_secs}s from '{device_name}' ({}Hz {}ch {:?})...",
        supported.sample_rate(),
        supported.channels(),
        supported.sample_format()
    );
    stream.play().expect("play stream");
    std::thread::sleep(Duration::from_secs(duration_secs));
    drop(stream);

    let mut samples = Vec::new();
    while let Ok(chunk) = rx.try_recv() {
        samples.extend(chunk);
    }
    let audio = WavAudio {
        sample_rate: supported.sample_rate(),
        channels: supported.channels(),
        samples,
    };
    write_float_wav(&out_path, &audio).expect("write fixture wav");
    let (rms, peak) = audio.raw_mono_stats();
    println!(
        "saved {} ({:.2}s, {} frames, raw_rms={rms:.2} dBFS, raw_peak={peak:.5})",
        out_path.display(),
        audio.duration_secs(),
        audio.samples.len() / usize::from(audio.channels.max(1))
    );
}

#[tokio::test]
#[ignore = "on-demand Phase 2 real-key raw vs leveled replay comparison"]
#[allow(clippy::print_stdout, reason = "on-demand Phase 2 calibration report")]
async fn phase2_compare_fixture() {
    install_crypto_provider();
    let fixture_path = PathBuf::from(
        std::env::var("TYPEAWAY_FIXTURE_PATH")
            .expect("set TYPEAWAY_FIXTURE_PATH to a local WAV fixture"),
    );
    let runs: usize = std::env::var("TYPEAWAY_RUNS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(3)
        .max(1);
    let mode_name = std::env::var("TYPEAWAY_MODE").unwrap_or_else(|_| "transcribe".into());
    let target_lang = std::env::var("TYPEAWAY_TARGET_LANG").unwrap_or_else(|_| "en".into());
    let languages: Vec<String> = std::env::var("TYPEAWAY_LANGUAGES")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();

    let key = load_probe_api_key();
    let audio = read_wav(&fixture_path).expect("load fixture wav");
    let (raw_rms, raw_peak) = audio.raw_mono_stats();
    let (raw_stream, leveled_stream, leveler_stats) = build_raw_and_leveled_streams(&audio);

    println!(
        "=== Phase 2 Replay: {} ({:.2}s, {}Hz {}ch, raw_rms={raw_rms:.2} dBFS, raw_peak={raw_peak:.5}) ===",
        fixture_path.display(),
        audio.duration_secs(),
        audio.sample_rate,
        audio.channels
    );
    println!(
        "mode={mode_name} target_lang={target_lang} runs={runs} leveler_gain=[{:.1}, {:.1}] dB limited_samples={}",
        leveler_stats.min_gain_db, leveler_stats.max_gain_db, leveler_stats.limited_samples
    );

    let mode = if mode_name.eq_ignore_ascii_case("translate") {
        CaptionMode::Translate {
            model: TRANSLATE_MODEL,
            target_language: target_lang,
        }
    } else {
        CaptionMode::Transcribe {
            languages,
            vocabulary: Vec::new(),
        }
    };
    let request = CaptionRequest { key, mode };

    for (label, stream) in [("RAW", raw_stream), ("LEVELED", leveled_stream)] {
        println!("\n--- {label} ({} chunks) ---", stream.len());
        for run in 1..=runs {
            let outcome = replay_chunks_realtime(&request, stream.clone()).await;
            let words = outcome.transcript.split_whitespace().count();
            println!(
                "[{label} run {run}/{runs}] ok={} words={words} first_ms={:?} ws_bytes={} rx={} vad={} interim={} final={} trans={} discarded={}",
                outcome.result.is_ok(),
                outcome.first_caption_ms,
                outcome.stats.ws_bytes_sent,
                outcome.stats.rx_messages,
                outcome.stats.vad_events,
                outcome.stats.interim_events,
                outcome.stats.final_events,
                outcome.stats.translation_events,
                outcome.stats.discarded_finals,
            );
            if let Err(err) = outcome.result {
                println!("  error: {err}");
            }
            println!("  text: {}", outcome.transcript);
        }
    }
}
