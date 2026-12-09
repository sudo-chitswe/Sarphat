//! User voice clips for Howard cloning (port of `sarphat/audio/voice_clip.py`):
//! load (WAV/MP3/FLAC/OGG/M4A…), trim to 5–15 s, resample to 24 kHz mono,
//! normalize; or record from the microphone.

use super::write_wav;
use sarphat_core::paths;
use std::path::{Path, PathBuf};

pub const TARGET_SR: u32 = 24000;
pub const MIN_SECONDS: f64 = 5.0;
pub const MAX_SECONDS: f64 = 15.0;

/// Passages to read aloud while recording: plain everyday Burmese, about 10 s each.
/// One sentence per line, shown as given.
pub const READING_PASSAGES: [&str; 3] = [
    "ဒီနေ့ ရာသီဥတု သာယာပါတယ်။\nစာအုပ်ဖတ်ရတာ စိတ်ချမ်းသာစရာ ကောင်းပါတယ်။\nကိုယ့်အသံနဲ့ ပုံပြင်တွေ ပြန်ဖတ်ပြနိုင်ဖို့\nအခု အသံသွင်းနေပါတယ်။",
    "မနက်စောစော လမ်းလျှောက်ရတာ\nကျန်းမာရေးအတွက် ကောင်းပါတယ်။\nလမ်းဘေးမှာ ပန်းပင်တွေ ပွင့်နေပြီး\nလေညင်းလေးလည်း တိုက်နေပါတယ်။",
    "ညနေခင်းမှာ မိသားစုနဲ့ အတူ\nထမင်းစားရတာ ပျော်စရာပါ။\nပြီးရင် လက်ဖက်ရည်သောက်ရင်း\nနေ့စဉ်ဖြစ်ရပ်တွေကို ပြောကြပါတယ်။",
];

/// The same kind of passages in plain everyday English, for people who would
/// rather record in English.
pub const ENGLISH_READING_PASSAGES: [&str; 3] = [
    "The weather is lovely today.\nReading a good book always makes me happy.\nI am recording my voice right now\nso that I can read stories aloud in my own voice.",
    "An early morning walk\nis good for your health.\nFlowers are blooming along the road,\nand a gentle breeze is blowing.",
    "In the evening, we have dinner\ntogether as a family.\nAfterwards, over a cup of tea,\nwe talk about everything that happened that day.",
];

/// Passage `index` (wrapping) in Burmese, or in English when `english`.
pub fn reading_passage(english: bool, index: usize) -> &'static str {
    let list: &[&str] = if english { &ENGLISH_READING_PASSAGES } else { &READING_PASSAGES };
    list[index % list.len()]
}

fn trim_silence(x: &[f32], sr: u32, threshold: f32) -> &[f32] {
    if x.is_empty() {
        return x;
    }
    let win = (sr as usize / 50).max(1);
    // Moving average of |x| centred like np.convolve(mode="same").
    let mut prefix = Vec::with_capacity(x.len() + 1);
    prefix.push(0.0f64);
    for v in x {
        prefix.push(prefix.last().unwrap() + v.abs() as f64);
    }
    let half = (win - 1) / 2;
    let env: Vec<f64> = (0..x.len())
        .map(|i| {
            let a = (i + half + 1).saturating_sub(win);
            let b = (i + half + 1).min(x.len());
            (prefix[b] - prefix[a]) / win as f64
        })
        .collect();
    let max = env.iter().cloned().fold(0.0, f64::max).max(1e-6);
    let limit = threshold as f64 * max;
    let first = env.iter().position(|&e| e > limit);
    let last = env.iter().rposition(|&e| e > limit);
    match (first, last) {
        (Some(a), Some(b)) => &x[a.saturating_sub(win)..(b + win).min(x.len())],
        _ => x,
    }
}

