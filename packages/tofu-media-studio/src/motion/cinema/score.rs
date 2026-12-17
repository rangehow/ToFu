//! Pure-Rust audio stem forensics (`pick`, `strokes`, `notes`, `cuts`, `arc`) and
//! declarative beat/cut-synced multi-bus score engine (`motion-audio-v2`), inspired
//! by `zahT3/china/audio/{score_v11, v11/{pick,strokes,notes,cuts,arc}.py}`.
//!
//! Powered by `rustfft` + native PCM WAV I/O (zero Python dependencies, works offline
//! in pure Rust even without FFmpeg, and uses FFmpeg when available for non-WAV input
//! decoding and iterative EBU R128 `loudnorm` targeting `±0.15 LUFS`).

use std::collections::BTreeMap;
use std::f32::consts::PI;
use std::io;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use rustfft::{num_complex::Complex, FftPlanner};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::compositor::FrameRate;
use super::{
    run_command_bounded, MEDIA_PROBE_TIMEOUT, MEDIA_RENDER_TIMEOUT, PIPE_CAPTURE_MAX_BYTES,
    RAW_VIDEO_CAPTURE_MAX_BYTES,
};

pub const SCORE_CONTRACT_VERSION: &str = "motion-audio-v2";

/// Interleaved stereo or mono floating-point audio buffer normalized to `[-1.0, 1.0]`.
#[derive(Clone, Debug)]
pub struct AudioBuffer {
    pub sample_rate: u32,
    pub channels: usize,
    pub samples: Vec<f32>,
}

impl AudioBuffer {
    pub fn new(sample_rate: u32, channels: usize, frames: usize) -> Self {
        Self {
            sample_rate,
            channels: channels.max(1),
            samples: vec![0.0; frames * channels.max(1)],
        }
    }

    pub fn num_frames(&self) -> usize {
        self.samples.len() / self.channels.max(1)
    }

    pub fn duration_s(&self) -> f64 {
        self.num_frames() as f64 / self.sample_rate.max(1) as f64
    }

    pub fn to_mono(&self) -> Vec<f32> {
        let n = self.num_frames();
        let ch = self.channels.max(1);
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let mut sum = 0.0f32;
            for c in 0..ch {
                sum += self.samples[i * ch + c];
            }
            out.push(sum / ch as f32);
        }
        out
    }

    pub fn to_stereo(&self) -> AudioBuffer {
        if self.channels == 2 {
            return self.clone();
        }
        let n = self.num_frames();
        let mut samples = Vec::with_capacity(n * 2);
        let ch = self.channels.max(1);
        for i in 0..n {
            let l = self.samples[i * ch];
            let r = if ch > 1 { self.samples[i * ch + 1] } else { l };
            samples.push(l);
            samples.push(r);
        }
        AudioBuffer {
            sample_rate: self.sample_rate,
            channels: 2,
            samples,
        }
    }
}

/// Pure-Rust WAV reader supporting 16-bit PCM (`format=1`) and 32-bit float (`format=3`).
pub fn read_wav_file(path: &Path) -> io::Result<AudioBuffer> {
    let bytes = std::fs::read(path)?;
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a valid RIFF/WAVE file",
        ));
    }
    let mut offset = 12usize;
    let mut audio_fmt = 0u16;
    let mut channels = 0u16;
    let mut sample_rate = 0u32;
    let mut bits_per_sample = 0u16;
    let mut data_slice: Option<&[u8]> = None;

    while offset + 8 <= bytes.len() {
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_len = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        offset += 8;
        let end = (offset + chunk_len).min(bytes.len());
        if chunk_id == b"fmt " && end - offset >= 16 {
            audio_fmt = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
            channels = u16::from_le_bytes([bytes[offset + 2], bytes[offset + 3]]);
            sample_rate = u32::from_le_bytes([
                bytes[offset + 4],
                bytes[offset + 5],
                bytes[offset + 6],
                bytes[offset + 7],
            ]);
            bits_per_sample = u16::from_le_bytes([bytes[offset + 14], bytes[offset + 15]]);
        } else if chunk_id == b"data" {
            data_slice = Some(&bytes[offset..end]);
        }
        offset = end + (chunk_len & 1);
    }

    let data = data_slice
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "WAV missing data chunk"))?;
    if channels == 0 || sample_rate == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "WAV missing valid fmt chunk",
        ));
    }

    let samples = match (audio_fmt, bits_per_sample) {
        (1, 16) => data
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]) as f32 / 32768.0)
            .collect(),
        (3, 32) => data
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect(),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("unsupported WAV format={audio_fmt} bits={bits_per_sample}"),
            ));
        }
    };

    Ok(AudioBuffer {
        sample_rate,
        channels: channels as usize,
        samples,
    })
}

/// Pure-Rust 16-bit PCM WAV writer.
pub fn write_wav_file(buf: &AudioBuffer, path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let ch = buf.channels.max(1) as u16;
    let sr = buf.sample_rate.max(8000);
    let data_bytes = (buf.samples.len() * 2) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = sr * ch as u32 * 2;
    let block_align = ch * 2;

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&ch.to_le_bytes());
    out.extend_from_slice(&sr.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in &buf.samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::write(path, out)
}

/// Load any audio/video file: tries native WAV first, then falls back to FFmpeg float32 PCM.
pub fn load_audio_file(
    path: &Path,
    ffmpeg: Option<&Path>,
    target_sr: Option<u32>,
) -> io::Result<AudioBuffer> {
    load_audio_file_bounded(
        path,
        ffmpeg,
        target_sr,
        MEDIA_PROBE_TIMEOUT,
        RAW_VIDEO_CAPTURE_MAX_BYTES,
        PIPE_CAPTURE_MAX_BYTES,
    )
}

fn load_audio_file_bounded(
    path: &Path,
    ffmpeg: Option<&Path>,
    target_sr: Option<u32>,
    timeout: Duration,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
) -> io::Result<AudioBuffer> {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("wav"))
        .unwrap_or(false)
    {
        if let Ok(buf) = read_wav_file(path) {
            if target_sr.map(|sr| sr == buf.sample_rate).unwrap_or(true) {
                return Ok(buf);
            }
            return Ok(resample_linear(&buf, target_sr.unwrap_or(buf.sample_rate)));
        }
    }
    let ff = ffmpeg.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "ffmpeg required to decode non-WAV audio '{}'",
                path.display()
            ),
        )
    })?;
    let sr = target_sr.unwrap_or(48000);
    let mut cmd = Command::new(ff);
    cmd.args(["-v", "error", "-i"]).arg(path).args([
        "-f",
        "f32le",
        "-acodec",
        "pcm_f32le",
        "-ac",
        "2",
        "-ar",
        &sr.to_string(),
        "pipe:1",
    ]);
    let out = run_command_bounded(
        &mut cmd,
        timeout,
        max_stdout_bytes,
        max_stderr_bytes,
        "cinema::load_audio_file",
    )?;
    if !out.status.success() {
        let suffix = if out.stderr_truncated {
            " [truncated]"
        } else {
            ""
        };
        return Err(io::Error::other(format!(
            "ffmpeg audio decode failed: {}{suffix}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    if out.stdout_truncated {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("ffmpeg decoded audio exceeded {max_stdout_bytes} byte limit"),
        ));
    }
    let samples = out
        .stdout
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect();
    Ok(AudioBuffer {
        sample_rate: sr,
        channels: 2,
        samples,
    })
}

pub fn resample_linear(buf: &AudioBuffer, dst_sr: u32) -> AudioBuffer {
    if buf.sample_rate == dst_sr || buf.num_frames() < 2 {
        return buf.clone();
    }
    let ratio = dst_sr as f64 / buf.sample_rate as f64;
    let src_frames = buf.num_frames();
    let dst_frames = ((src_frames as f64 * ratio).round() as usize).max(1);
    let ch = buf.channels;
    let mut out = vec![0.0f32; dst_frames * ch];
    for i in 0..dst_frames {
        let src_pos = i as f64 / ratio;
        let idx0 = (src_pos.floor() as usize).min(src_frames - 1);
        let idx1 = (idx0 + 1).min(src_frames - 1);
        let frac = (src_pos - idx0 as f64) as f32;
        for c in 0..ch {
            let a = buf.samples[idx0 * ch + c];
            let b = buf.samples[idx1 * ch + c];
            out[i * ch + c] = a + (b - a) * frac;
        }
    }
    AudioBuffer {
        sample_rate: dst_sr,
        channels: ch,
        samples: out,
    }
}

// ---------------------------------------------------------------------------
// Stem Forensics (`pick`, `strokes`, `notes`, `cuts`, `arc`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AudioAnalyzeMode {
    Pick,
    Strokes,
    Notes,
    Cuts,
    Arc,
}

fn hann_window(n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / n.max(1) as f32).cos())
        .collect()
}

/// Visit the nonnegative frequencies of each complete Hann window. The slice
/// borrows the transform buffer so spectra cannot accumulate across the track.
fn for_each_spectrum(
    mono: &[f32],
    n_fft: usize,
    hop: usize,
    mut visit: impl FnMut(&[Complex<f32>]),
) {
    if mono.len() < n_fft {
        return;
    }
    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(n_fft);
    let win = hann_window(n_fft);
    let bins = n_fft / 2 + 1;
    let mut buf = vec![Complex::new(0.0f32, 0.0f32); n_fft];
    let mut scratch = vec![Complex::default(); fft.get_inplace_scratch_len()];

    for samples in mono.windows(n_fft).step_by(hop) {
        for i in 0..n_fft {
            buf[i] = Complex::new(samples[i] * win[i], 0.0);
        }
        fft.process_with_scratch(&mut buf, &mut scratch);
        visit(&buf[..bins]);
    }
}

#[cfg(test)]
thread_local! {
    static ONSET_PASSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Detect spectral-flux onsets in seconds using adaptive median thresholding.
pub fn detect_onsets_s(mono: &[f32], sample_rate: u32) -> Vec<f64> {
    #[cfg(test)]
    ONSET_PASSES.set(ONSET_PASSES.get() + 1);

    let n_fft = 1024usize;
    let hop = 256usize;
    let frame_count = mono.windows(n_fft).step_by(hop).len();
    if frame_count < 3 {
        return Vec::new();
    }
    let mut previous_log = vec![0.0f32; n_fft / 2 + 1];
    let mut flux = Vec::with_capacity(frame_count);
    for_each_spectrum(mono, n_fft, hop, |bins| {
        let mut s = 0.0f32;
        for (bin, previous) in bins.iter().zip(&mut previous_log) {
            let current = (1.0 + 10.0 * bin.norm()).ln();
            let diff = current - *previous;
            *previous = current;
            if diff > 0.0 {
                s += diff;
            }
        }
        // The first window establishes the baseline for the first difference.
        flux.push(if flux.is_empty() { 0.0 } else { s });
    });

    let max_flux = flux.iter().copied().fold(0.0f32, f32::max);
    if max_flux < 1e-4 {
        return Vec::new();
    }
    let mut sorted = flux.clone();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let global_med = sorted[sorted.len() / 2];

    let min_gap_frames = ((0.065 * sample_rate as f64) / hop as f64).round() as usize;
    let mut onsets = Vec::new();
    let mut last_pick: isize = -(min_gap_frames as isize);

    for i in 1..(flux.len() - 1) {
        let lo = i.saturating_sub(12);
        let hi = (i + 13).min(flux.len());
        let mut local: Vec<f32> = flux[lo..hi].to_vec();
        local.sort_by(|a, b| a.total_cmp(b));
        let local_med = local[local.len() / 2];
        let thresh = (local_med * 1.9 + global_med * 0.6).max(max_flux * 0.14);

        if flux[i] > thresh
            && flux[i] >= flux[i - 1]
            && flux[i] > flux[i + 1]
            && (i as isize - last_pick) >= min_gap_frames as isize
        {
            last_pick = i as isize;
            let t_s = (i * hop) as f64 / sample_rate as f64;
            onsets.push((t_s * 10000.0).round() / 10000.0);
        }
    }
    onsets
}

fn estimate_key_ks(chroma: &[f64; 12]) -> (&'static str, f64) {
    // Krumhansl-Schmuckler tonal profiles
    const MAJOR: [f64; 12] = [
        6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88,
    ];
    const MINOR: [f64; 12] = [
        6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17,
    ];
    const NAMES: [&str; 24] = [
        "C major", "C# major", "D major", "Eb major", "E major", "F major", "F# major", "G major",
        "Ab major", "A major", "Bb major", "B major", "C minor", "C# minor", "D minor", "Eb minor",
        "E minor", "F minor", "F# minor", "G minor", "Ab minor", "A minor", "Bb minor", "B minor",
    ];
    let mean_c = chroma.iter().sum::<f64>() / 12.0;
    let mut best_name = "C major";
    let mut best_corr = -2.0f64;
    for mode in 0..2 {
        let prof = if mode == 0 { &MAJOR } else { &MINOR };
        let mean_p = prof.iter().sum::<f64>() / 12.0;
        for root in 0..12 {
            let mut num = 0.0;
            let mut dc = 0.0;
            let mut dp = 0.0;
            for i in 0..12 {
                let c = chroma[(root + i) % 12] - mean_c;
                let p = prof[i] - mean_p;
                num += c * p;
                dc += c * c;
                dp += p * p;
            }
            let corr = if dc > 1e-12 && dp > 1e-12 {
                num / (dc.sqrt() * dp.sqrt())
            } else {
                0.0
            };
            if corr > best_corr {
                best_corr = corr;
                best_name = NAMES[mode * 12 + root];
            }
        }
    }
    (best_name, (best_corr * 1000.0).round() / 1000.0)
}

fn estimate_bpm_from_onsets(onsets: &[f64]) -> Option<f64> {
    if onsets.len() < 4 {
        return None;
    }
    let mut hist = [0.0f64; 141]; // 60..=200 BPM
    for i in 0..onsets.len() {
        for j in (i + 1)..onsets.len().min(i + 5) {
            let dt = onsets[j] - onsets[i];
            if dt <= 0.15 || dt >= 2.0 {
                continue;
            }
            let mut bpm = 60.0 / dt;
            while bpm < 60.0 {
                bpm *= 2.0;
            }
            while bpm > 200.0 {
                bpm *= 0.5;
            }
            let bin = (bpm.round() as usize).clamp(60, 200) - 60;
            hist[bin] += 1.0;
            if bin > 0 {
                hist[bin - 1] += 0.4;
            }
            if bin + 1 < hist.len() {
                hist[bin + 1] += 0.4;
            }
        }
    }
    let (best_idx, &best_v) = hist.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1))?;
    if best_v <= 0.0 {
        None
    } else {
        Some((60 + best_idx) as f64)
    }
}

