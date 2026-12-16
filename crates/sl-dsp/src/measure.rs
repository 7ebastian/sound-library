//! Acoustic measurements for one span of audio (KTD10). The same function
//! serves catalogued regions and external reference clips, so both are
//! described by identical features.
//!
//! Integrated loudness follows EBU R128 and is `None` when undefined (under
//! 400 ms or below the gate). Short events are matched by `energy_db` and
//! peak instead. Silence yields `None` for every level.

use crate::profile::{analyze_buffer, FileProfile, N_BANDS};
use crate::{amp_to_db, power_to_db};
use rustfft::num_complex::Complex;
use rustfft::FftPlanner;
use serde::{Deserialize, Serialize};

/// Most onset positions stored per region.
pub const MAX_ONSETS: usize = 64;

const BED_WINDOW_MS: f64 = 100.0;
const BED_HOP_MS: f64 = 50.0;
const BED_AUDIBLE_FLOOR_DB: f64 = -120.0;
const BED_SPIKE_THRESHOLD_DB: f64 = 6.0;
const BED_SPIKE_MIN_SPACING_S: f64 = 0.250;
const BED_MAX_SALIENT_SPIKES: usize = 5;

/// One distinct salient loudness spike detected above a bed's median level.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpikeEvent {
    pub at_s: f64,
    pub level_dbfs: f64,
    pub excess_db: f64,
}

/// Sustained-bed stationarity analysis over overlapping 100 ms RMS windows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BedStationarity {
    pub window_ms: f64,
    pub hop_ms: f64,
    pub window_count: usize,
    pub rms_median_dbfs: Option<f64>,
    pub rms_p95_dbfs: Option<f64>,
    pub max_100ms_dbfs: Option<f64>,
    pub max_100ms_at_s: Option<f64>,
    pub peak_to_median_db: Option<f64>,
    pub rms_std_db: Option<f64>,
    pub salient_spike_count: usize,
    pub salient_spikes: Vec<SpikeEvent>,
    pub stationarity_score: f64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Measurement {
    pub frames: u64,
    pub duration_s: f64,
    /// Integrated loudness, LUFS.
    pub lufs_i: Option<f64>,
    /// True peak, dBTP.
    pub true_peak_db: Option<f64>,
    /// Sample peak, dBFS.
    pub sample_peak_db: Option<f64>,
    /// RMS level across channels, dBFS.
    pub rms_db: Option<f64>,
    /// Total energy, `10·log10(Σx² / rate)` averaged over channels. Defined
    /// for any non-silent span, including events too short for loudness.
    pub energy_db: Option<f64>,
    /// Sample peak over RMS, dB.
    pub crest_db: Option<f64>,
    /// Power-weighted mean frequency between 20 Hz and 20 kHz.
    pub centroid_hz: Option<f64>,
    /// Mean level per band of [`crate::BAND_EDGES_HZ`], dBFS.
    pub band_db: Vec<Option<f64>>,
    /// Time from 10 % to 90 % of the envelope peak, when the rise is inside the span.
    pub attack_ms: Option<f64>,
    /// Time from the envelope peak until the level stays 20 dB below it.
    pub decay_ms: Option<f64>,
    pub onset_count: u32,
    /// Onset positions as frames from the start of the span, strongest kept.
    pub onsets: Vec<u64>,
    /// 0 to 1: how well the end of the span joins its start when looped.
    pub loop_seam: Option<f64>,
    /// RMS level per channel, dBFS.
    pub channel_rms_db: Vec<Option<f64>>,
    /// Side energy over total energy: 0 mono, 0.5 uncorrelated, 1 out of phase.
    pub width: Option<f64>,
    /// Correlation of the first two channels, -1 to 1.
    pub mono_compat: Option<f64>,
}

/// Measure an interleaved span.
pub fn measure(samples: &[f32], channels: usize, sample_rate: u32) -> Measurement {
    let profile = analyze_buffer(samples, channels, sample_rate);
    measure_profile(&profile, samples)
}

