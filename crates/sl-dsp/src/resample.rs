//! Offline sample-rate conversion with a Kaiser-windowed sinc filter.
//!
//! The converter is deterministic and has no delay: output sample `n` sits at
//! input position `n · from / to`, and the output holds
//! `ceil(frames · to / from)` frames. Input beyond the ends counts as silence.

use crate::decode::decode_region;
use crate::Result;
use std::path::Path;

/// Zero crossings on each side of the kernel centre.
const ZEROS: f64 = 32.0;
/// Fraction of the narrower Nyquist band that is passed.
const ROLLOFF: f64 = 0.92;
const KAISER_BETA: f64 = 8.6;
/// Above this many filter phases the kernel is computed per output sample.
const MAX_TABLE_PHASES: usize = 4096;

/// Average the channels of an interleaved buffer.
pub fn to_mono(interleaved: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return interleaved.to_vec();
    }
    let scale = 1.0 / channels as f32;
    interleaved
        .chunks_exact(channels)
        .map(|f| f.iter().sum::<f32>() * scale)
        .collect()
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// Modified Bessel function of the first kind, order zero.
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    let half = x / 2.0;
    for k in 1..64 {
        term *= (half / k as f64) * (half / k as f64);
        sum += term;
        if term < sum * 1e-17 {
            break;
        }
    }
    sum
}

struct Kernel {
    /// Cutoff in cycles per input sample.
    fc: f64,
    /// Half width in input samples.
    half_width: f64,
    /// Taps on each side of the centre tap.
    k: isize,
    i0_beta: f64,
}

impl Kernel {
    fn new(from: u32, to: u32) -> Kernel {
        let ratio = (to as f64 / from as f64).min(1.0);
        let fc = 0.5 * ratio * ROLLOFF;
        let half_width = ZEROS / (2.0 * fc);
        Kernel { fc, half_width, k: half_width.ceil() as isize, i0_beta: bessel_i0(KAISER_BETA) }
    }