/// YIN fundamental pitch estimator for a single mono analysis window (`50..=1800 Hz`).
pub fn yin_pitch_hz(frame: &[f32], sample_rate: u32) -> Option<(f64, f64)> {
    let half = frame.len() / 2;
    let tau_min = (sample_rate as usize / 1800).max(2);
    let tau_max = (sample_rate as usize / 50).min(half.saturating_sub(1));
    if tau_max <= tau_min + 2 {
        return None;
    }
    let rms = (frame.iter().map(|&x| (x as f64) * (x as f64)).sum::<f64>()
        / frame.len().max(1) as f64)
        .sqrt();
    if rms < 0.004 {
        return None;
    }

    let mut d = vec![0.0f64; tau_max + 1];
    for tau in 1..=tau_max {
        let mut sum = 0.0;
        for j in 0..half {
            let diff = frame[j] as f64 - frame[j + tau] as f64;
            sum += diff * diff;
        }
        d[tau] = sum;
    }

    let mut cmnd = vec![1.0f64; tau_max + 1];
    let mut running = 0.0;
    for tau in 1..=tau_max {
        running += d[tau];
        cmnd[tau] = if running > 1e-12 {
            d[tau] * tau as f64 / running
        } else {
            1.0
        };
    }

    let threshold = 0.15;
    let mut chosen = None;
    let mut tau = tau_min;
    while tau < tau_max {
        if cmnd[tau] < threshold {
            while tau + 1 < tau_max && cmnd[tau + 1] < cmnd[tau] {
                tau += 1;
            }
            chosen = Some(tau);
            break;
        }
        tau += 1;
    }
    let best_tau = chosen?;
    let confidence = (1.0 - cmnd[best_tau]).clamp(0.0, 1.0);
    // Parabolic interpolation around best_tau
    let refined_tau = if best_tau > 1 && best_tau < tau_max {
        let a = cmnd[best_tau - 1];
        let b = cmnd[best_tau];
        let c = cmnd[best_tau + 1];
        let denom = a - 2.0 * b + c;
        if denom.abs() > 1e-12 {
            best_tau as f64 + 0.5 * (a - c) / denom
        } else {
            best_tau as f64
        }
    } else {
        best_tau as f64
    };
    Some((sample_rate as f64 / refined_tau, confidence))
}

fn hz_to_midi_and_name(hz: f64) -> (f64, String) {
    const PITCH_CLASSES: [&str; 12] = [
        "C", "C#", "D", "Eb", "E", "F", "F#", "G", "Ab", "A", "Bb", "B",
    ];
    let midi = 69.0 + 12.0 * (hz / 440.0).log2();
    let m_round = midi.round() as i32;
    let pc = m_round.rem_euclid(12) as usize;
    let oct = m_round.div_euclid(12) - 1;
    (
        (midi * 100.0).round() / 100.0,
        format!("{}{}", PITCH_CLASSES[pc], oct),
    )
}

fn rms_db(samples: &[f32]) -> f64 {
    if samples.is_empty() {
        return -96.0;
    }
    let ms = samples
        .iter()
        .map(|&s| (s as f64) * (s as f64))
        .sum::<f64>()
        / samples.len() as f64;
    if ms <= 1e-12 {
        -96.0
    } else {
        10.0 * ms.log10()
    }
}