/// Measure a span whose profile is already computed from the same samples.
pub fn measure_profile(profile: &FileProfile, samples: &[f32]) -> Measurement {
    let ch = profile.channels.max(1);
    let frames = profile.frames;
    let mut m = Measurement {
        frames,
        duration_s: profile.duration_s(),
        band_db: vec![None; N_BANDS],
        channel_rms_db: vec![None; ch],
        ..Measurement::default()
    };
    let peak = profile.peak() as f64;
    if frames == 0 || peak <= 1e-9 {
        return m;
    }

    let total_sq: f64 = profile.sum_sq.iter().sum();
    let mean_sq = total_sq / (frames as f64 * ch as f64);
    m.lufs_i = profile.lufs_i;
    m.sample_peak_db = amp_to_db(peak);
    m.true_peak_db = profile.true_peak.and_then(amp_to_db).or(m.sample_peak_db);
    m.rms_db = power_to_db(mean_sq);
    m.energy_db = power_to_db(total_sq / ch as f64 / profile.sample_rate as f64);
    m.crest_db = match (m.sample_peak_db, m.rms_db) {
        (Some(p), Some(r)) => Some(p - r),
        _ => None,
    };
    m.centroid_hz = profile.centroid_hz;
    for b in 0..N_BANDS {
        m.band_db[b] = power_to_db(profile.band_power[b]);
    }
    for c in 0..ch {
        m.channel_rms_db[c] = power_to_db(profile.sum_sq[c] / frames as f64);
    }
    if ch >= 2 {
        let (l, r, lr) = (profile.sum_sq[0], profile.sum_sq[1], profile.sum_lr);
        if l > 1e-18 && r > 1e-18 {
            m.mono_compat = Some((lr / (l * r).sqrt()).clamp(-1.0, 1.0));
        }
        if l + r > 1e-18 {
            m.width = Some(((l + r - 2.0 * lr) / (2.0 * (l + r))).clamp(0.0, 1.0));
        }
    } else {
        m.mono_compat = Some(1.0);
        m.width = Some(0.0);
    }

    let (attack, decay) = attack_decay(&profile.env, profile.sample_rate as f64 / profile.env_bin_frames.max(1) as f64);
    m.attack_ms = attack;
    m.decay_ms = decay;

    m.onset_count = profile.onsets.len() as u32;
    let mut strongest = profile.onsets.clone();
    if strongest.len() > MAX_ONSETS {
        strongest.sort_by(|a, b| b.strength_db.total_cmp(&a.strength_db));
        strongest.truncate(MAX_ONSETS);
        strongest.sort_by_key(|o| o.frame);
    }
    m.onsets = strongest.iter().map(|o| o.frame).collect();

    m.loop_seam = loop_seam(samples, ch, profile.sample_rate);
    m
}

/// Welch-averaged one-sided power spectrum of a mono signal with a Hann
/// window. Returns the power per bin and the bin width in Hz. A full-scale
/// sine reads about 0.5 summed across its peak bins.
pub fn power_spectrum(mono: &[f32], sample_rate: u32) -> (Vec<f32>, f64) {
    let n = crate::profile::stft_size(sample_rate);
    let half = n / 2;
    let bin_hz = sample_rate as f64 / n as f64;
    let mut power = vec![0.0f32; half + 1];
    if mono.is_empty() {
        return (power, bin_hz);
    }
    let fft = FftPlanner::<f32>::new().plan_fft_forward(n);
    let window: Vec<f32> = (0..n)
        .map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / n as f32).cos())
        .collect();
    let win_sq: f32 = window.iter().map(|w| w * w).sum();
    let mut buf = vec![Complex::new(0.0f32, 0.0); n];
    let mut count = 0usize;
    let mut start = 0usize;
    loop {
        for (i, slot) in buf.iter_mut().enumerate() {
            let v = mono.get(start + i).copied().unwrap_or(0.0);
            *slot = Complex::new(v * window[i], 0.0);
        }
        fft.process(&mut buf);
        for (p, v) in power.iter_mut().zip(&buf[..=half]) {
            *p += v.norm_sqr();
        }
        count += 1;
        start += half;
        if start + n > mono.len() {
            break;
        }
    }
    let scale = 2.0 / (count as f32 * n as f32 * win_sq);
    power.iter_mut().for_each(|p| *p *= scale);
    (power, bin_hz)
}