/// Band-limited resampling (Kaiser-windowed sinc). Offline only: voice clips.
pub fn resample(x: &[f32], from: u32, to: u32) -> Vec<f32> {
    if from == to || x.is_empty() {
        return x.to_vec();
    }
    let ratio = to as f64 / from as f64;
    let cutoff = ratio.min(1.0) * 0.95;
    const ZEROS: f64 = 24.0;
    let half = (ZEROS / cutoff).ceil() as i64;
    let beta = 8.6;
    let i0b = bessel_i0(beta);
    let n_out = (x.len() as f64 * ratio).round() as usize;
    (0..n_out)
        .map(|j| {
            let t = j as f64 / ratio;
            let c = t.floor() as i64;
            let mut acc = 0.0;
            for k in (c - half + 1)..=(c + half) {
                if k < 0 || k as usize >= x.len() {
                    continue;
                }
                let d = t - k as f64;
                let u = d / (half as f64);
                if u.abs() >= 1.0 {
                    continue;
                }
                let w = bessel_i0(beta * (1.0 - u * u).sqrt()) / i0b;
                let arg = std::f64::consts::PI * d * cutoff;
                let sinc = if arg.abs() < 1e-12 { 1.0 } else { arg.sin() / arg };
                acc += x[k as usize] as f64 * cutoff * sinc * w;
            }
            acc as f32
        })
        .collect()
}

fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, q) = (1.0, 1.0, x * x / 4.0);
    for k in 1..50 {
        term *= q / (k * k) as f64;
        sum += term;
        if term < 1e-12 * sum {
            break;
        }
    }
    sum
}

/// Mono samples at `sr` → a 24 kHz clip, silence trimmed, at most 15 s, peak 0.9.
pub fn prepare(samples: &[f32], sr: u32) -> Vec<f32> {
    let x = resample(samples, sr, TARGET_SR);
    let mut x = trim_silence(&x, TARGET_SR, 0.02).to_vec();
    x.truncate((MAX_SECONDS * TARGET_SR as f64) as usize);
    let peak = x.iter().fold(0.0f32, |m, v| m.max(v.abs()));
    if peak > 0.0 {
        let g = 0.9 / peak;
        x.iter_mut().for_each(|v| *v *= g);
    }
    x
}

/// Decode any file symphonia can read to mono samples and its sample rate.
pub fn decode(path: &Path) -> Result<(Vec<f32>, u32), String> {
    use symphonia::core::audio::SampleBuffer;
    use symphonia::core::codecs::DecoderOptions;
    use symphonia::core::errors::Error;
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::probe::Hint;

    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
        .map_err(|e| e.to_string())?;
    let mut format = probed.format;
    let track = format.default_track().ok_or("no audio track")?.clone();
    let mut dec = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| e.to_string())?;
    let mut sr = track.codec_params.sample_rate.unwrap_or(0);
    let mut out = Vec::new();
    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(Error::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(Error::ResetRequired) => break,
            Err(e) => return Err(e.to_string()),
        };
        if packet.track_id() != track.id {
            continue;
        }
        let decoded = match dec.decode(&packet) {
            Ok(d) => d,
            Err(Error::DecodeError(_)) => continue,
            Err(e) => return Err(e.to_string()),
        };
        let spec = *decoded.spec();
        sr = spec.rate;
        let ch = spec.channels.count().max(1);
        let mut buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        buf.copy_interleaved_ref(decoded);
        out.extend(buf.samples().chunks(ch).map(|f| f.iter().sum::<f32>() / ch as f32));
    }
    if sr == 0 {
        return Err("unknown sample rate".into());
    }
    Ok((out, sr))
}

/// Formats symphonia can't read: afconvert (macOS) or ffmpeg on PATH.
fn convert_to_wav(src: &Path, dst: &Path) -> bool {
    let mut cmds: Vec<Vec<String>> = Vec::new();
    let s = src.to_string_lossy().into_owned();
    let d = dst.to_string_lossy().into_owned();
    if cfg!(target_os = "macos") {
        cmds.push(vec![
            "afconvert".into(),
            "-f".into(),
            "WAVE".into(),
            "-d".into(),
            "LEI16".into(),
            s.clone(),
            d.clone(),
        ]);
    }
    cmds.push(
        ["ffmpeg", "-nostdin", "-loglevel", "error", "-y", "-i", &s, "-ac", "1", &d]
            .iter()
            .map(|x| x.to_string())
            .collect(),
    );
    cmds.into_iter().any(|c| {
        std::process::Command::new(&c[0])
            .args(&c[1..])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    })
}

pub fn load_file(path: &Path) -> Result<Vec<f32>, String> {
    let (data, sr) = match decode(path) {
        Ok(v) => v,
        Err(_) => {
            let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
            let wav = tmp.path().join("clip.wav");
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if !convert_to_wav(path, &wav) {
                return Err(format!(
                    "Can't read {name}. Use a WAV, MP3, FLAC or OGG file, or install ffmpeg to open other formats."
                ));
            }
            decode(&wav)?
        }
    };
    Ok(prepare(&data, sr))
}