fn spectral_centroid_and_flatness(mono: &[f32], sr: u32) -> (f64, f64, f64) {
    let n_fft = 2048usize;
    let hop = n_fft / 2;
    let frame_count = mono.windows(n_fft).step_by(hop).len();
    if frame_count == 0 {
        return (0.0, 0.0, 0.0);
    }
    let bins = n_fft / 2 + 1;
    let mut avg_mag = vec![0.0f64; bins];
    for_each_spectrum(mono, n_fft, hop, |frame| {
        for (avg, bin) in avg_mag.iter_mut().zip(frame) {
            *avg += bin.norm() as f64 / frame_count as f64;
        }
    });
    let bin_hz = sr as f64 / n_fft as f64;
    let mut num = 0.0;
    let mut den = 0.0;
    let mut high_e = 0.0;
    let mut total_e = 0.0;
    let mut log_sum = 0.0;
    for (k, &m) in avg_mag.iter().enumerate().skip(1) {
        let hz = k as f64 * bin_hz;
        num += hz * m;
        den += m;
        let e = m * m;
        total_e += e;
        if hz >= 6000.0 {
            high_e += e;
        }
        log_sum += (m + 1e-9).ln();
    }
    let centroid = if den > 1e-12 { num / den } else { 0.0 };
    let geo_mean = (log_sum / (bins - 1) as f64).exp();
    let arith_mean = den / (bins - 1) as f64;
    let flatness = if arith_mean > 1e-12 {
        (geo_mean / arith_mean).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let hf_ratio = if total_e > 1e-12 {
        high_e / total_e
    } else {
        0.0
    };
    (centroid, flatness, hf_ratio)
}

/// Analyze an in-memory `AudioBuffer` in one of 5 cinema audio forensics modes:
/// `pick`, `strokes`, `notes`, `cuts`, or `arc`.
pub fn analyze_audio_buffer(
    buf: &AudioBuffer,
    mode: AudioAnalyzeMode,
    cut_timestamps_s: Option<&[f64]>,
    fps: f64,
    title_drop_s: Option<f64>,
) -> Value {
    let mono = buf.to_mono();
    let sr = buf.sample_rate;
    let dur_s = buf.duration_s();

    match mode {
        AudioAnalyzeMode::Pick => {
            let onsets = detect_onsets_s(&mono, sr);
            let n_secs = (dur_s.ceil() as usize).max(1);
            let mut per_sec = Vec::with_capacity(n_secs);
            let mut chroma = [0.0f64; 12];
            let n_fft = 4096usize;
            let bin_hz = sr as f64 / n_fft as f64;
            for_each_spectrum(&mono, n_fft, n_fft / 2, |frame| {
                for (k, bin) in frame.iter().enumerate().skip(1) {
                    let hz = k as f64 * bin_hz;
                    if (65.0..=2200.0).contains(&hz) {
                        let midi = 69.0 + 12.0 * (hz / 440.0).log2();
                        let pc = (midi.round() as i32).rem_euclid(12) as usize;
                        let m = bin.norm() as f64;
                        chroma[pc] += m * m;
                    }
                }
            });
            let (key_name, key_corr) = estimate_key_ks(&chroma);
            let bpm = estimate_bpm_from_onsets(&onsets);

            for sec in 0..n_secs {
                let s0 = sec * sr as usize;
                let s1 = ((sec + 1) * sr as usize).min(mono.len());
                if s1 <= s0 {
                    continue;
                }
                let slice = &mono[s0..s1];
                let rdb = rms_db(slice);
                let (centroid, flatness, hf_ratio) = spectral_centroid_and_flatness(slice, sr);
                let sec_onsets = onsets
                    .iter()
                    .filter(|&&t| t >= sec as f64 && t < (sec + 1) as f64)
                    .count();
                per_sec.push(json!({
                    "sec": sec,
                    "rms_db": (rdb * 10.0).round() / 10.0,
                    "onsets": sec_onsets,
                    "centroid_hz": centroid.round(),
                    "flatness": (flatness * 1000.0).round() / 1000.0,
                    "hf_gt_6khz_ratio": (hf_ratio * 1000.0).round() / 1000.0,
                }));
            }

            let c_sum = chroma.iter().sum::<f64>().max(1e-12);
            let chroma_norm: Vec<f64> = chroma
                .iter()
                .map(|&v| ((v / c_sum) * 1000.0).round() / 1000.0)
                .collect();
            json!({
                "ok": true,
                "mode": "pick",
                "duration_s": (dur_s * 1000.0).round() / 1000.0,
                "sample_rate": sr,
                "estimated_key": key_name,
                "key_confidence": key_corr,
                "estimated_bpm": bpm,
                "total_onsets": onsets.len(),
                "chroma": chroma_norm,
                "per_second": per_sec,
            })
        }

        AudioAnalyzeMode::Strokes => {
            let onsets = detect_onsets_s(&mono, sr);
            let mut strokes = Vec::with_capacity(onsets.len());
            for (idx, &t0) in onsets.iter().enumerate() {
                let t1 = onsets.get(idx + 1).copied().unwrap_or(dur_s).min(t0 + 2.5);
                let i0 = (t0 * sr as f64).round() as usize;
                let i1 = ((t1 * sr as f64).round() as usize).min(mono.len());
                if i1 <= i0 + 64 {
                    continue;
                }
                let seg = &mono[i0..i1];
                let peak = seg.iter().map(|x| x.abs()).fold(0.0f32, f32::max);
                let peak_db = if peak > 1e-6 {
                    20.0 * (peak as f64).log10()
                } else {
                    -96.0
                };
                // -30 dB ring decay time
                let thresh = peak * 0.03162; // 10^(-30/20)
                let win = (sr as usize / 100).max(16);
                let mut ring_s = (i1 - i0) as f64 / sr as f64;
                for pos in (0..seg.len()).step_by(win) {
                    let end = (pos + win).min(seg.len());
                    let local_pk = seg[pos..end].iter().map(|x| x.abs()).fold(0.0f32, f32::max);
                    if pos > win * 2 && local_pk < thresh {
                        ring_s = pos as f64 / sr as f64;
                        break;
                    }
                }
                let (centroid, flatness, _) = spectral_centroid_and_flatness(seg, sr);
                // Measure pitch glide between t+0.05s and t+0.40s
                let win_len = 2048usize;
                let p_early_start = (0.05 * sr as f64) as usize;
                let p_late_start = (0.40 * sr as f64) as usize;
                let glide_semitones = if p_late_start + win_len <= seg.len() {
                    match (
                        yin_pitch_hz(&seg[p_early_start..p_early_start + win_len], sr),
                        yin_pitch_hz(&seg[p_late_start..p_late_start + win_len], sr),
                    ) {
                        (Some((f1, _)), Some((f2, _))) if f1 > 30.0 && f2 > 30.0 => {
                            Some(((12.0 * (f2 / f1).log2()) * 100.0).round() / 100.0)
                        }
                        _ => None,
                    }
                } else {
                    None
                };

                let guess = if centroid < 450.0 && ring_s < 0.7 {
                    "drum"
                } else if flatness > 0.25 && ring_s >= 0.45 {
                    "gong_cymbal"
                } else if ring_s < 0.22 && centroid > 900.0 {
                    "woodblock"
                } else if flatness < 0.12 && ring_s >= 0.35 {
                    "plucked_string"
                } else {
                    "percussive_hit"
                };

                strokes.push(json!({
                    "index": idx,
                    "start_s": (t0 * 10000.0).round() / 10000.0,
                    "end_s": (t1 * 10000.0).round() / 10000.0,
                    "peak_db": (peak_db * 10.0).round() / 10.0,
                    "ring_minus30db_ms": (ring_s * 1000.0).round(),
                    "centroid_hz": centroid.round(),
                    "flatness": (flatness * 1000.0).round() / 1000.0,
                    "pitch_glide_semitones": glide_semitones,
                    "guess": guess,
                }));
            }
            json!({
                "ok": true,
                "mode": "strokes",
                "duration_s": (dur_s * 1000.0).round() / 1000.0,
                "stroke_count": strokes.len(),
                "strokes": strokes,
            })
        }

        AudioAnalyzeMode::Notes => {
            let win = 2048usize;
            let hop = 512usize;
            let mut raw_frames: Vec<(f64, Option<(f64, f64)>)> = Vec::new();
            let mut pos = 0usize;
            while pos + win <= mono.len() {
                let t = pos as f64 / sr as f64;
                raw_frames.push((t, yin_pitch_hz(&mono[pos..pos + win], sr)));
                pos += hop;
            }
            // Group contiguous voiced frames within ±0.85 semitone into held notes
            let mut notes = Vec::new();
            let mut cur_start: Option<f64> = None;
            let mut cur_pitches: Vec<f64> = Vec::new();
            let mut cur_confs: Vec<f64> = Vec::new();

            let flush_note =
                |notes: &mut Vec<Value>, start: f64, end: f64, pitches: &[f64], confs: &[f64]| {
                    if pitches.len() < 3 {
                        return;
                    }
                    let mut sp = pitches.to_vec();
                    sp.sort_by(|a, b| a.total_cmp(b));
                    let med_hz = sp[sp.len() / 2];
                    let mean_conf = confs.iter().sum::<f64>() / confs.len().max(1) as f64;
                    let (midi, name) = hz_to_midi_and_name(med_hz);
                    notes.push(json!({
                        "start_s": (start * 10000.0).round() / 10000.0,
                        "end_s": (end * 10000.0).round() / 10000.0,
                        "duration_s": ((end - start) * 1000.0).round() / 1000.0,
                        "median_hz": (med_hz * 100.0).round() / 100.0,
                        "midi": midi,
                        "note": name,
                        "confidence": (mean_conf * 1000.0).round() / 1000.0,
                    }));
                };

            let step_s = hop as f64 / sr as f64;
            for (t, pitch) in raw_frames {
                match pitch {
                    Some((hz, conf)) => {
                        let fits = cur_pitches
                            .last()
                            .map(|&prev| (12.0 * (hz / prev).log2()).abs() <= 0.85)
                            .unwrap_or(true);
                        if cur_start.is_none() {
                            cur_start = Some(t);
                            cur_pitches.push(hz);
                            cur_confs.push(conf);
                        } else if fits {
                            cur_pitches.push(hz);
                            cur_confs.push(conf);
                        } else {
                            if let Some(st) = cur_start {
                                flush_note(&mut notes, st, t, &cur_pitches, &cur_confs);
                            }
                            cur_start = Some(t);
                            cur_pitches.clear();
                            cur_confs.clear();
                            cur_pitches.push(hz);
                            cur_confs.push(conf);
                        }
                    }
                    None => {
                        if let Some(st) = cur_start.take() {
                            flush_note(&mut notes, st, t + step_s, &cur_pitches, &cur_confs);
                            cur_pitches.clear();
                            cur_confs.clear();
                        }
                    }
                }
            }
            if let Some(st) = cur_start {
                flush_note(&mut notes, st, dur_s, &cur_pitches, &cur_confs);
            }

            json!({
                "ok": true,
                "mode": "notes",
                "duration_s": (dur_s * 1000.0).round() / 1000.0,
                "note_count": notes.len(),
                "notes": notes,
            })
        }

        AudioAnalyzeMode::Cuts => {
            let onsets = detect_onsets_s(&mono, sr);
            let cuts = cut_timestamps_s.unwrap_or(&[]);
            let one_frame_ms = 1000.0 / fps.max(1.0);
            let mut per_cut = Vec::with_capacity(cuts.len());
            let mut abs_errs = Vec::with_capacity(cuts.len());
            let mut within_one_frame = 0usize;

            for (idx, &ct) in cuts.iter().enumerate() {
                let nearest = onsets
                    .iter()
                    .copied()
                    .min_by(|a, b| (a - ct).abs().total_cmp(&(b - ct).abs()));
                if let Some(nt) = nearest {
                    let delta_ms = (nt - ct) * 1000.0;
                    let abs_ms = delta_ms.abs();
                    abs_errs.push(abs_ms);
                    if abs_ms <= one_frame_ms {
                        within_one_frame += 1;
                    }
                    per_cut.push(json!({
                        "cut_index": idx,
                        "cut_s": (ct * 10000.0).round() / 10000.0,
                        "nearest_onset_s": nt,
                        "delta_ms": (delta_ms * 10.0).round() / 10.0,
                        "within_one_frame": abs_ms <= one_frame_ms,
                    }));
                } else {
                    per_cut.push(json!({
                        "cut_index": idx,
                        "cut_s": ct,
                        "nearest_onset_s": null,
                        "delta_ms": null,
                        "within_one_frame": false,
                    }));
                }
            }
            abs_errs.sort_by(|a, b| a.total_cmp(b));
            let med_ms = if abs_errs.is_empty() {
                0.0
            } else {
                abs_errs[abs_errs.len() / 2]
            };
            let p90_ms = if abs_errs.is_empty() {
                0.0
            } else {
                abs_errs[(abs_errs.len() * 9 / 10).min(abs_errs.len() - 1)]
            };
            let hit_rate = if cuts.is_empty() {
                0.0
            } else {
                within_one_frame as f64 / cuts.len() as f64
            };
            json!({
                "ok": true,
                "mode": "cuts",
                "fps": fps,
                "one_frame_ms": (one_frame_ms * 10.0).round() / 10.0,
                "cut_count": cuts.len(),
                "onset_count": onsets.len(),
                "within_one_frame_count": within_one_frame,
                "within_one_frame_rate": (hit_rate * 1000.0).round() / 1000.0,
                "median_abs_error_ms": (med_ms * 10.0).round() / 10.0,
                "p90_abs_error_ms": (p90_ms * 10.0).round() / 10.0,
                "per_cut": per_cut,
            })
        }

        AudioAnalyzeMode::Arc => {
            let drop_s = title_drop_s.unwrap_or(dur_s * 0.75);
            let pre_secs = (drop_s.ceil() as usize).max(1);
            let mut pre_build_db = Vec::with_capacity(pre_secs);
            for s in 0..pre_secs {
                let i0 = (s * sr as usize).min(mono.len());
                let i1 = ((s + 1) * sr as usize).min(mono.len());
                let db = if i1 > i0 {
                    rms_db(&mono[i0..i1])
                } else {
                    -96.0
                };
                pre_build_db.push(json!({
                    "sec": s,
                    "rms_db": (db * 10.0).round() / 10.0,
                }));
            }

            // 10ms-step 5-band drop profile around title_drop_s [-0.10s, +0.40s]
            let n_fft = 1024usize;
            let step_samples = (sr as f64 * 0.010).round() as usize;
            let bin_hz = sr as f64 / n_fft as f64;
            let mut planner = FftPlanner::<f32>::new();
            let fft = planner.plan_fft_forward(n_fft);
            let win = hann_window(n_fft);
            let mut fft_buf = vec![Complex::new(0.0f32, 0.0f32); n_fft];

            let mut drop_profile = Vec::new();
            for step in -10i32..=40i32 {
                let t = drop_s + step as f64 * 0.010;
                if t < 0.0 {
                    continue;
                }
                let start = (t * sr as f64).round() as usize;
                if start + n_fft > mono.len() {
                    break;
                }
                for i in 0..n_fft {
                    fft_buf[i] = Complex::new(mono[start + i] * win[i], 0.0);
                }
                fft.process(&mut fft_buf);
                let mut bands = [0.0f64; 5]; // sub, low, mid, high, air
                for (k, c) in fft_buf.iter().enumerate().take(n_fft / 2 + 1).skip(1) {
                    let hz = k as f64 * bin_hz;
                    let p = (c.norm() as f64).powi(2);
                    let bi = if hz < 90.0 {
                        0
                    } else if hz < 300.0 {
                        1
                    } else if hz < 1500.0 {
                        2
                    } else if hz < 6000.0 {
                        3
                    } else {
                        4
                    };
                    bands[bi] += p;
                }
                let to_db = |p: f64| {
                    if p <= 1e-12 {
                        -96.0
                    } else {
                        (10.0 * p.log10() * 10.0).round() / 10.0
                    }
                };
                drop_profile.push(json!({
                    "offset_ms": step * 10,
                    "sub_db": to_db(bands[0]),
                    "low_db": to_db(bands[1]),
                    "mid_db": to_db(bands[2]),
                    "high_db": to_db(bands[3]),
                    "air_db": to_db(bands[4]),
                }));
                let _ = step_samples;
            }

            let build_rise_db = if pre_build_db.len() >= 2 {
                let first = pre_build_db
                    .first()
                    .and_then(|v| v["rms_db"].as_f64())
                    .unwrap_or(-96.0);
                let last = pre_build_db
                    .last()
                    .and_then(|v| v["rms_db"].as_f64())
                    .unwrap_or(-96.0);
                ((last - first) * 10.0).round() / 10.0
            } else {
                0.0
            };

            json!({
                "ok": true,
                "mode": "arc",
                "duration_s": (dur_s * 1000.0).round() / 1000.0,
                "title_drop_s": drop_s,
                "pre_build_rise_db": build_rise_db,
                "pre_build": pre_build_db,
                "drop_profile_10ms": drop_profile,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Declarative Multi-Bus Score Engine (`motion-audio-v2`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BpmKeyframe {
    pub beat: f64,
    pub bpm: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BusSpec {
    pub name: String,
    #[serde(default)]
    pub gain_db: f32,
    #[serde(default)]
    pub pan: f32,
    #[serde(default)]
    pub highpass_hz: Option<f32>,
    #[serde(default)]
    pub lowpass_hz: Option<f32>,
    #[serde(default)]
    pub reverb_send: f32,
    /// Optional trigger bus name (e.g. `"voice"`) that sidechain-ducks this bus
    /// smoothly whenever speech/signal is active on the trigger bus.
    #[serde(default)]
    pub duck_by_bus: Option<String>,
    /// Attenuation depth in dB when the trigger bus is active (negative, default `-10.0`).
    #[serde(default = "default_duck_db")]
    pub duck_db: f32,
    /// Smooth ducking attack time in seconds (default `0.08`).
    #[serde(default = "default_duck_attack_s")]
    pub duck_attack_s: f64,
    /// Smooth ducking release time in seconds (default `0.35`).
    #[serde(default = "default_duck_release_s")]
    pub duck_release_s: f64,
}

fn default_duck_db() -> f32 {
    -10.0
}
fn default_duck_attack_s() -> f64 {
    0.08
}
fn default_duck_release_s() -> f64 {
    0.35
}
fn default_voice_bus() -> String {
    "voice".to_string()
}
fn default_voice_fade_s() -> f64 {
    0.015
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScoreEvent {
    Slice {
        bus: String,
        source_path: String,
        #[serde(default)]
        at_s: Option<f64>,
        #[serde(default)]
        at_beat: Option<f64>,
        #[serde(default)]
        src_start_s: f64,
        #[serde(default)]
        src_end_s: Option<f64>,
        #[serde(default)]
        align_attack: bool,
        #[serde(default)]
        pitch_shift_semitones: f32,
        #[serde(default)]
        gain_db: f32,
        #[serde(default)]
        pan: f32,
        #[serde(default = "default_fade_s")]
        fade_in_s: f64,
        #[serde(default = "default_fade_s")]
        fade_out_s: f64,
    },
    LoopBed {
        bus: String,
        source_path: String,
        start_s: f64,
        end_s: f64,
        #[serde(default)]
        src_start_s: f64,
        #[serde(default)]
        src_end_s: Option<f64>,
        #[serde(default = "default_crossfade_s")]
        crossfade_s: f64,
        #[serde(default)]
        gain_db: f32,
    },
    SubDrone {
        bus: String,
        start_s: f64,
        end_s: f64,
        #[serde(default = "default_sub_hz")]
        freq_hz: f64,
        #[serde(default)]
        gain_db: f32,
        #[serde(default = "default_drone_fade")]
        fade_s: f64,
    },
    SubDrop {
        bus: String,
        #[serde(default)]
        at_s: Option<f64>,
        #[serde(default)]
        at_beat: Option<f64>,
        #[serde(default = "default_drop_dur")]
        duration_s: f64,
        #[serde(default = "default_drop_start_hz")]
        start_hz: f64,
        #[serde(default = "default_drop_end_hz")]
        end_hz: f64,
        #[serde(default)]
        gain_db: f32,
    },
    /// Spoken narration / voiceover segment placed at an exact timeline timestamp
    /// with gentle de-click fades and center pan (pairs with `duck_by_bus` on BGM).
    Voiceover {
        #[serde(default = "default_voice_bus")]
        bus: String,
        source_path: String,
        at_s: f64,
        #[serde(default)]
        gain_db: f32,
        #[serde(default = "default_voice_fade_s")]
        fade_s: f64,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScoreSpec {
    #[serde(default = "default_score_contract")]
    pub contract_version: String,
    #[serde(default = "default_sr")]
    pub sample_rate: u32,
    pub duration_s: f64,
    #[serde(default = "default_lufs")]
    pub target_lufs: f64,
    #[serde(default = "default_true_peak")]
    pub true_peak_db: f64,
    #[serde(default = "default_soft_clip_drive")]
    pub soft_clip_drive: f32,
    #[serde(default = "default_reverb_decay")]
    pub reverb_decay_s: f32,
    #[serde(default)]
    pub bpm_ramp: Vec<BpmKeyframe>,
    #[serde(default)]
    pub buses: Vec<BusSpec>,
    pub events: Vec<ScoreEvent>,
    #[serde(default)]
    pub cut_timestamps_s: Vec<f64>,
    #[serde(default = "default_fps_score")]
    pub fps: f64,
    #[serde(default)]
    pub title_drop_s: Option<f64>,
}

fn default_fade_s() -> f64 {
    0.008
}
fn default_crossfade_s() -> f64 {
    0.15
}
fn default_sub_hz() -> f64 {
    55.0
}
fn default_drone_fade() -> f64 {
    0.35
}
fn default_drop_dur() -> f64 {
    1.1
}
fn default_drop_start_hz() -> f64 {
    98.0
}
fn default_drop_end_hz() -> f64 {
    34.0
}
fn default_score_contract() -> String {
    SCORE_CONTRACT_VERSION.to_string()
}
fn default_sr() -> u32 {
    48000
}
fn default_lufs() -> f64 {
    -14.0
}
fn default_true_peak() -> f64 {
    -1.0
}
fn default_soft_clip_drive() -> f32 {
    1.15
}
fn default_reverb_decay() -> f32 {
    1.1
}
fn default_fps_score() -> f64 {
    24.0
}

/// Convert a beat index into exact seconds along a piecewise-linear BPM ramp.
pub fn beat_to_seconds(beat: f64, ramp: &[BpmKeyframe]) -> f64 {
    if beat <= 0.0 {
        return 0.0;
    }
    if ramp.is_empty() {
        return beat * 60.0 / 120.0;
    }
    let mut sorted = ramp.to_vec();
    sorted.sort_by(|a, b| a.beat.total_cmp(&b.beat));
    let mut elapsed = 0.0;
    let mut prev_b = 0.0;
    let mut prev_bpm = sorted[0].bpm.max(20.0);

    for kf in &sorted {
        let kb = kf.beat.max(prev_b);
        let kbpm = kf.bpm.max(20.0);
        if beat <= kb {
            let frac = if kb > prev_b {
                (beat - prev_b) / (kb - prev_b)
            } else {
                0.0
            };
            let end_bpm = prev_bpm + (kbpm - prev_bpm) * frac;
            let avg_bpm = 0.5 * (prev_bpm + end_bpm);
            elapsed += (beat - prev_b) * 60.0 / avg_bpm;
            return elapsed;
        }
        let avg_bpm = 0.5 * (prev_bpm + kbpm);
        elapsed += (kb - prev_b) * 60.0 / avg_bpm;
        prev_b = kb;
        prev_bpm = kbpm;
    }
    elapsed + (beat - prev_b) * 60.0 / prev_bpm
}

fn db_to_lin(db: f32) -> f32 {
    10.0f32.powf(db / 20.0)
}

fn pan_gains(pan: f32) -> (f32, f32) {
    let p = pan.clamp(-1.0, 1.0);
    let angle = (p + 1.0) * 0.25 * PI;
    (angle.cos(), angle.sin())
}

fn apply_biquad_stereo(samples: &mut [f32], sr: f32, cutoff_hz: f32, highpass: bool) {
    let fc = cutoff_hz.clamp(15.0, sr * 0.45);
    let w0 = 2.0 * PI * fc / sr;
    let cos_w0 = w0.cos();
    let alpha = w0.sin() / (2.0 * std::f32::consts::FRAC_1_SQRT_2);
    let a0 = 1.0 + alpha;
    let (b0, b1, b2) = if highpass {
        (
            (1.0 + cos_w0) * 0.5 / a0,
            -(1.0 + cos_w0) / a0,
            (1.0 + cos_w0) * 0.5 / a0,
        )
    } else {
        (
            (1.0 - cos_w0) * 0.5 / a0,
            (1.0 - cos_w0) / a0,
            (1.0 - cos_w0) * 0.5 / a0,
        )
    };
    let a1 = -2.0 * cos_w0 / a0;
    let a2 = (1.0 - alpha) / a0;

    for ch in 0..2 {
        let (mut x1, mut x2, mut y1, mut y2) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
        for frame in (ch..samples.len()).step_by(2) {
            let x0 = samples[frame];
            let y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2;
            x2 = x1;
            x1 = x0;
            y2 = y1;
            y1 = y0;
            samples[frame] = y0;
        }
    }
}

/// 4× oversampled `tanh` soft-clipper preventing inter-sample clipping distortion.
pub fn soft_clip_4x(samples: &mut [f32], drive: f32) {
    let d = drive.max(0.1);
    let norm = 1.0 / d.tanh();
    let frames = samples.len() / 2;
    if frames < 2 {
        return;
    }
    for ch in 0..2 {
        let mut prev = samples[ch];
        for i in 0..frames {
            let cur = samples[i * 2 + ch];
            let mut acc = 0.0f32;
            for sub in 0..4 {
                let t = (sub as f32 + 0.5) / 4.0;
                let s = prev + (cur - prev) * t;
                acc += (s * d).tanh() * norm;
            }
            samples[i * 2 + ch] = acc * 0.25;
            prev = cur;
        }
    }
}

/// Overlap-add `rustfft` stereo convolution room reverb using a deterministic synthetic
/// early-reflection + exponentially decaying velvet-noise impulse response.
fn convolve_stereo_reverb(send_stereo: &[f32], sr: u32, decay_s: f32) -> Vec<f32> {
    let frames = send_stereo.len() / 2;
    if frames == 0 || decay_s <= 0.05 {
        return vec![0.0; send_stereo.len()];
    }
    let ir_len = ((decay_s.clamp(0.15, 2.5) * sr as f32) as usize).min(sr as usize * 2);
    let mut ir_l = vec![0.0f32; ir_len];
    let mut ir_r = vec![0.0f32; ir_len];
    let mut rng: u64 = 0x5EED_C0DE_1234_5678;
    let mut next_f = || -> f32 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        ((rng >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    };
    let tau = (decay_s * sr as f32 / 6.91).max(1.0); // -60 dB at decay_s
    for i in 0..ir_len {
        let env = (-(i as f32) / tau).exp();
        // Sparse velvet noise + gentle density ramp
        if i % 7 == 0 {
            ir_l[i] = next_f() * env * 0.14;
        }
        if i % 7 == 3 {
            ir_r[i] = next_f() * env * 0.14;
        }
    }
    // Early reflections
    for &(ms, gain) in &[(13.0f32, 0.22f32), (27.0, 0.16), (41.0, 0.12)] {
        let idx = ((ms * 0.001 * sr as f32) as usize).min(ir_len.saturating_sub(1));
        ir_l[idx] += gain;
        ir_r[(idx + 97).min(ir_len.saturating_sub(1))] += gain * 0.92;
    }

    let n_fft = (frames + ir_len).next_power_of_two();
    let mut planner = FftPlanner::<f32>::new();
    let fwd = planner.plan_fft_forward(n_fft);
    let inv = planner.plan_fft_inverse(n_fft);

    let mut out = vec![0.0f32; send_stereo.len()];
    for ch in 0..2 {
        let mut x = vec![Complex::new(0.0f32, 0.0f32); n_fft];
        let mut h = vec![Complex::new(0.0f32, 0.0f32); n_fft];
        for i in 0..frames {
            x[i].re = send_stereo[i * 2 + ch];
        }
        let ir = if ch == 0 { &ir_l } else { &ir_r };
        for i in 0..ir_len {
            h[i].re = ir[i];
        }
        fwd.process(&mut x);
        fwd.process(&mut h);
        for k in 0..n_fft {
            x[k] *= h[k];
        }
        inv.process(&mut x);
        let scale = 1.0 / n_fft as f32;
        for i in 0..frames {
            out[i * 2 + ch] = x[i].re * scale;
        }
    }
    out
}

fn mix_slice_into_bus(
    bus: &mut [f32],
    sr: u32,
    src: &AudioBuffer,
    at_s: f64,
    src_start_s: f64,
    src_end_s: Option<f64>,
    align_attack: bool,
    pitch_shift_semitones: f32,
    gain_db: f32,
    pan: f32,
    fade_in_s: f64,
    fade_out_s: f64,
) {
    let stereo = src.to_stereo();
    let src_sr = stereo.sample_rate as f64;
    let i0 = (src_start_s.max(0.0) * src_sr).round() as usize;
    let i1 = src_end_s
        .map(|e| (e.max(src_start_s) * src_sr).round() as usize)
        .unwrap_or_else(|| stereo.num_frames())
        .min(stereo.num_frames());
    if i1 <= i0 + 4 {
        return;
    }

    // Attack peak detection within first 180ms if requested
    let mut attack_offset_src = 0usize;
    if align_attack {
        let search_len = ((0.18 * src_sr) as usize).min(i1 - i0);
        let mut best_mag = 0.0f32;
        for k in 0..search_len {
            let l = stereo.samples[(i0 + k) * 2].abs();
            let r = stereo.samples[(i0 + k) * 2 + 1].abs();
            let m = l.max(r);
            if m > best_mag {
                best_mag = m;
                attack_offset_src = k;
            }
        }
    }

    let pitch_ratio = 2.0f64.powf(pitch_shift_semitones as f64 / 12.0);
    let step = (src_sr / sr as f64) * pitch_ratio;
    let out_len = (((i1 - i0) as f64) / step).floor() as usize;
    if out_len == 0 {
        return;
    }
    let attack_offset_out = (attack_offset_src as f64 / step).round() as isize;
    let dst_start = (at_s * sr as f64).round() as isize - attack_offset_out;

    let lin = db_to_lin(gain_db);
    let (gl, gr) = pan_gains(pan);
    let fin = (fade_in_s.max(0.0) * sr as f64).round() as usize;
    let fout = (fade_out_s.max(0.0) * sr as f64).round() as usize;
    let bus_frames = bus.len() / 2;

    for k in 0..out_len {
        let di = dst_start + k as isize;
        if di < 0 || di as usize >= bus_frames {
            continue;
        }
        let pos = i0 as f64 + k as f64 * step;
        let idx0 = (pos.floor() as usize).min(i1 - 1);
        let idx1 = (idx0 + 1).min(i1 - 1);
        let frac = (pos - idx0 as f64) as f32;
        let sl = stereo.samples[idx0 * 2] * (1.0 - frac) + stereo.samples[idx1 * 2] * frac;
        let sr_s =
            stereo.samples[idx0 * 2 + 1] * (1.0 - frac) + stereo.samples[idx1 * 2 + 1] * frac;

        let mut env = 1.0f32;
        if fin > 0 && k < fin {
            env *= 0.5 - 0.5 * (PI * k as f32 / fin as f32).cos();
        }
        if fout > 0 && k + fout >= out_len {
            let rem = out_len - 1 - k;
            env *= 0.5 - 0.5 * (PI * rem as f32 / fout as f32).cos();
        }
        let d = di as usize;
        bus[d * 2] += sl * env * lin * gl;
        bus[d * 2 + 1] += sr_s * env * lin * gr;
    }
}

/// Render a declarative `ScoreSpec` in pure Rust, returning the master `AudioBuffer`,
/// per-bus stems, and automatic `cuts` + `arc` verification receipt.
pub fn render_score_buffer(
    spec: &ScoreSpec,
    base_dir: &Path,
    ffmpeg: Option<&Path>,
) -> io::Result<(AudioBuffer, BTreeMap<String, AudioBuffer>, Value)> {
    let sr = spec.sample_rate.max(8000);
    let total_frames = ((spec.duration_s.max(0.1) * sr as f64).ceil() as usize).max(1);

    let mut bus_configs: BTreeMap<String, BusSpec> = BTreeMap::new();
    for b in &spec.buses {
        bus_configs.insert(b.name.clone(), b.clone());
    }
    let mut bus_buffers: BTreeMap<String, Vec<f32>> = BTreeMap::new();
    let mut stem_cache: BTreeMap<String, AudioBuffer> = BTreeMap::new();

    for ev in &spec.events {
        match ev {
            ScoreEvent::Slice {
                bus,
                source_path,
                at_s,
                at_beat,
                src_start_s,
                src_end_s,
                align_attack,
                pitch_shift_semitones,
                gain_db,
                pan,
                fade_in_s,
                fade_out_s,
            } => {
                let resolved = resolve_path(base_dir, source_path);
                let key = resolved.to_string_lossy().into_owned();
                if !stem_cache.contains_key(&key) {
                    let loaded = load_audio_file(&resolved, ffmpeg, Some(sr))?;
                    stem_cache.insert(key.clone(), loaded);
                }
                let src = &stem_cache[&key];
                let t = at_s
                    .or_else(|| at_beat.map(|b| beat_to_seconds(b, &spec.bpm_ramp)))
                    .unwrap_or(0.0);
                let buf = bus_buffers
                    .entry(bus.clone())
                    .or_insert_with(|| vec![0.0; total_frames * 2]);
                mix_slice_into_bus(
                    buf,
                    sr,
                    src,
                    t,
                    *src_start_s,
                    *src_end_s,
                    *align_attack,
                    *pitch_shift_semitones,
                    *gain_db,
                    *pan,
                    *fade_in_s,
                    *fade_out_s,
                );
            }
            ScoreEvent::LoopBed {
                bus,
                source_path,
                start_s,
                end_s,
                src_start_s,
                src_end_s,
                crossfade_s,
                gain_db,
            } => {
                let resolved = resolve_path(base_dir, source_path);
                let key = resolved.to_string_lossy().into_owned();
                if !stem_cache.contains_key(&key) {
                    let loaded = load_audio_file(&resolved, ffmpeg, Some(sr))?;
                    stem_cache.insert(key.clone(), loaded);
                }
                let src = &stem_cache[&key];
                let seg_end = src_end_s.unwrap_or_else(|| src.duration_s());
                let seg_len = (seg_end - *src_start_s).max(0.2);
                let xfade = crossfade_s.clamp(0.02, seg_len * 0.4);
                let step = (seg_len - xfade).max(0.1);
                let buf = bus_buffers
                    .entry(bus.clone())
                    .or_insert_with(|| vec![0.0; total_frames * 2]);
                let mut cursor = *start_s;
                while cursor < *end_s {
                    let remain = (*end_s - cursor).min(seg_len);
                    mix_slice_into_bus(
                        buf,
                        sr,
                        src,
                        cursor,
                        *src_start_s,
                        Some(*src_start_s + remain),
                        false,
                        0.0,
                        *gain_db,
                        0.0,
                        xfade,
                        xfade,
                    );
                    cursor += step;
                }
            }
            ScoreEvent::SubDrone {
                bus,
                start_s,
                end_s,
                freq_hz,
                gain_db,
                fade_s,
            } => {
                let buf = bus_buffers
                    .entry(bus.clone())
                    .or_insert_with(|| vec![0.0; total_frames * 2]);
                let i0 = (start_s.max(0.0) * sr as f64).round() as usize;
                let i1 = ((end_s.max(*start_s) * sr as f64).round() as usize).min(total_frames);
                let fade = (fade_s.max(0.005) * sr as f64).round() as usize;
                let lin = db_to_lin(*gain_db);
                let len = i1.saturating_sub(i0);
                for k in 0..len {
                    let t = k as f64 / sr as f64;
                    let phase = 2.0 * std::f64::consts::PI * *freq_hz * t;
                    let val = (phase.sin() * 0.85 + (2.0 * phase).sin() * 0.15) as f32;
                    let mut env = 1.0f32;
                    if k < fade {
                        env *= k as f32 / fade.max(1) as f32;
                    }
                    if k + fade >= len {
                        env *= (len - 1 - k) as f32 / fade.max(1) as f32;
                    }
                    let d = i0 + k;
                    buf[d * 2] += val * env * lin;
                    buf[d * 2 + 1] += val * env * lin;
                }
            }
            ScoreEvent::SubDrop {
                bus,
                at_s,
                at_beat,
                duration_s,
                start_hz,
                end_hz,
                gain_db,
            } => {
                let buf = bus_buffers
                    .entry(bus.clone())
                    .or_insert_with(|| vec![0.0; total_frames * 2]);
                let t0 = at_s
                    .or_else(|| at_beat.map(|b| beat_to_seconds(b, &spec.bpm_ramp)))
                    .unwrap_or(0.0);
                let i0 = (t0.max(0.0) * sr as f64).round() as usize;
                let len = ((duration_s.max(0.05) * sr as f64).round() as usize)
                    .min(total_frames.saturating_sub(i0));
                let lin = db_to_lin(*gain_db);
                let mut phase = 0.0f64;
                for k in 0..len {
                    let frac = k as f64 / len.max(1) as f64;
                    let hz = start_hz * (end_hz / start_hz.max(1.0)).powf(frac);
                    phase += 2.0 * std::f64::consts::PI * hz / sr as f64;
                    let env =
                        ((-3.8 * frac).exp() * (k as f64 / (sr as f64 * 0.004)).min(1.0)) as f32;
                    let val = (phase.sin() as f32) * env * lin;
                    let d = i0 + k;
                    buf[d * 2] += val;
                    buf[d * 2 + 1] += val;
                }
            }
            ScoreEvent::Voiceover {
                bus,
                source_path,
                at_s,
                gain_db,
                fade_s,
            } => {
                let resolved = resolve_path(base_dir, source_path);
                let key = resolved.to_string_lossy().into_owned();
                if !stem_cache.contains_key(&key) {
                    let loaded = load_audio_file(&resolved, ffmpeg, Some(sr))?;
                    stem_cache.insert(key.clone(), loaded);
                }
                let src = &stem_cache[&key];
                let buf = bus_buffers
                    .entry(bus.clone())
                    .or_insert_with(|| vec![0.0; total_frames * 2]);
                mix_slice_into_bus(
                    buf, sr, src, *at_s, 0.0, None, false, 0.0, *gain_db, 0.0, *fade_s, *fade_s,
                );
            }
        }
    }

    // Pass 1: apply per-bus EQ/gain/pan into processed bus buffers so sidechain triggers
    // reflect post-EQ speech energy before ducking dependent buses.
    let mut processed_buses: BTreeMap<String, Vec<f32>> = BTreeMap::new();
    for (name, mut buf) in bus_buffers {
        if let Some(cfg) = bus_configs.get(&name) {
            if let Some(hp) = cfg.highpass_hz {
                apply_biquad_stereo(&mut buf, sr as f32, hp, true);
            }
            if let Some(lp) = cfg.lowpass_hz {
                apply_biquad_stereo(&mut buf, sr as f32, lp, false);
            }
            let gain = db_to_lin(cfg.gain_db);
            let (gl, gr) = pan_gains(cfg.pan);
            for i in 0..total_frames {
                buf[i * 2] *= gain * gl;
                buf[i * 2 + 1] *= gain * gr;
            }
        }
        processed_buses.insert(name, buf);
    }

    // Pass 2: compute smooth speech-activity sidechain envelopes and duck target buses.
    let mut duck_envelopes: BTreeMap<String, Vec<f32>> = BTreeMap::new();
    let mut ducked_buses: Vec<String> = Vec::new();
    for (name, cfg) in &bus_configs {
        let Some(trigger_name) = cfg.duck_by_bus.as_deref().filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        if trigger_name == name {
            continue;
        }
        if let Some(trigger_buf) = processed_buses.get(trigger_name) {
            let env =
                compute_sidechain_envelope(trigger_buf, sr, cfg.duck_attack_s, cfg.duck_release_s);
            duck_envelopes.insert(name.clone(), env);
            ducked_buses.push(format!("{name}<-{trigger_name}({:.1}dB)", cfg.duck_db));
        }
    }
    for (name, env) in &duck_envelopes {
        if let (Some(buf), Some(cfg)) = (processed_buses.get_mut(name), bus_configs.get(name)) {
            let depth_db = cfg.duck_db.min(0.0).clamp(-36.0, 0.0);
            for i in 0..total_frames {
                let atten = db_to_lin(depth_db * env[i]);
                buf[i * 2] *= atten;
                buf[i * 2 + 1] *= atten;
            }
        }
    }

    // Pass 3: accumulate master & reverb send, retaining final per-bus stems.
    let mut master = vec![0.0f32; total_frames * 2];
    let mut reverb_send = vec![0.0f32; total_frames * 2];
    let mut stems_out = BTreeMap::new();
    let voice_presence_ratio = processed_buses
        .get("voice")
        .or_else(|| processed_buses.get("narration"))
        .map(|buf| compute_activity_ratio(buf, sr));

    for (name, buf) in processed_buses {
        let rev = bus_configs
            .get(&name)
            .map(|c| c.reverb_send.clamp(0.0, 1.0))
            .unwrap_or(0.0);
        for i in 0..total_frames {
            let l = buf[i * 2];
            let r = buf[i * 2 + 1];
            master[i * 2] += l;
            master[i * 2 + 1] += r;
            if rev > 1e-4 {
                reverb_send[i * 2] += l * rev;
                reverb_send[i * 2 + 1] += r * rev;
            }
        }
        stems_out.insert(
            name,
            AudioBuffer {
                sample_rate: sr,
                channels: 2,
                samples: buf,
            },
        );
    }

    let wet = convolve_stereo_reverb(&reverb_send, sr, spec.reverb_decay_s);
    for i in 0..master.len() {
        master[i] += wet[i];
    }

    // 4x oversampled tanh soft-clipper
    soft_clip_4x(&mut master, spec.soft_clip_drive);

    // Pure-Rust ITU-R BS.1770-4 K-weighted loudness trim to target_lufs (then FFmpeg loudnorm refines to ±0.15 LUFS)
    let cur_lufs = measure_k_weighted_lufs(&master, sr);
    let peak = master.iter().map(|x| x.abs()).fold(0.0f32, f32::max);
    if cur_lufs > -70.0 && peak > 1e-5 {
        let desired_gain_db = (spec.target_lufs - cur_lufs).clamp(-24.0, 24.0) as f32;
        let max_gain_for_tp =
            (db_to_lin(spec.true_peak_db as f32) / peak).min(db_to_lin(desired_gain_db));
        for s in &mut master {
            *s = (*s * max_gain_for_tp).clamp(-0.999, 0.999);
        }
    }

    let master_buf = AudioBuffer {
        sample_rate: sr,
        channels: 2,
        samples: master,
    };

    let cuts_report = if !spec.cut_timestamps_s.is_empty() {
        Some(analyze_audio_buffer(
            &master_buf,
            AudioAnalyzeMode::Cuts,
            Some(&spec.cut_timestamps_s),
            spec.fps,
            spec.title_drop_s,
        ))
    } else {
        None
    };
    let arc_report = analyze_audio_buffer(
        &master_buf,
        AudioAnalyzeMode::Arc,
        None,
        spec.fps,
        spec.title_drop_s,
    );
    let audio_qa = compute_audio_qa(&master_buf, &ducked_buses, voice_presence_ratio);
    let receipt = json!({
        "ok": true,
        "contract_version": spec.contract_version,
        "sample_rate": sr,
        "duration_s": (master_buf.duration_s() * 1000.0).round() / 1000.0,
        "target_lufs": spec.target_lufs,
        "true_peak_db": spec.true_peak_db,
        "buses": stems_out.keys().cloned().collect::<Vec<_>>(),
        "ducked_buses": ducked_buses,
        "rms_db": (rms_db(&master_buf.samples) * 10.0).round() / 10.0,
        "audio_qa": audio_qa,
        "cuts_verification": cuts_report,
        "arc_verification": arc_report,
    });

    Ok((master_buf, stems_out, receipt))
}

/// Compute a smooth `[0.0, 1.0]` speech-activity envelope from a stereo trigger bus
/// using a 20 ms short-term RMS detector and exponential attack/release smoothing
/// (ITU/EBU speech gate at `-38 dBFS`).
fn compute_sidechain_envelope(stereo: &[f32], sr: u32, attack_s: f64, release_s: f64) -> Vec<f32> {
    let frames = stereo.len() / 2;
    if frames == 0 {
        return Vec::new();
    }
    let win = ((sr as f64 * 0.020).round() as usize).max(1);
    let mut sq = vec![0.0f64; frames];
    for i in 0..frames {
        let l = stereo[i * 2] as f64;
        let r = stereo[i * 2 + 1] as f64;
        sq[i] = 0.5 * (l * l + r * r);
    }
    let mut prefix = vec![0.0f64; frames + 1];
    for i in 0..frames {
        prefix[i + 1] = prefix[i] + sq[i];
    }

    let attack_coeff = (-1.0 / (attack_s.max(0.005) * sr as f64)).exp() as f32;
    let release_coeff = (-1.0 / (release_s.max(0.02) * sr as f64)).exp() as f32;
    // Speech activity ramps linearly between -42 dBFS (0.0) and -24 dBFS (1.0).
    let low_db = -42.0f32;
    let span_db = 18.0f32;

    let mut env = vec![0.0f32; frames];
    let mut cur = 0.0f32;
    for (i, slot) in env.iter_mut().enumerate() {
        let lo = i.saturating_sub(win / 2);
        let hi = (i + win / 2 + 1).min(frames);
        let mean_sq = (prefix[hi] - prefix[lo]) / (hi - lo).max(1) as f64;
        let rms = mean_sq.sqrt().max(1e-8) as f32;
        let db = 20.0 * rms.log10();
        let target = ((db - low_db) / span_db).clamp(0.0, 1.0);
        let coeff = if target > cur {
            attack_coeff
        } else {
            release_coeff
        };
        cur = target + coeff * (cur - target);
        *slot = cur.clamp(0.0, 1.0);
    }
    env
}

fn compute_activity_ratio(stereo: &[f32], sr: u32) -> f64 {
    let frames = stereo.len() / 2;
    if frames == 0 {
        return 0.0;
    }
    let hop = ((sr as f64 * 0.05).round() as usize).max(1);
    let mut active = 0usize;
    let mut blocks = 0usize;
    let thresh_sq = (db_to_lin(-40.0) as f64).powi(2);
    for start in (0..frames).step_by(hop) {
        let end = (start + hop).min(frames);
        let mut acc = 0.0f64;
        for i in start..end {
            let l = stereo[i * 2] as f64;
            let r = stereo[i * 2 + 1] as f64;
            acc += 0.5 * (l * l + r * r);
        }
        if acc / (end - start).max(1) as f64 > thresh_sq {
            active += 1;
        }
        blocks += 1;
    }
    ((active as f64 / blocks.max(1) as f64) * 1000.0).round() / 1000.0
}

/// Pure-Rust ITU-R BS.1770-4 K-weighted integrated loudness estimator (LUFS) for
/// interleaved stereo buffers at 48 kHz (exact stage-1 high-shelf + stage-2 RLB high-pass).
pub fn measure_k_weighted_lufs(stereo: &[f32], sample_rate: u32) -> f64 {
    let frames = stereo.len() / 2;
    if frames == 0 {
        return -96.0;
    }
    // ITU-R BS.1770-4 exact biquad coefficients for 48 kHz (also accurate within ~0.3 LU at 44.1 kHz).
    let _ = sample_rate;
    const S1_B: [f64; 3] = [1.53512485958697, -2.69169618940638, 1.19839281085285];
    const S1_A: [f64; 2] = [-1.69065929318241, 0.73248077421585];
    const S2_B: [f64; 3] = [1.0, -2.0, 1.0];
    const S2_A: [f64; 2] = [-1.99004745483398, 0.99007225036621];

    let apply_biquad = |input: &[f64], b: [f64; 3], a: [f64; 2]| -> Vec<f64> {
        let mut out = vec![0.0f64; input.len()];
        let (mut x1, mut x2, mut y1, mut y2) = (0.0, 0.0, 0.0, 0.0);
        for (i, &x0) in input.iter().enumerate() {
            let y0 = b[0] * x0 + b[1] * x1 + b[2] * x2 - a[0] * y1 - a[1] * y2;
            out[i] = y0;
            x2 = x1;
            x1 = x0;
            y2 = y1;
            y1 = y0;
        }
        out
    };

    let mut ch_l = Vec::with_capacity(frames);
    let mut ch_r = Vec::with_capacity(frames);
    for i in 0..frames {
        ch_l.push(stereo[i * 2] as f64);
        ch_r.push(stereo[i * 2 + 1] as f64);
    }
    let kl = apply_biquad(&apply_biquad(&ch_l, S1_B, S1_A), S2_B, S2_A);
    let kr = apply_biquad(&apply_biquad(&ch_r, S1_B, S1_A), S2_B, S2_A);

    // 400 ms gating blocks with 75% overlap (100 ms hop) per ITU-R BS.1770-4
    let block = ((sample_rate as f64 * 0.4).round() as usize)
        .max(1)
        .min(frames);
    let hop = ((sample_rate as f64 * 0.1).round() as usize).max(1);
    let mut block_powers = Vec::new();
    let mut start = 0usize;
    while start + block <= frames {
        let mut sum = 0.0f64;
        for i in start..(start + block) {
            sum += kl[i] * kl[i] + kr[i] * kr[i];
        }
        let z = sum / block as f64;
        let lufs = -0.691 + 10.0 * z.max(1e-12).log10();
        if lufs > -70.0 {
            block_powers.push(z);
        }
        start += hop;
    }
    if block_powers.is_empty() {
        let mut sum = 0.0f64;
        for i in 0..frames {
            sum += kl[i] * kl[i] + kr[i] * kr[i];
        }
        let z = sum / frames as f64;
        return (-0.691 + 10.0 * z.max(1e-12).log10()).max(-96.0);
    }
    let mean_abs = block_powers.iter().sum::<f64>() / block_powers.len() as f64;
    let rel_thresh = mean_abs * 10.0f64.powf(-10.0 / 10.0);
    let gated: Vec<f64> = block_powers
        .into_iter()
        .filter(|&z| z >= rel_thresh)
        .collect();
    let final_z = if gated.is_empty() {
        mean_abs
    } else {
        gated.iter().sum::<f64>() / gated.len() as f64
    };
    ((-0.691 + 10.0 * final_z.max(1e-12).log10()) * 10.0).round() / 10.0
}

/// Synthesize a clean, royalty-free stereo ambient pad WAV for zero-cost background music
/// (`ambient_editorial`, `ambient_tech`, `ambient_warm`).
pub fn synthesize_ambient_bgm_wav(
    preset: &str,
    duration_s: f64,
    out_wav: &Path,
) -> io::Result<AudioBuffer> {
    const SR: u32 = 48000;
    let dur = duration_s.clamp(1.0, 3600.0);
    let frames = (dur * SR as f64).round() as usize;
    let chords: &[[f64; 4]] = match preset.trim().to_ascii_lowercase().as_str() {
        "ambient_tech" | "midnight_tech" => &[
            [130.81, 196.00, 246.94, 293.66], // Cmaj9
            [110.00, 164.81, 220.00, 261.63], // Am7
            [146.83, 220.00, 261.63, 329.63], // Dm9
            [98.00, 196.00, 246.94, 293.66],  // G6
        ],
        "ambient_warm" | "warm_studio" => &[
            [174.61, 220.00, 261.63, 329.63], // Fmaj7
            [130.81, 196.00, 246.94, 329.63], // Cmaj7
            [146.83, 220.00, 261.63, 349.23], // Dm7
            [196.00, 246.94, 293.66, 392.00], // G
        ],
        _ => &[
            [146.83, 220.00, 277.18, 329.63], // Dmaj9
            [123.47, 185.00, 220.00, 293.66], // Bm7
            [98.00, 146.83, 196.00, 246.94],  // Gmaj7
            [110.00, 164.81, 220.00, 277.18], // A6
        ],
    };

    let bar_s = 4.0f64;
    let mut samples = vec![0.0f32; frames * 2];
    for i in 0..frames {
        let t = i as f64 / SR as f64;
        let bar_pos = t / bar_s;
        let bar_idx = (bar_pos.floor() as usize) % chords.len();
        let next_idx = (bar_idx + 1) % chords.len();
        let frac = bar_pos - bar_pos.floor();
        let xfade = if frac > 0.85 {
            (frac - 0.85) / 0.15
        } else {
            0.0
        };
        let c_a = chords[bar_idx];
        let c_b = chords[next_idx];
        let swell = 0.72 + 0.28 * (2.0 * std::f64::consts::PI * t / (bar_s * 2.0)).sin();

        let mut l = 0.0f64;
        let mut r = 0.0f64;
        for (k, (&fa, &fb)) in c_a.iter().zip(c_b.iter()).enumerate() {
            let amp = 0.075 / (1.0 + k as f64 * 0.35);
            let detune_l = 1.0 - 0.0018 * (k as f64 + 1.0);
            let detune_r = 1.0 + 0.0018 * (k as f64 + 1.0);
            let va = (2.0 * std::f64::consts::PI * fa * detune_l * t).sin()
                + 0.22 * (4.0 * std::f64::consts::PI * fa * detune_l * t).sin();
            let vb = (2.0 * std::f64::consts::PI * fb * detune_l * t).sin()
                + 0.22 * (4.0 * std::f64::consts::PI * fb * detune_l * t).sin();
            let vr_a = (2.0 * std::f64::consts::PI * fa * detune_r * t).sin()
                + 0.22 * (4.0 * std::f64::consts::PI * fa * detune_r * t).sin();
            let vr_b = (2.0 * std::f64::consts::PI * fb * detune_r * t).sin()
                + 0.22 * (4.0 * std::f64::consts::PI * fb * detune_r * t).sin();
            l += amp * (va * (1.0 - xfade) + vb * xfade);
            r += amp * (vr_a * (1.0 - xfade) + vr_b * xfade);
        }
        let fade_in = (t / 0.6).min(1.0);
        let fade_out = ((dur - t) / 0.8).clamp(0.0, 1.0);
        let env = swell * fade_in * fade_out;
        samples[i * 2] = (l * env) as f32;
        samples[i * 2 + 1] = (r * env) as f32;
    }

    let buf = AudioBuffer {
        sample_rate: SR,
        channels: 2,
        samples,
    };
    write_wav_file(&buf, out_wav)?;
    Ok(buf)
}

pub fn compute_audio_qa(
    buf: &AudioBuffer,
    ducked_buses: &[String],
    voice_presence_ratio: Option<f64>,
) -> Value {
    let stereo = buf.to_stereo();
    let peak = stereo
        .samples
        .iter()
        .map(|s| s.abs())
        .fold(0.0f32, f32::max);
    let peak_dbfs = if peak > 1e-8 {
        ((20.0 * peak.log10() as f64) * 10.0).round() / 10.0
    } else {
        -96.0
    };
    let rms = (rms_db(&stereo.samples) * 10.0).round() / 10.0;
    let integrated_lufs = measure_k_weighted_lufs(&stereo.samples, stereo.sample_rate);
    let active_ratio = compute_activity_ratio(&stereo.samples, stereo.sample_rate);
    let silence_ratio = ((1.0 - active_ratio).max(0.0) * 1000.0).round() / 1000.0;
    let is_silent = peak < 1e-4 || rms < -60.0;
    json!({
        "ok": !is_silent,
        "duration_s": (buf.duration_s() * 1000.0).round() / 1000.0,
        "sample_rate": buf.sample_rate,
        "channels": buf.channels,
        "rms_dbfs": rms,
        "integrated_lufs": integrated_lufs,
        "peak_dbfs": peak_dbfs,
        "silence_ratio": silence_ratio,
        "is_silent": is_silent,
        "ducked_buses": ducked_buses,
        "voice_presence_ratio": voice_presence_ratio,
    })
}

/// Pure-Rust broadcast mixer for a voiceover narration track and/or looping background music
/// track with smooth sidechain ducking and EBU R128 loudness normalization.
pub fn mix_narration_with_bgm(
    narration_path: Option<&Path>,
    bgm_path: Option<&Path>,
    duration_s: f64,
    bgm_gain_db: f32,
    duck_bgm_db: f32,
    out_wav: &Path,
    base_dir: &Path,
    ffmpeg: Option<&Path>,
) -> io::Result<Value> {
    if narration_path.is_none() && bgm_path.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "mix_narration_with_bgm requires narration_path and/or bgm_path",
        ));
    }
    let mut buses = Vec::new();
    let mut events = Vec::new();
    let mut effective_dur = duration_s.max(0.1);

    if let Some(narr) = narration_path {
        if let Ok(loaded) = load_audio_file(narr, ffmpeg, Some(48000)) {
            effective_dur = effective_dur.max(loaded.duration_s());
        }
        buses.push(BusSpec {
            name: "voice".into(),
            gain_db: 0.0,
            pan: 0.0,
            highpass_hz: Some(80.0),
            lowpass_hz: None,
            reverb_send: 0.0,
            duck_by_bus: None,
            duck_db: 0.0,
            duck_attack_s: 0.08,
            duck_release_s: 0.35,
        });
        events.push(ScoreEvent::Voiceover {
            bus: "voice".into(),
            source_path: narr.to_string_lossy().into_owned(),
            at_s: 0.0,
            gain_db: 0.0,
            fade_s: 0.015,
        });
    }

    if let Some(bgm) = bgm_path {
        buses.push(BusSpec {
            name: "bgm".into(),
            gain_db: bgm_gain_db,
            pan: 0.0,
            highpass_hz: Some(30.0),
            lowpass_hz: None,
            reverb_send: 0.0,
            duck_by_bus: narration_path.map(|_| "voice".to_string()),
            duck_db: duck_bgm_db.min(0.0),
            duck_attack_s: 0.08,
            duck_release_s: 0.35,
        });
        events.push(ScoreEvent::LoopBed {
            bus: "bgm".into(),
            source_path: bgm.to_string_lossy().into_owned(),
            start_s: 0.0,
            end_s: effective_dur,
            src_start_s: 0.0,
            src_end_s: None,
            crossfade_s: 0.35,
            gain_db: 0.0,
        });
    }

    let spec = ScoreSpec {
        contract_version: SCORE_CONTRACT_VERSION.to_string(),
        sample_rate: 48000,
        duration_s: effective_dur,
        target_lufs: -14.0,
        true_peak_db: -1.0,
        soft_clip_drive: 1.05,
        reverb_decay_s: 0.0,
        bpm_ramp: Vec::new(),
        buses,
        events,
        cut_timestamps_s: Vec::new(),
        fps: 24.0,
        title_drop_s: None,
    };
    render_score_to_file(&spec, base_dir, out_wav, None, ffmpeg)
}

/// Format seconds as a WebVTT timestamp (`HH:MM:SS.mmm`).
pub fn format_vtt_timestamp(seconds: f64) -> String {
    let clamped = seconds.max(0.0);
    let total_ms = (clamped * 1000.0).round() as u64;
    let h = total_ms / 3_600_000;
    let rem = total_ms % 3_600_000;
    let m = rem / 60_000;
    let rem = rem % 60_000;
    let s = rem / 1000;
    let ms = rem % 1000;
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

/// Convert SRT text (or cue tuples) into valid WebVTT text for native browser `<track>` playback.
pub fn srt_to_vtt(srt_text: &str) -> String {
    let (entries, _) = crate::motion::srt::parse_srt(srt_text);
    let mut out = String::from("WEBVTT\n\n");
    for (idx, e) in entries.iter().enumerate() {
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            idx + 1,
            format_vtt_timestamp(e.start),
            format_vtt_timestamp(e.end),
            e.text.trim()
        ));
    }
    out
}

/// Input segment for `stitch_narration_segments`.
#[derive(Clone, Debug)]
pub struct NarrationSegmentInput {
    pub id: String,
    pub text: String,
    pub audio_path: std::path::PathBuf,
    pub pause_after_s: f64,
}

const NARRATION_SR: u32 = 48_000;

/// Positions in the stitched WAV. The subtitle ends before the pause.
pub(super) struct NarrationCue {
    start: usize,
    end: usize,
    slot_end: usize,
}

pub(super) struct StitchedNarration {
    pub(super) cues: Vec<NarrationCue>,
    pub(super) duration_s: f64,
    audio_qa: Value,
}

// Quantize once to the precision shared by the receipt, SRT and WebVTT.
fn caption_seconds(samples: usize) -> f64 {
    let sr = u128::from(NARRATION_SR);
    let millis = (samples as u128 * 1000 + sr / 2) / sr;
    millis as f64 / 1000.0
}

impl NarrationCue {
    pub(super) fn start_s(&self) -> f64 {
        caption_seconds(self.start)
    }

    pub(super) fn end_s(&self) -> f64 {
        caption_seconds(self.end)
    }

    pub(super) fn slot_duration_s(&self) -> f64 {
        caption_seconds(self.slot_end - self.start)
    }

    pub(super) fn shot_frames(&self, rate: FrameRate, start_frame: usize) -> usize {
        // Every cutlist shot needs a frame, even when two boundaries land
        // on the same frame. Later shots can absorb that extra frame.
        rate.first_frame_at_tick(self.slot_end as u64, NARRATION_SR)
            .saturating_sub(start_frame)
            .max(1)
    }
}

pub(super) fn stitch_narration_track(
    segments: &[NarrationSegmentInput],
    out_wav: &Path,
    srt_out: Option<&Path>,
    vtt_out: Option<&Path>,
    ffmpeg: Option<&Path>,
) -> io::Result<StitchedNarration> {
    if segments.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "stitch_narration_segments requires at least one segment",
        ));
    }
    let mut master_buf = AudioBuffer::new(NARRATION_SR, 2, 0);
    let mut cues = Vec::with_capacity(segments.len());
    let mut srt_buf = String::new();
    let mut vtt_buf = String::from("WEBVTT\n\n");

    for (idx, seg) in segments.iter().enumerate() {
        let buf = load_audio_file(&seg.audio_path, ffmpeg, Some(NARRATION_SR))?.to_stereo();
        let seg_frames = buf.num_frames();
        let pause_frames = (seg.pause_after_s.max(0.0) * NARRATION_SR as f64).round() as usize;
        let start = master_buf.num_frames();
        let end = start + seg_frames;
        let slot_end = end + pause_frames;
        master_buf.samples.resize(slot_end * 2, 0.0);
        let fade = ((0.008 * NARRATION_SR as f64).round() as usize).min(seg_frames / 4);
        for k in 0..seg_frames {
            let mut env = 1.0f32;
            if fade > 0 && k < fade {
                env *= k as f32 / fade as f32;
            }
            if fade > 0 && k + fade >= seg_frames {
                env *= (seg_frames - 1 - k) as f32 / fade as f32;
            }
            let dst = start + k;
            master_buf.samples[dst * 2] = buf.samples[k * 2] * env;
            master_buf.samples[dst * 2 + 1] = buf.samples[k * 2 + 1] * env;
        }
        let cue = NarrationCue {
            start,
            end,
            slot_end,
        };
        let start_s = cue.start_s();
        let end_s = cue.end_s();
        cues.push(cue);
        let clean_text = seg.text.trim();
        srt_buf.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            idx + 1,
            crate::motion::srt::format_timestamp(start_s),
            crate::motion::srt::format_timestamp(end_s),
            clean_text
        ));
        vtt_buf.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            idx + 1,
            format_vtt_timestamp(start_s),
            format_vtt_timestamp(end_s),
            clean_text
        ));
    }

    if master_buf.samples.is_empty() {
        master_buf.samples.resize(2, 0.0);
    }
    write_wav_file(&master_buf, out_wav)?;

    if let Some(sp) = srt_out {
        if let Some(parent) = sp.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(sp, &srt_buf)?;
    }
    if let Some(vp) = vtt_out {
        if let Some(parent) = vp.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(vp, &vtt_buf)?;
    }

    Ok(StitchedNarration {
        cues,
        duration_s: master_buf.duration_s(),
        audio_qa: compute_audio_qa(&master_buf, &[], Some(1.0)),
    })
}

/// Stitch synthesized speech into a 48 kHz stereo WAV, emit SRT and WebVTT
/// captions, and recommend shot lengths on the cumulative audio timeline.
pub fn stitch_narration_segments(
    segments: &[NarrationSegmentInput],
    out_wav: &Path,
    srt_out: Option<&Path>,
    vtt_out: Option<&Path>,
    ffmpeg: Option<&Path>,
) -> io::Result<Value> {
    let track = stitch_narration_track(segments, out_wav, srt_out, vtt_out, ffmpeg)?;
    let rate24 = FrameRate::from_fps(24.0);
    let rate30 = FrameRate::from_fps(30.0);
    let (mut total24, mut total30) = (0, 0);
    let mut cues = Vec::with_capacity(segments.len());
    for (idx, (seg, cue)) in segments.iter().zip(&track.cues).enumerate() {
        let frames24 = cue.shot_frames(rate24, total24);
        let frames30 = cue.shot_frames(rate30, total30);
        total24 += frames24;
        total30 += frames30;
        cues.push(json!({
            "id": seg.id,
            "index": idx + 1,
            "text": seg.text.trim(),
            "start_s": cue.start_s(),
            "end_s": cue.end_s(),
            "duration_s": caption_seconds(cue.end - cue.start),
            "slot_duration_s": cue.slot_duration_s(),
            "pause_after_s": caption_seconds(cue.slot_end - cue.end),
            "recommended_frames_24fps": frames24,
            "recommended_frames_30fps": frames30,
            "segment_path": seg.audio_path.to_string_lossy(),
        }));
    }
    Ok(json!({
        "ok": track.audio_qa["ok"],
        "output_path": out_wav.to_string_lossy(),
        "srt_path": srt_out.map(|p| p.to_string_lossy().into_owned()),
        "vtt_path": vtt_out.map(|p| p.to_string_lossy().into_owned()),
        "segment_count": cues.len(),
        "total_duration_s": track.audio_qa["duration_s"],
        "recommended_total_frames_24fps": total24,
        "recommended_total_frames_30fps": total30,
        "timeline_cues": cues,
        "audio_qa": track.audio_qa,
    }))
}

/// Render a declarative `ScoreSpec` to WAV on disk, optionally export per-bus stem WAVs,
/// and run iterative FFmpeg EBU R128 `loudnorm` refinement (target ±0.15 LUFS) when FFmpeg
/// is available.
pub fn render_score_to_file(
    spec: &ScoreSpec,
    base_dir: &Path,
    out_wav: &Path,
    stems_dir: Option<&Path>,
    ffmpeg: Option<&Path>,
) -> io::Result<Value> {
    let (master, stems, mut receipt) = render_score_buffer(spec, base_dir, ffmpeg)?;
    write_wav_file(&master, out_wav)?;

    if let Some(dir) = stems_dir {
        std::fs::create_dir_all(dir)?;
        for (name, stem) in &stems {
            write_wav_file(stem, &dir.join(format!("bus_{name}.wav")))?;
        }
    }

    let mut loudnorm_applied = false;
    let mut measured_lufs: Option<f64> = None;
    if let Some(ff) = ffmpeg {
        if let Ok(measured) =
            run_iterative_loudnorm(ff, out_wav, spec.target_lufs, spec.true_peak_db)
        {
            loudnorm_applied = true;
            measured_lufs = measured;
        }
    }

    if let Some(obj) = receipt.as_object_mut() {
        obj.insert("output_path".into(), json!(out_wav.to_string_lossy()));
        obj.insert(
            "stems_dir".into(),
            json!(stems_dir.map(|p| p.to_string_lossy().into_owned())),
        );
        obj.insert("loudnorm_applied".into(), json!(loudnorm_applied));
        obj.insert("measured_integrated_lufs".into(), json!(measured_lufs));
    }
    Ok(receipt)
}

fn run_iterative_loudnorm(
    ffmpeg: &Path,
    wav_path: &Path,
    target_lufs: f64,
    true_peak_db: f64,
) -> io::Result<Option<f64>> {
    run_iterative_loudnorm_bounded(
        ffmpeg,
        wav_path,
        target_lufs,
        true_peak_db,
        MEDIA_PROBE_TIMEOUT,
        MEDIA_RENDER_TIMEOUT,
        PIPE_CAPTURE_MAX_BYTES,
    )
}

fn run_iterative_loudnorm_bounded(
    ffmpeg: &Path,
    wav_path: &Path,
    target_lufs: f64,
    true_peak_db: f64,
    probe_timeout: Duration,
    apply_timeout: Duration,
    max_pipe_bytes: usize,
) -> io::Result<Option<f64>> {
    let tmp_path = wav_path.with_extension("loudnorm.tmp.wav");
    let mut last_measured: Option<f64> = None;

    for _pass in 0..3 {
        let filter_measure =
            format!("loudnorm=I={target_lufs:.2}:TP={true_peak_db:.2}:LRA=11:print_format=json");
        let mut probe_cmd = Command::new(ffmpeg);
        probe_cmd
            .args(["-hide_banner", "-nostats", "-v", "info", "-i"])
            .arg(wav_path)
            .args(["-af", &filter_measure, "-f", "null", "-"]);
        let probe = run_command_bounded(
            &mut probe_cmd,
            probe_timeout,
            max_pipe_bytes,
            max_pipe_bytes,
            "cinema::run_iterative_loudnorm::probe",
        )?;
        if probe.stderr_truncated {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("ffmpeg loudnorm probe stderr exceeded {max_pipe_bytes} byte limit"),
            ));
        }
        if !probe.status.success() {
            break;
        }
        let stderr = String::from_utf8_lossy(&probe.stderr);
        let Some((mi, mtp, mlra, mthresh, offset)) = parse_loudnorm_json(&stderr) else {
            break;
        };
        last_measured = Some(mi);
        if (mi - target_lufs).abs() <= 0.15 {
            break;
        }
        let filter_apply = format!(
            "loudnorm=I={target_lufs:.2}:TP={true_peak_db:.2}:LRA=11:measured_I={mi:.2}:measured_TP={mtp:.2}:measured_LRA={mlra:.2}:measured_thresh={mthresh:.2}:offset={offset:.2}:linear=true"
        );
        let mut apply_cmd = Command::new(ffmpeg);
        apply_cmd
            .args(["-y", "-v", "error", "-i"])
            .arg(wav_path)
            .args(["-af", &filter_apply, "-ar", "48000", "-c:a", "pcm_s16le"])
            .arg(&tmp_path);
        let apply = run_command_bounded(
            &mut apply_cmd,
            apply_timeout,
            max_pipe_bytes,
            max_pipe_bytes,
            "cinema::run_iterative_loudnorm::apply",
        )
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp_path);
        })?;
        if !apply.status.success() {
            let _ = std::fs::remove_file(&tmp_path);
            break;
        }
        std::fs::rename(&tmp_path, wav_path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp_path);
        })?;
    }
    let _ = std::fs::remove_file(&tmp_path);
    Ok(last_measured)
}