/// Attack and decay times in milliseconds from a peak envelope.
fn attack_decay(env: &[f32], bins_per_s: f64) -> (Option<f64>, Option<f64>) {
    if env.len() < 3 {
        return (None, None);
    }
    // Hold the peak over 5 ms so single cycles do not read as dips.
    let radius = ((0.0025 * bins_per_s).round() as usize).max(1);
    let n = env.len();
    let smooth: Vec<f32> = (0..n)
        .map(|i| {
            let lo = i.saturating_sub(radius);
            let hi = (i + radius + 1).min(n);
            env[lo..hi].iter().copied().fold(0.0, f32::max)
        })
        .collect();
    let (p, peak) = smooth
        .iter()
        .copied()
        .enumerate()
        .fold((0usize, 0.0f32), |acc, (i, v)| if v > acc.1 { (i, v) } else { acc });
    if peak <= 1e-9 {
        return (None, None);
    }
    let to_ms = |bins: usize| bins as f64 / bins_per_s * 1000.0;
    let low = peak * 0.1;
    let high = peak * 0.9;

    // Attack: last bin under 10 % before the peak, then the first bin at 90 %.
    let attack = (0..p).rev().find(|i| smooth[*i] < low).and_then(|foot| {
        (foot..=p).find(|i| smooth[*i] >= high).map(|top| to_ms(top - foot))
    });

    // Decay: first bin after the peak from which the level stays under 10 % for 20 ms.
    let hold = ((0.02 * bins_per_s).round() as usize).max(1);
    let mut decay = None;
    let mut below = 0usize;
    for i in p..n {
        if smooth[i] < low {
            below += 1;
            if below >= hold {
                decay = Some(to_ms(i + 1 - below - p));
                break;
            }
        } else {
            below = 0;
        }
    }
    (attack, decay)
}

/// Band levels in dB of one short block, using a single Hann-windowed FFT.
fn block_bands(block: &[f32], sample_rate: u32) -> Option<[f32; N_BANDS]> {
    let n = if block.len().is_power_of_two() {
        block.len()
    } else {
        block.len().next_power_of_two() / 2
    };
    if n < 256 {
        return None;
    }
    let fft = FftPlanner::<f32>::new().plan_fft_forward(n);
    let mut buf: Vec<Complex<f32>> = block[..n]
        .iter()
        .enumerate()
        .map(|(i, x)| {
            let w = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / n as f32).cos();
            Complex::new(x * w, 0.0)
        })
        .collect();
    fft.process(&mut buf);
    let bin_hz = sample_rate as f32 / n as f32;
    let mut out = [-200.0f32; N_BANDS];
    for (b, slot) in out.iter_mut().enumerate() {
        let lo = ((crate::BAND_EDGES_HZ[b] / bin_hz).ceil() as usize).clamp(1, n / 2);
        let hi = ((crate::BAND_EDGES_HZ[b + 1] / bin_hz).ceil() as usize).clamp(lo, n / 2 + 1);
        let p: f32 = buf[lo..hi].iter().map(|x| x.norm_sqr()).sum();
        *slot = 10.0 * (p / (n as f32 * n as f32) + 1e-20).log10();
    }
    Some(out)
}