fn slug(name: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
            out.push(c);
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    let s = out.trim_matches('-').to_lowercase();
    if s.is_empty() {
        "voice".into()
    } else {
        s
    }
}

pub fn save_user_voice(model_id: &str, name: &str, samples: &[f32], transcript: &str) -> Result<PathBuf, String> {
    if (samples.len() as f64) < MIN_SECONDS * TARGET_SR as f64 * 0.6 {
        return Err(format!("The clip is too short — use at least {} seconds of speech.", MIN_SECONDS as u32));
    }
    let folder = paths::voices_dir().join(model_id);
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let stem = format!("{}-{now}", slug(name));
    let wav = folder.join(format!("{stem}.wav"));
    write_wav(&wav, samples, TARGET_SR).map_err(|e| e.to_string())?;
    std::fs::write(folder.join(format!("{stem}.name")), name).map_err(|e| e.to_string())?;
    if !transcript.is_empty() {
        let t = transcript.split_whitespace().collect::<Vec<_>>().join(" ");
        std::fs::write(folder.join(format!("{stem}.txt")), t).map_err(|e| e.to_string())?;
    }
    Ok(wav)
}

pub fn remove_user_voice(model_id: &str, voice_id: &str) {
    let stem = voice_id.split_once(':').map(|(_, s)| s).unwrap_or(voice_id);
    let folder = paths::voices_dir().join(model_id);
    for ext in ["wav", "name", "txt"] {
        let _ = std::fs::remove_file(folder.join(format!("{stem}.{ext}")));
    }
}

#[cfg(feature = "device")]
pub use recorder::{input_devices, Recorder};