fn parse_loudnorm_json(stderr: &str) -> Option<(f64, f64, f64, f64, f64)> {
    let start = stderr.rfind('{')?;
    let end = stderr.rfind('}')?;
    if end <= start {
        return None;
    }
    let v: Value = serde_json::from_str(&stderr[start..=end]).ok()?;
    let parse_f = |k: &str| v.get(k)?.as_str()?.parse::<f64>().ok();
    Some((
        parse_f("input_i")?,
        parse_f("input_tp")?,
        parse_f("input_lra")?,
        parse_f("input_thresh")?,
        parse_f("target_offset")?,
    ))
}

fn resolve_path(base_dir: &Path, raw: &str) -> std::path::PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}

#[test]
fn stft_reuses_one_buffer_across_complete_windows() {
    let mut samples = [0.0; 17];
    samples[4] = 1.0;
    samples[12] = 0.5;
    let mut storage = None;
    let mut dc = Vec::new();
    for_each_spectrum(&samples, 8, 4, |bins| {
        assert_eq!(bins.len(), 5);
        assert_eq!(bins.as_ptr(), *storage.get_or_insert(bins.as_ptr()));
        dc.push(bins[0].norm());
    });
    assert_eq!(dc, [1.0, 0.0, 0.5]);
}

#[test]
fn impulse_analysis_preserves_onset_times_and_flat_spectrum() {
    let mut audio = AudioBuffer::new(16000, 1, 8192);
    audio.samples[2048] = 1.0;
    audio.samples[6144] = 0.5;
    // Each impulse first enters the Hann window 768 samples before its peak.
    assert_eq!(
        detect_onsets_s(&audio.samples, audio.sample_rate),
        [0.08, 0.336]
    );
    let pick = analyze_audio_buffer(&audio, AudioAnalyzeMode::Pick, None, 24.0, None);
    let profile = &pick["per_second"][0];
    assert_eq!(profile["onsets"], 2);
    // Equal energy across all 1024 non-DC bins, from 7.8125 Hz to 8 kHz.
    assert_eq!(profile["centroid_hz"], 4004.0);
    assert_eq!(profile["flatness"], 1.0);
    assert_eq!(profile["hf_gt_6khz_ratio"], 0.251);
}