/// Loop seam quality from 0 to 1 for playing the span end to start.
///
/// Three things are scored and multiplied: the size of the sample step at the
/// seam against the motion of the signal around it, the level difference
/// between the last and first 100 ms, and their spectral difference.
pub fn loop_seam(samples: &[f32], channels: usize, sample_rate: u32) -> Option<f64> {
    let ch = channels.max(1);
    let n = samples.len() / ch;
    if n < 64 {
        return None;
    }
    let at = |frame: usize, c: usize| samples[frame * ch + c] as f64;
    let w = (n / 4).min(256).max(8);

    // Step across the seam against the typical step between neighbours.
    let mut worst_ratio = 0.0f64;
    let mut any_signal = false;
    for c in 0..ch {
        let mut sum = 0.0f64;
        let mut count = 0usize;
        for i in 1..w {
            let d0 = at(i, c) - at(i - 1, c);
            let d1 = at(n - i, c) - at(n - i - 1, c);
            sum += d0 * d0 + d1 * d1;
            count += 2;
        }
        let typical = (sum / count.max(1) as f64).sqrt();
        let step = (at(0, c) - at(n - 1, c)).abs();
        if typical > 1e-9 || step > 1e-9 {
            any_signal = true;
        }
        worst_ratio = worst_ratio.max(step / (2.0 * typical + 1e-9));
    }
    if !any_signal {
        return None;
    }
    let step_score = 1.0 / (1.0 + ((worst_ratio - 1.0).max(0.0) / 2.0).powi(2));

    // Level and spectrum either side of the seam.
    let h = (n / 4).min((sample_rate as usize / 10).max(64)).max(16);
    let mono = |range: std::ops::Range<usize>| -> Vec<f32> {
        range
            .map(|i| (0..ch).map(|c| samples[i * ch + c]).sum::<f32>() / ch as f32)
            .collect()
    };
    let head = mono(0..h);
    let tail = mono(n - h..n);
    let rms = |x: &[f32]| (x.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / x.len() as f64).sqrt();
    let (rh, rt) = (rms(&head), rms(&tail));
    let level_score = if rh > 1e-9 && rt > 1e-9 {
        let diff = (20.0 * (rh / rt).log10()).abs();
        1.0 / (1.0 + (diff / 6.0).powi(2))
    } else if rh <= 1e-9 && rt <= 1e-9 {
        1.0
    } else {
        0.0
    };
    let spectrum_score = match (block_bands(&head, sample_rate), block_bands(&tail, sample_rate)) {
        (Some(a), Some(b)) => {
            let top = a.iter().chain(b.iter()).copied().fold(f32::MIN, f32::max);
            let mut sum = 0.0f64;
            let mut count = 0usize;
            for i in 0..N_BANDS {
                if a[i] >= top - 40.0 || b[i] >= top - 40.0 {
                    sum += (a[i] - b[i]).abs() as f64;
                    count += 1;
                }
            }
            if count == 0 {
                1.0
            } else {
                1.0 / (1.0 + (sum / count as f64 / 9.0).powi(2))
            }
        }
        _ => 1.0,
    };
    Some((step_score * level_score * spectrum_score).clamp(0.0, 1.0))
}

fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    debug_assert!(!sorted.is_empty());
    if sorted.len() == 1 {
        return sorted[0];
    }
    let pos = p.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = pos - lo as f64;
    sorted[lo] + frac * (sorted[hi] - sorted[lo])
}

