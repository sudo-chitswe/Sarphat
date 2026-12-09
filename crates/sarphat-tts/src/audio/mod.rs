//! Joining segments with pauses, WAV I/O, MP3 with ID3 tags (`sarphat/audio/export.py`).

pub mod mp3;
pub mod npy;
pub mod player;
pub mod stretch;
pub mod voice_clip;

pub use player::{Output, SegmentPlayer};
pub use stretch::time_stretch;

pub use mp3::{chapter_file_name, safe_file_name, write_mp3, ChapterMark, Mp3Writer, Tags};

use std::path::Path;

/// Concatenate (samples, pause-after seconds) pieces; no trailing pause.
pub fn join<'a>(pieces: impl IntoIterator<Item = (&'a [f32], f64)>, sample_rate: u32) -> Vec<f32> {
    let mut out = Vec::new();
    let mut pending = 0usize;
    let mut first = true;
    for (samples, pause) in pieces {
        if !first && pending > 0 {
            out.resize(out.len() + pending, 0.0);
        }
        first = false;
        out.extend_from_slice(samples);
        pending = (pause * sample_rate as f64).round_ties_even() as usize;
    }
    out
}

/// numpy `(clip(x, -1, 1) * 32767).astype("<i2")`.
pub fn to_pcm16(x: f32) -> i16 {
    (x.clamp(-1.0, 1.0) * 32767.0) as i16
}

pub fn write_wav(path: &Path, samples: &[f32], sample_rate: u32) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let spec =
        hound::WavSpec { channels: 1, sample_rate, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut w = hound::WavWriter::create(path, spec).map_err(std::io::Error::other)?;
    for &s in samples {
        w.write_sample(to_pcm16(s)).map_err(std::io::Error::other)?;
    }
    w.finalize().map_err(std::io::Error::other)
}

/// Mono f32 samples and the sample rate (channels averaged).
pub fn read_wav(path: &Path) -> std::io::Result<(Vec<f32>, u32)> {
    let mut r = hound::WavReader::open(path).map_err(std::io::Error::other)?;
    let spec = r.spec();
    let data: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => r.samples::<f32>().collect::<Result<_, _>>(),
        hound::SampleFormat::Int => {
            let max = (1i64 << (spec.bits_per_sample - 1)) as f32;
            r.samples::<i32>().map(|s| s.map(|v| v as f32 / max)).collect::<Result<_, _>>()
        }
    }
    .map_err(std::io::Error::other)?;
    let ch = spec.channels.max(1) as usize;
    let mono = if ch == 1 { data } else { data.chunks(ch).map(|c| c.iter().sum::<f32>() / ch as f32).collect() };
    Ok((mono, spec.sample_rate))
}

/// Linear resampling (only for the rare runtime that does not output the model rate).
pub fn resample_linear(x: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || x.is_empty() {
        return x.to_vec();
    }
    let n = (x.len() as u64 * to as u64 / from as u64) as usize;
    (0..n)
        .map(|i| {
            let pos = i as f64 * from as f64 / to as f64;
            let k = pos.floor() as usize;
            let f = (pos - k as f64) as f32;
            let a = x[k.min(x.len() - 1)];
            let b = x[(k + 1).min(x.len() - 1)];
            a + (b - a) * f
        })
        .collect()
}

/// Rank fallback cpal devices when the default device cannot be opened.
/// On Linux with PipeWire-Pulse / PulseAudio (without `pipewire-alsa`), ALSA's
/// `default` often tries `dmix` and fails while `pipewire` or `pulse` works.
#[cfg(any(feature = "device", test))]
pub(crate) fn classify_fallback_device(driver: &str, name: &str) -> Option<u8> {
    if matches!(
        driver,
        "default"
            | "null"
            | "oss"
            | "jack"
            | "dmix"
            | "speex"
            | "lavrate"
            | "samplerate"
            | "speexrate"
            | "upmix"
            | "vdownmix"
            | "a52"
    ) || driver.starts_with("hw:")
        || driver.starts_with("dmix:")
        || driver.starts_with("surround")
        || driver.starts_with("usbstream:")
        || name.eq_ignore_ascii_case("default")
    {
        return None;
    }
    if driver == "pipewire" || name.eq_ignore_ascii_case("PipeWire Sound Server") {
        Some(0)
    } else if driver == "pulse" || name.eq_ignore_ascii_case("PulseAudio Sound Server") {
        Some(1)
    } else if driver == "sysdefault" || driver.starts_with("sysdefault:") {
        Some(2)
    } else if driver.starts_with("plughw:") {
        Some(3)
    } else if driver.starts_with("front:") || driver.starts_with("default:") {
        Some(4)
    } else {
        Some(5)
    }
}

#[cfg(feature = "device")]
pub(crate) fn open_with_fallback<T, I>(
    default: Option<cpal::Device>,
    devices: impl FnOnce() -> I,
    missing_msg: &str,
    mut open: impl FnMut(&cpal::Device) -> Result<T, String>,
) -> Result<T, String>
where
    I: Iterator<Item = cpal::Device>,
{
    use cpal::traits::DeviceTrait;
    let mut first_err: Option<String> = None;
    if let Some(dev) = default {
        match open(&dev) {
            Ok(v) => return Ok(v),
            Err(e) => first_err = Some(e),
        }
    }
    let mut candidates: Vec<(u8, cpal::Device)> = devices()
        .filter_map(|d| {
            let desc = d.description().ok()?;
            classify_fallback_device(desc.driver().unwrap_or(""), desc.name()).map(|p| (p, d))
        })
        .collect();
    candidates.sort_by_key(|(p, _)| *p);
    let mut last_err = None;
    for (_, dev) in candidates {
        match open(&dev) {
            Ok(v) => return Ok(v),
            Err(e) => last_err = Some(e),
        }
    }
    Err(first_err.or(last_err).unwrap_or_else(|| missing_msg.into()))
}

#[cfg(test)]
mod tests {
    use super::classify_fallback_device;

    #[test]
    fn fallback_device_order_prefers_sound_servers_and_skips_virtual_sinks() {
        assert_eq!(classify_fallback_device("default", "Default Audio Device"), None);
        assert_eq!(classify_fallback_device("null", "Discard all samples"), None);
        assert_eq!(classify_fallback_device("dmix:CARD=Generic,DEV=3", "dmix"), None);
        assert_eq!(classify_fallback_device("hw:CARD=Generic_1,DEV=0", "hw"), None);
        assert_eq!(classify_fallback_device("pipewire", "PipeWire Sound Server"), Some(0));
        assert_eq!(classify_fallback_device("pulse", "PulseAudio Sound Server"), Some(1));
        assert_eq!(classify_fallback_device("sysdefault:CARD=Generic_1", "HD-Audio Generic"), Some(2));
        assert_eq!(classify_fallback_device("plughw:CARD=Generic_1,DEV=0", "HD-Audio Generic"), Some(3));
    }
}