#[cfg(feature = "device")]
mod recorder {
    use super::{prepare, MAX_SECONDS};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc, Mutex};

    /// Names of the microphones and the system default's name.
    pub fn input_devices() -> (Vec<String>, String) {
        let host = cpal::default_host();
        let default = host.default_input_device().and_then(|d| d.description().ok()).map(|d| d.name().to_string());
        let mut names: Vec<String> = Vec::new();
        if let Ok(devs) = host.input_devices() {
            for d in devs {
                if let Ok(desc) = d.description() {
                    let n = desc.name().to_string();
                    if !names.contains(&n) {
                        names.push(n);
                    }
                }
            }
        }
        (names, default.unwrap_or_default())
    }

    /// Microphone capture at the device's own rate, with a live level for the UI.
    pub struct Recorder {
        pub max_seconds: f64,
        /// Microphone name; "" = system default.
        pub device: String,
        pub sample_rate: u32,
        level: Arc<AtomicU32>,
        frames: Arc<AtomicUsize>,
        chunks: Arc<Mutex<Vec<f32>>>,
        stop: Option<mpsc::Sender<()>>,
    }

    impl Recorder {
        pub fn new(device: &str) -> Self {
            Recorder {
                max_seconds: MAX_SECONDS,
                device: device.into(),
                sample_rate: 0,
                level: Arc::default(),
                frames: Arc::default(),
                chunks: Arc::default(),
                stop: None,
            }
        }
        pub fn level(&self) -> f32 {
            f32::from_bits(self.level.load(Ordering::Relaxed))
        }
        pub fn seconds(&self) -> f64 {
            if self.sample_rate == 0 {
                0.0
            } else {
                self.frames.load(Ordering::Relaxed) as f64 / self.sample_rate as f64
            }
        }
        pub fn active(&self) -> bool {
            self.stop.is_some()
        }

        pub fn start(&mut self) -> Result<(), String> {
            let (ready_tx, ready_rx) = mpsc::channel();
            let (stop_tx, stop_rx) = mpsc::channel::<()>();
            let (device, level, frames, chunks) =
                (self.device.clone(), self.level.clone(), self.frames.clone(), self.chunks.clone());
            std::thread::Builder::new()
                .name("recorder".into())
                .spawn(move || {
                    let open_input = |dev: &cpal::Device| -> Result<(cpal::Stream, u32), String> {
                        let cfg = dev.default_input_config().map_err(|e| e.to_string())?;
                        let ch = cfg.channels() as usize;
                        let rate = cfg.sample_rate();
                        let config: cpal::StreamConfig = cfg.into();
                        let (level, frames, chunks) = (level.clone(), frames.clone(), chunks.clone());
                        let on_data = move |data: &[f32]| {
                            let mono: Vec<f32> = data.iter().step_by(ch.max(1)).copied().collect();
                            let peak = mono.iter().fold(0.0f32, |m, v| m.max(v.abs()));
                            level.store(peak.to_bits(), Ordering::Relaxed);
                            frames.fetch_add(mono.len(), Ordering::Relaxed);
                            chunks.lock().unwrap_or_else(|e| e.into_inner()).extend(mono);
                        };
                        let stream = match cfg.sample_format() {
                            cpal::SampleFormat::F32 => dev.build_input_stream(
                                config,
                                move |d: &[f32], _| on_data(d),
                                |e| eprintln!("recorder: {e}"),
                                None,
                            ),
                            cpal::SampleFormat::I16 => dev.build_input_stream(
                                config,
                                move |d: &[i16], _| {
                                    let f: Vec<f32> = d.iter().map(|v| *v as f32 / 32768.0).collect();
                                    on_data(&f)
                                },
                                |e| eprintln!("recorder: {e}"),
                                None,
                            ),
                            other => return Err(format!("Unsupported microphone format {other:?}.")),
                        }
                        .map_err(|e| e.to_string())?;
                        stream.play().map_err(|e| e.to_string())?;
                        Ok((stream, rate))
                    };
                    let build = || -> Result<(cpal::Stream, u32), String> {
                        let host = cpal::default_host();
                        if !device.is_empty() {
                            if let Some(dev) = host.input_devices().ok().and_then(|mut it| {
                                it.find(|d| d.description().map(|x| x.name() == device).unwrap_or(false))
                            }) {
                                return open_input(&dev);
                            }
                        }
                        super::super::open_with_fallback(
                            host.default_input_device(),
                            || host.input_devices().into_iter().flatten(),
                            "No microphone found.",
                            open_input,
                        )
                    };
                    match build() {
                        Ok((s, rate)) => {
                            let _ = ready_tx.send(Ok(rate));
                            let _ = stop_rx.recv();
                            drop(s);
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                        }
                    }
                })
                .map_err(|e| e.to_string())?;
            self.sample_rate = ready_rx.recv().map_err(|e| e.to_string())??;
            self.stop = Some(stop_tx);
            Ok(())
        }

        /// Stop and return the raw take (device rate).
        pub fn stop(&mut self) -> Vec<f32> {
            if let Some(s) = self.stop.take() {
                let _ = s.send(());
            }
            std::mem::take(&mut *self.chunks.lock().unwrap_or_else(|e| e.into_inner()))
        }

        /// Stop and return the clip ready for `save_user_voice`.
        pub fn finish(&mut self) -> Vec<f32> {
            let raw = self.stop();
            prepare(&raw, self.sample_rate.max(1))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_trims_resamples_and_normalizes() {
        let sr = 48000;
        let mut x = vec![0.0f32; sr]; // 1 s silence
        x.extend((0..sr * 6).map(|i| 0.3 * (i as f32 * 2.0 * std::f32::consts::PI * 220.0 / sr as f32).sin()));
        x.extend(vec![0.0f32; sr]);
        let y = prepare(&x, sr as u32);
        let secs = y.len() as f64 / TARGET_SR as f64;
        assert!((5.9..6.2).contains(&secs), "{secs}");
        let peak = y.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!((peak - 0.9).abs() < 1e-4);
    }

    #[test]
    fn resample_keeps_a_tone() {
        let x: Vec<f32> = (0..44100).map(|i| (i as f32 * 2.0 * std::f32::consts::PI * 440.0 / 44100.0).sin()).collect();
        let y = resample(&x, 44100, 24000);
        assert_eq!(y.len(), 24000);
        // Compare against the ideal tone away from the edges.
        let err = (1000..23000)
            .map(|i| (y[i] - (i as f32 * 2.0 * std::f32::consts::PI * 440.0 / 24000.0).sin()).abs())
            .fold(0.0f32, f32::max);
        assert!(err < 0.01, "{err}");
    }

    #[test]
    fn slugs() {
        assert_eq!(slug("My Voice!"), "my-voice");
        assert_eq!(slug("မြန်မာ"), "voice");
    }
}