/// Measure sustained-bed stationarity across overlapping 100 ms RMS windows
/// (50 ms hop) for an interleaved sample buffer.
///
/// Clips shorter than 100 ms are evaluated as a single window starting at
/// `0.0 s`. Silence and empty inputs return `stationarity_score == 0.0` with
/// `None` dB fields.
pub fn measure_bed_stationarity(
    samples: &[f32],
    channels: usize,
    sample_rate: u32,
) -> BedStationarity {
    let empty = |window_count: usize| BedStationarity {
        window_ms: BED_WINDOW_MS,
        hop_ms: BED_HOP_MS,
        window_count,
        rms_median_dbfs: None,
        rms_p95_dbfs: None,
        max_100ms_dbfs: None,
        max_100ms_at_s: None,
        peak_to_median_db: None,
        rms_std_db: None,
        salient_spike_count: 0,
        salient_spikes: Vec::new(),
        stationarity_score: 0.0,
    };

    if channels == 0 || sample_rate == 0 {
        return empty(0);
    }
    let frames = samples.len() / channels;
    if frames == 0 {
        return empty(0);
    }

    let rate = sample_rate as f64;
    let win_frames = ((rate * (BED_WINDOW_MS / 1000.0)).round() as usize).max(1);
    let hop_frames = ((rate * (BED_HOP_MS / 1000.0)).round() as usize).max(1);

    let mut spans: Vec<(usize, usize)> = Vec::new();
    if frames <= win_frames {
        spans.push((0, frames));
    } else {
        let mut start = 0usize;
        while start + win_frames <= frames {
            spans.push((start, start + win_frames));
            start += hop_frames;
        }
        if let Some(&(_, last_end)) = spans.last() {
            if last_end < frames {
                spans.push((frames - win_frames, frames));
            }
        }
    }

    let window_count = spans.len();
    let mut win_levels: Vec<(f64, Option<f64>)> = Vec::with_capacity(window_count);
    let mut audible: Vec<(f64, f64)> = Vec::new();

    for &(start, end) in &spans {
        let slice = &samples[start * channels..end * channels];
        let mut sum_sq = 0.0f64;
        for &v in slice {
            let x = v as f64;
            if x.is_finite() {
                sum_sq += x * x;
            }
        }
        let mean_sq = sum_sq / slice.len() as f64;
        let db = power_to_db(mean_sq).filter(|&d| d > BED_AUDIBLE_FLOOR_DB);
        let at_s = start as f64 / rate;
        win_levels.push((at_s, db));
        if let Some(d) = db {
            audible.push((at_s, d));
        }
    }

    if audible.is_empty() {
        return empty(window_count);
    }

    let (max_at_s, max_db) = audible
        .iter()
        .copied()
        .fold((audible[0].0, audible[0].1), |acc, (t, d)| {
            if d > acc.1 { (t, d) } else { acc }
        });

    let mut sorted_dbs: Vec<f64> = audible.iter().map(|&(_, d)| d).collect();
    sorted_dbs.sort_by(f64::total_cmp);

    let median_db = percentile_sorted(&sorted_dbs, 0.5);
    let p95_db = percentile_sorted(&sorted_dbs, 0.95);
    let peak_to_median_db = (max_db - median_db).max(0.0);

    let mean_db = sorted_dbs.iter().sum::<f64>() / sorted_dbs.len() as f64;
    let variance = sorted_dbs
        .iter()
        .map(|&d| {
            let diff = d - mean_db;
            diff * diff
        })
        .sum::<f64>()
        / sorted_dbs.len() as f64;
    let rms_std_db = variance.sqrt();

    // Detect distinct local-peak spikes exceeding median by >= 6.0 dB,
    // collapsing flat plateaus and enforcing >= 250 ms minimum spacing.
    let mut peak_candidates: Vec<SpikeEvent> = Vec::new();
    let n_win = win_levels.len();
    let mut i = 0usize;
    while i < n_win {
        let Some(val) = win_levels[i].1 else {
            i += 1;
            continue;
        };
        let mut run_end = i;
        while run_end + 1 < n_win {
            match win_levels[run_end + 1].1 {
                Some(next_val) if (next_val - val).abs() <= 1e-12 => run_end += 1,
                _ => break,
            }
        }
        let excess_db = val - median_db;
        if excess_db >= BED_SPIKE_THRESHOLD_DB {
            let left_lower = i == 0 || win_levels[i - 1].1.is_none_or(|left| left < val);
            let right_lower =
                run_end + 1 == n_win || win_levels[run_end + 1].1.is_none_or(|right| right < val);
            if left_lower && right_lower {
                peak_candidates.push(SpikeEvent {
                    at_s: win_levels[i].0,
                    level_dbfs: val,
                    excess_db,
                });
            }
        }
        i = run_end + 1;
    }

    peak_candidates.sort_by(|a, b| {
        b.excess_db
            .total_cmp(&a.excess_db)
            .then_with(|| a.at_s.total_cmp(&b.at_s))
    });

    let mut accepted_spikes: Vec<SpikeEvent> = Vec::new();
    for cand in peak_candidates {
        let too_close = accepted_spikes
            .iter()
            .any(|s| (s.at_s - cand.at_s).abs() < BED_SPIKE_MIN_SPACING_S - 1e-6);
        if !too_close {
            accepted_spikes.push(cand);
        }
    }
    let salient_spike_count = accepted_spikes.len();
    accepted_spikes.truncate(BED_MAX_SALIENT_SPIKES);

    let audible_fraction = audible.len() as f64 / window_count as f64;
    let std_score = 1.0 / (1.0 + (rms_std_db / 3.5).powi(3));
    let peak_score = 1.0 / (1.0 + (peak_to_median_db / 8.5).powi(3));
    let spike_score = 1.0 / (1.0 + 0.45 * salient_spike_count as f64);
    let stationarity_score =
        (audible_fraction * std_score * peak_score * spike_score).clamp(0.0, 1.0);

    BedStationarity {
        window_ms: BED_WINDOW_MS,
        hop_ms: BED_HOP_MS,
        window_count,
        rms_median_dbfs: Some(median_db),
        rms_p95_dbfs: Some(p95_db),
        max_100ms_dbfs: Some(max_db),
        max_100ms_at_s: Some(max_at_s),
        peak_to_median_db: Some(peak_to_median_db),
        rms_std_db: Some(rms_std_db),
        salient_spike_count,
        salient_spikes: accepted_spikes,
        stationarity_score,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attack_and_decay_of_a_shaped_burst() {
        // 1 kHz bins: 50 ms silence, 20 ms linear rise, 100 ms hold, 200 ms linear fall.
        let mut env = vec![0.0f32; 50];
        env.extend((0..20).map(|i| i as f32 / 20.0));
        env.extend(std::iter::repeat(1.0).take(100));
        env.extend((0..200).map(|i| 1.0 - i as f32 / 200.0));
        env.extend(std::iter::repeat(0.0).take(100));
        let (attack, decay) = attack_decay(&env, 1000.0);
        let attack = attack.unwrap();
        let decay = decay.unwrap();
        assert!((attack - 16.0).abs() <= 5.0, "attack {attack}");
        // Peak sits at the start of the hold; 100 ms hold plus 180 ms to fall under 10 %.
        assert!((decay - 280.0).abs() <= 12.0, "decay {decay}");
    }

    #[test]
    fn steady_envelope_has_no_attack_or_decay() {
        let env = vec![0.5f32; 500];
        assert_eq!(attack_decay(&env, 1000.0), (None, None));
    }

    #[test]
    fn wide_splash_and_close_double_peak_count_as_one_spike() {
        let rate = 16_000u32;
        let frames = 4 * rate as usize;
        // Constant low bed at -40 dBFS (amp 0.01).
        let mut samples = vec![0.01f32; frames];
        // Double-humped splash with peaks 150 ms apart (< 250 ms) around t = 2.0 s.
        for &(center_s, amp) in &[(2.00f64, 0.12f32), (2.15f64, 0.08f32)] {
            let start = ((center_s - 0.05) * rate as f64) as usize;
            let len = (0.10 * rate as f64) as usize;
            for i in 0..len {
                samples[start + i] = amp;
            }
        }
        let st = measure_bed_stationarity(&samples, 1, rate);
        assert_eq!(st.salient_spike_count, 1, "spikes: {:?}", st.salient_spikes);
        assert_eq!(st.salient_spikes.len(), 1);
        assert!((st.salient_spikes[0].at_s - 1.95).abs() <= 0.10);
    }

    #[test]
    fn tail_spike_in_unaligned_clip_and_non_finite_samples_are_safe() {
        let rate = 16_000u32;
        // 1.025 s is not a multiple of 50 ms hop; inject a loud burst in the final 40 ms.
        let frames = (1.025 * rate as f64) as usize;
        let mut samples = vec![0.01f32; frames];
        let tail_start = frames - (0.04 * rate as f64) as usize;
        for s in &mut samples[tail_start..] {
            *s = 0.2;
        }
        let st = measure_bed_stationarity(&samples, 1, rate);
        assert_eq!(st.salient_spike_count, 1);
        assert!(st.max_100ms_at_s.unwrap() > 0.90);

        // Non-finite samples never panic or emit NaN.
        let bad = vec![f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0];
        let st_bad = measure_bed_stationarity(&bad, 1, rate);
        assert_eq!(st_bad.stationarity_score, 0.0);
        assert_eq!(st_bad.max_100ms_dbfs, None);
    }

    #[test]
    fn mostly_silent_clip_with_short_tone_does_not_score_high() {
        let rate = 16_000u32;
        let mut samples = vec![0.0f32; 5 * rate as usize];
        // Only 200 ms of constant sound out of 5 seconds.
        let start = 2 * rate as usize;
        let len = (0.2 * rate as f64) as usize;
        for s in &mut samples[start..start + len] {
            *s = 0.2;
        }
        let st = measure_bed_stationarity(&samples, 1, rate);
        assert!(
            st.stationarity_score < 0.2,
            "mostly silent clip scored too high: {}",
            st.stationarity_score
        );
    }
}
