//! Microphone capture as 16 kHz mono 16-bit PCM, the format the Gemini Live API expects.

use cpal::traits::{DeviceTrait as _, HostTrait as _, StreamTrait as _};
use cpal::{FromSample, SampleFormat, SizedSample, Stream, StreamConfig};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler as _};
use tokio::sync::mpsc::UnboundedSender;

const SAMPLE_RATE: usize = 16_000;

/// 16-bit mono at [`SAMPLE_RATE`].
pub const BYTES_PER_SECOND: usize = SAMPLE_RATE * 2;
/// Bytes in 100 ms of audio, the chunk size Gemini recommends.
pub const CHUNK_BYTES: usize = BYTES_PER_SECOND / 10;

/// Little-endian PCM bytes, about 100 ms of audio.
pub type Chunk = Vec<u8>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("microphone not found; pick one in Settings")]
    NoDevice,
    #[error("microphone unavailable: {0}")]
    Device(#[from] cpal::Error),
    #[error("microphone sample format {0} isn't supported")]
    Format(SampleFormat),
    #[error("can't convert the microphone's sample rate: {0}")]
    Resampler(#[from] rubato::ResamplerConstructionError),
}

/// Input devices as `(id, name)` pairs, for the settings picker.
pub fn microphones() -> Result<Vec<(String, String)>, Error> {
    Ok(cpal::default_host()
        .input_devices()?
        .filter_map(|device| {
            let id = device.id().ok()?.to_string();
            Some((id, device.description().ok()?.name().to_owned()))
        })
        .collect())
}

/// Records until dropped. Dropping it closes the chunk channel.
pub struct Recorder {
    _stream: Stream,
}

impl Recorder {
    /// `microphone` is an id from [`microphones`], or empty for the system default.
    pub fn start(microphone: &str, chunks: UnboundedSender<Chunk>) -> Result<Self, Error> {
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
        let supported = device.default_input_config()?;
        let channels = usize::from(supported.channels());
        let channel_scale = 1.0 / f32::from(supported.channels());
        let rate = supported.sample_rate() as usize;

        // 100 ms input chunks match the chunk size Gemini recommends.
        let mut resampler = Fft::<f32>::new(rate, SAMPLE_RATE, rate / 10, 1, FixedSync::Input)?;
        let mut mono = Vec::with_capacity(rate / 5);
        let mut buffer = vec![0.0; resampler.output_frames_max()];

        let on_samples = move |samples: &[f32]| {
            mono.extend(
                samples
                    .chunks_exact(channels)
                    .map(|frame| frame.iter().sum::<f32>() * channel_scale),
            );
            while mono.len() >= resampler.input_frames_next() {
                let needed = resampler.input_frames_next();
                let input = InterleavedSlice::new(&mono[..needed], 1, needed)
                    .expect("slice holds exactly `needed` mono frames");
                let capacity = buffer.len();
                let mut output = InterleavedSlice::new_mut(&mut buffer, 1, capacity)
                    .expect("buffer sized by output_frames_max");
                let (_, produced) = resampler
                    .process_into_buffer(&input, &mut output, None)
                    .expect("buffers sized by the resampler");
                chunks.send(to_pcm(&buffer[..produced])).ok();
                mono.drain(..needed);
            }
        };

        let config = supported.config();
        let stream = match supported.sample_format() {
            SampleFormat::F32 => build::<f32>(&device, config, on_samples)?,
            SampleFormat::I16 => build::<i16>(&device, config, on_samples)?,
            other => return Err(Error::Format(other)),
        };
        stream.play()?;
        Ok(Self { _stream: stream })
    }
}

fn build<T>(
    device: &cpal::Device,
    config: StreamConfig,
    mut on_samples: impl FnMut(&[f32]) + Send + 'static,
) -> Result<Stream, cpal::Error>
where
    T: SizedSample,
    f32: FromSample<T>,
{
    let mut converted = Vec::new();
    device.build_input_stream(
        config,
        move |data: &[T], _: &_| {
            converted.clear();
            converted.extend(data.iter().map(|&s| s.to_sample::<f32>()));
            on_samples(&converted);
        },
        |err| tracing::error!("microphone stream failed: {err}"),
        None,
    )
}

#[allow(clippy::cast_possible_truncation)] // clamped to the i16 range first
fn to_pcm(samples: &[f32]) -> Chunk {
    samples
        .iter()
        .flat_map(|s| ((s.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16).to_le_bytes())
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
    use super::{WAV_HEADER, to_pcm, wav};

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
}