#[test]
fn only_reports_that_use_onsets_scan_the_track_for_them() {
    use AudioAnalyzeMode::*;

    let mut audio = AudioBuffer::new(8000, 1, 4096);
    audio.samples[2048] = 1.0;
    for (mode, passes) in [(Arc, 0), (Notes, 0), (Pick, 1), (Strokes, 1), (Cuts, 1)] {
        ONSET_PASSES.set(0);
        let report = analyze_audio_buffer(&audio, mode, Some(&[0.25]), 24.0, Some(0.25));
        assert_eq!(ONSET_PASSES.get(), passes, "{}", report["mode"]);
    }
}

#[cfg(all(test, unix))]
mod score_subprocess_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn make_test_root(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-score-subproc-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test root");
        dir
    }

    fn write_script(path: &Path, body: &str) {
        std::fs::write(path, body).expect("write script");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .expect("chmod script");
    }

    fn run_with_watchdog<T: Send + 'static>(
        pidfile: &Path,
        label: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(val) => {
                let _ = handle.join();
                val
            }
            Err(_) => {
                if let Ok(raw) = std::fs::read_to_string(pidfile) {
                    let pid = raw.trim();
                    if !pid.is_empty() {
                        let _ = Command::new("kill").args(["-9", pid]).status();
                    }
                }
                drop(handle);
                panic!("{label} did not finish within watchdog");
            }
        }
    }

    #[test]
    fn load_audio_file_times_out_hanging_ffmpeg() {
        let root = make_test_root("load-hang");
        let stub = root.join("ffmpeg");
        let pidfile = root.join("ff.pid");
        let input = root.join("clip.mp3");
        std::fs::write(&input, b"fake").expect("write dummy input");
        write_script(
            &stub,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nexec sleep 30\n",
                pidfile.display()
            ),
        );
        let input_c = input.clone();
        let stub_c = stub.clone();
        let err = run_with_watchdog(&pidfile, "load_audio_file", move || {
            load_audio_file_bounded(
                &input_c,
                Some(&stub_c),
                Some(48000),
                Duration::from_millis(80),
                1024,
                1024,
            )
        })
        .expect_err("hanging ffmpeg must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "err={err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn load_audio_file_rejects_truncated_pcm_stdout() {
        let root = make_test_root("load-trunc");
        let stub = root.join("ffmpeg");
        let input = root.join("clip.mp3");
        std::fs::write(&input, b"fake").expect("write dummy input");
        write_script(
            &stub,
            "#!/bin/sh\ndd if=/dev/zero bs=256 count=1 2>/dev/null\n",
        );
        let err = load_audio_file_bounded(
            &input,
            Some(&stub),
            Some(48000),
            Duration::from_secs(2),
            64,
            1024,
        )
        .expect_err("oversized PCM stdout must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "err={err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_iterative_loudnorm_times_out_hanging_probe_and_apply() {
        let root = make_test_root("loudnorm-hang");
        let wav = root.join("master.wav");
        std::fs::write(&wav, b"RIFF").expect("write dummy wav");

        let probe_stub = root.join("ff-probe-hang");
        let probe_pid = root.join("probe.pid");
        write_script(
            &probe_stub,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nexec sleep 30\n",
                probe_pid.display()
            ),
        );
        let wav_c = wav.clone();
        let stub_c = probe_stub.clone();
        let err = run_with_watchdog(&probe_pid, "loudnorm probe", move || {
            run_iterative_loudnorm_bounded(
                &stub_c,
                &wav_c,
                -14.0,
                -1.0,
                Duration::from_millis(80),
                Duration::from_secs(2),
                4096,
            )
        })
        .expect_err("hanging loudnorm probe must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "err={err}");

        let apply_stub = root.join("ff-apply-hang");
        let apply_pid = root.join("apply.pid");
        let tmp_wav = wav.with_extension("loudnorm.tmp.wav");
        write_script(
            &apply_stub,
            &format!(
                "#!/bin/sh\ncase \"$*\" in\n  *print_format=json*)\n    printf '{{\"input_i\":\"-20.0\",\"input_tp\":\"-2.0\",\"input_lra\":\"5.0\",\"input_thresh\":\"-30.0\",\"target_offset\":\"0.0\"}}\\n' >&2\n    exit 0\n    ;;\n  *)\n    printf '%s' \"$$\" > '{}'\n    touch '{}'\n    exec sleep 30\n    ;;\nesac\n",
                apply_pid.display(),
                tmp_wav.display()
            ),
        );
        let wav_c = wav.clone();
        let stub_c = apply_stub.clone();
        let err = run_with_watchdog(&apply_pid, "loudnorm apply", move || {
            run_iterative_loudnorm_bounded(
                &stub_c,
                &wav_c,
                -14.0,
                -1.0,
                Duration::from_secs(2),
                Duration::from_millis(80),
                4096,
            )
        })
        .expect_err("hanging loudnorm apply must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "err={err}");
        assert!(
            !tmp_wav.exists(),
            "loudnorm tmp file leaked on apply timeout"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_iterative_loudnorm_rejects_truncated_probe_stderr_and_passes_quiet_flags() {
        let root = make_test_root("loudnorm-trunc");
        let wav = root.join("master.wav");
        let args_log = root.join("args.txt");
        let stub = root.join("ff-chatty");
        std::fs::write(&wav, b"RIFF").expect("write dummy wav");
        write_script(
            &stub,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" > '{}'\ndd if=/dev/zero bs=256 count=1 2>/dev/null | tr '\\0' 'x' >&2\nprintf '{{\"input_i\":\"-14.0\",\"input_tp\":\"-1.0\",\"input_lra\":\"5.0\",\"input_thresh\":\"-24.0\",\"target_offset\":\"0.0\"}}\\n' >&2\n",
                args_log.display()
            ),
        );
        let err = run_iterative_loudnorm_bounded(
            &stub,
            &wav,
            -14.0,
            -1.0,
            Duration::from_secs(2),
            Duration::from_secs(2),
            64,
        )
        .expect_err("truncated loudnorm probe stderr must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "err={err}");
        let args = std::fs::read_to_string(&args_log).expect("read probe args");
        assert!(args.contains("-hide_banner"), "args={args}");
        assert!(args.contains("-nostats"), "args={args}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