    /// Kernel value at offset `t` input samples from the output position.
    fn at(&self, t: f64) -> f64 {
        let r = t / self.half_width;
        if r.abs() >= 1.0 {
            return 0.0;
        }
        let x = 2.0 * self.fc * t;
        let sinc = if x.abs() < 1e-12 {
            1.0
        } else {
            (std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
        };
        let window = bessel_i0(KAISER_BETA * (1.0 - r * r).sqrt()) / self.i0_beta;
        2.0 * self.fc * sinc * window
    }

    /// Taps for a fractional position `frac` in `[0, 1)`, normalised to unit DC gain.
    fn taps(&self, frac: f64, out: &mut [f32]) {
        let mut sum = 0.0;
        let mut tmp = vec![0.0f64; out.len()];
        for (j, v) in tmp.iter_mut().enumerate() {
            let k = j as isize - self.k;
            *v = self.at(k as f64 - frac);
            sum += *v;
        }
        let norm = if sum.abs() > 1e-12 { 1.0 / sum } else { 1.0 };
        for (o, v) in out.iter_mut().zip(tmp) {
            *o = (v * norm) as f32;
        }
    }
}

#[inline]
fn convolve(input: &[f32], centre: isize, k: isize, taps: &[f32]) -> f32 {
    // Tap j applies to input[centre - k + j].
    let first = centre - k;
    let j0 = (-first).max(0) as usize;
    let j1 = ((input.len() as isize - first).min(taps.len() as isize)).max(0) as usize;
    if j0 >= j1 {
        return 0.0;
    }
    let start = (first + j0 as isize) as usize;
    let xs = &input[start..start + (j1 - j0)];
    let ts = &taps[j0..j1];
    let mut acc = 0.0f32;
    for (x, t) in xs.iter().zip(ts) {
        acc += x * t;
    }
    acc
}

/// Resample one channel from `from_rate` to `to_rate`.
pub fn resample_mono(input: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32> {
    if from_rate == to_rate || input.is_empty() || from_rate == 0 || to_rate == 0 {
        return input.to_vec();
    }
    let g = gcd(from_rate, to_rate);
    let l = (to_rate / g) as u64; // interpolation factor
    let m = (from_rate / g) as u64; // decimation factor
    let out_len = ((input.len() as u128 * l as u128 + m as u128 - 1) / m as u128) as usize;
    let kernel = Kernel::new(from_rate, to_rate);
    let n_taps = (2 * kernel.k + 1) as usize;
    let mut out = Vec::with_capacity(out_len);

    if (l as usize) <= MAX_TABLE_PHASES {
        let phases = l as usize;
        let mut table = vec![0.0f32; phases * n_taps];
        for p in 0..phases {
            kernel.taps(p as f64 / l as f64, &mut table[p * n_taps..(p + 1) * n_taps]);
        }
        for n in 0..out_len as u64 {
            let pos = n as u128 * m as u128;
            let centre = (pos / l as u128) as isize;
            let phase = (pos % l as u128) as usize;
            out.push(convolve(input, centre, kernel.k, &table[phase * n_taps..(phase + 1) * n_taps]));
        }
    } else {
        let mut taps = vec![0.0f32; n_taps];
        for n in 0..out_len as u64 {
            let pos = n as u128 * m as u128;
            let centre = (pos / l as u128) as isize;
            let frac = (pos % l as u128) as f64 / l as f64;
            kernel.taps(frac, &mut taps);
            out.push(convolve(input, centre, kernel.k, &taps));
        }
    }
    out
}

/// Resample an interleaved buffer, channel by channel.
pub fn resample_interleaved(
    input: &[f32],
    channels: usize,
    from_rate: u32,
    to_rate: u32,
) -> Vec<f32> {
    if channels <= 1 {
        return resample_mono(input, from_rate, to_rate);
    }
    if from_rate == to_rate {
        return input.to_vec();
    }
    let frames = input.len() / channels;
    let mut planes: Vec<Vec<f32>> = Vec::with_capacity(channels);
    let mut plane = vec![0.0f32; frames];
    for c in 0..channels {
        for (i, v) in plane.iter_mut().enumerate() {
            *v = input[i * channels + c];
        }
        planes.push(resample_mono(&plane, from_rate, to_rate));
    }
    let out_frames = planes.first().map(|p| p.len()).unwrap_or(0);
    let mut out = vec![0.0f32; out_frames * channels];
    for (c, p) in planes.iter().enumerate() {
        for (i, v) in p.iter().enumerate() {
            out[i * channels + c] = *v;
        }
    }
    out
}

/// Decode source frames `[start_frame, end_frame)` of a file, mix to mono and
/// resample to `rate`. The embedding worker takes mono 32 kHz frames per region.
pub fn region_mono_at_rate(
    path: &Path,
    start_frame: u64,
    end_frame: u64,
    rate: u32,
) -> Result<Vec<f32>> {
    let buf = decode_region(path, start_frame, end_frame)?;
    let mono = buf.to_mono();
    Ok(resample_mono(&mono, buf.sample_rate, rate))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f64, rate: u32, frames: usize, amp: f64) -> Vec<f32> {
        (0..frames)
            .map(|i| (amp * (2.0 * std::f64::consts::PI * freq * i as f64 / rate as f64).sin()) as f32)
            .collect()
    }

    fn rms(x: &[f32]) -> f64 {
        (x.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / x.len() as f64).sqrt()
    }

    #[test]
    fn output_length_is_exact() {
        assert_eq!(resample_mono(&vec![0.0; 96_000], 96_000, 32_000).len(), 32_000);
        assert_eq!(resample_mono(&vec![0.0; 96_001], 96_000, 32_000).len(), 32_001);
        assert_eq!(resample_mono(&vec![0.0; 44_100], 44_100, 48_000).len(), 48_000);
        assert_eq!(resample_mono(&vec![0.0; 10], 48_000, 48_000).len(), 10);
    }

    #[test]
    fn passband_tone_keeps_level_and_phase() {
        let x = sine(1000.0, 96_000, 96_000, 0.5);
        let y = resample_mono(&x, 96_000, 32_000);
        let expect = sine(1000.0, 32_000, 32_000, 0.5);
        // Ignore the edges where the kernel runs off the input.
        let err: f32 = y[400..31_600]
            .iter()
            .zip(&expect[400..31_600])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f32::max);
        assert!(err < 2e-3, "max error {err}");
    }

    #[test]
    fn tone_above_new_nyquist_is_removed() {
        let x = sine(20_000.0, 96_000, 96_000, 0.5);
        let y = resample_mono(&x, 96_000, 32_000);
        let level = 20.0 * (rms(&y[400..31_600]) / 0.3536).log10();
        assert!(level < -70.0, "alias level {level} dB");
    }

    #[test]
    fn upsampling_and_odd_ratios_work() {
        let x = sine(440.0, 44_100, 44_100, 0.5);
        let y = resample_mono(&x, 44_100, 48_000);
        let expect = sine(440.0, 48_000, 48_000, 0.5);
        let err: f32 = y[400..47_600]
            .iter()
            .zip(&expect[400..47_600])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f32::max);
        assert!(err < 2e-3, "max error {err}");
    }

    #[test]
    fn mono_mix_averages_channels() {
        assert_eq!(to_mono(&[1.0, 0.0, 0.5, 0.5], 2), vec![0.5, 0.5]);
    }

    #[test]
    fn resampling_is_deterministic() {
        let x = sine(3000.0, 96_000, 9_600, 0.3);
        assert_eq!(resample_mono(&x, 96_000, 32_000), resample_mono(&x, 96_000, 32_000));
    }
}
