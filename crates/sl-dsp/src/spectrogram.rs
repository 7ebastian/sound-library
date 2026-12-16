//! Time-aligned waveform and log-frequency spectrogram images.
//!
//! Both images share one time axis with the numeric grid: pixel column `x`
//! covers source frames `[start_frame + x·frames_per_px, start_frame +
//! (x+1)·frames_per_px)`. [`ImageMeta`] states that mapping so a reader can
//! place any pixel on the source timeline.

use crate::{DspError, Result};
use rustfft::num_complex::Complex;
use rustfft::FftPlanner;
use serde::{Deserialize, Serialize};

pub const MAX_IMAGE_WIDTH: u32 = 4096;
pub const MAX_IMAGE_HEIGHT: u32 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ImageOptions {
    pub width: u32,
    pub height: u32,
    /// Level shown as black, dB re full scale.
    pub db_floor: f32,
    /// Level shown as the brightest colour.
    pub db_ceil: f32,
    /// Lowest frequency on the spectrogram axis.
    pub f_min_hz: f32,
}

impl Default for ImageOptions {
    fn default() -> Self {
        ImageOptions { width: 1024, height: 256, db_floor: -100.0, db_ceil: -10.0, f_min_hz: 30.0 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImageMeta {
    /// `waveform` or `spectrogram`.
    pub kind: String,
    pub width: u32,
    pub height: u32,
    pub sample_rate: u32,
    /// Source frame at the left edge of column 0.
    pub start_frame: u64,
    /// Source frame at the right edge of the last column.
    pub end_frame: u64,
    pub frames_per_px: f64,
    /// Frequency at the bottom and top rows (spectrogram only).
    pub f_min_hz: f32,
    pub f_max_hz: f32,
    pub db_floor: f32,
    pub db_ceil: f32,
}

fn check(samples: &[f32], channels: usize, opts: &ImageOptions) -> Result<(usize, u32, u32)> {
    if channels == 0 {
        return Err(DspError::Image("no channels".into()));
    }
    let frames = samples.len() / channels;
    if frames == 0 {
        return Err(DspError::Image("no audio".into()));
    }
    let width = opts.width.clamp(1, MAX_IMAGE_WIDTH);
    let height = opts.height.clamp(8, MAX_IMAGE_HEIGHT);
    Ok((frames, width, height))
}

fn encode_rgb(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| DspError::Image(e.to_string()))?;
        writer.write_image_data(rgb).map_err(|e| DspError::Image(e.to_string()))?;
    }
    Ok(out)
}

/// Dark-to-bright colour ramp for a value in `[0, 1]`.
fn ramp(v: f32) -> [u8; 3] {
    const STOPS: [[f32; 3]; 5] = [
        [0.0, 0.0, 0.0],
        [40.0, 16.0, 96.0],
        [168.0, 40.0, 104.0],
        [248.0, 128.0, 40.0],
        [255.0, 248.0, 200.0],
    ];
    let v = v.clamp(0.0, 1.0) * (STOPS.len() - 1) as f32;
    let i = (v.floor() as usize).min(STOPS.len() - 2);
    let t = v - i as f32;
    let mut out = [0u8; 3];
    for c in 0..3 {
        out[c] = (STOPS[i][c] + (STOPS[i + 1][c] - STOPS[i][c]) * t).round() as u8;
    }
    out
}

/// Log-frequency spectrogram of an interleaved span as PNG bytes.
/// `start_frame` is the source frame of the first sample.
pub fn spectrogram_png(
    samples: &[f32],
    channels: usize,
    sample_rate: u32,
    start_frame: u64,
    opts: &ImageOptions,
) -> Result<(Vec<u8>, ImageMeta)> {
    let (frames, width, height) = check(samples, channels, opts)?;
    let frames_per_px = frames as f64 / width as f64;
    let n_fft = crate::profile::stft_size(sample_rate);
    let half = n_fft / 2;
    let fft = FftPlanner::<f32>::new().plan_fft_forward(n_fft);
    let window: Vec<f32> = (0..n_fft)
        .map(|i| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / n_fft as f32).cos())
        .collect();
    let win_sq: f32 = window.iter().map(|w| w * w).sum();
    let scale = 2.0 / (channels as f32 * n_fft as f32 * win_sq);

    let nyquist = sample_rate as f32 / 2.0;
    let f_max = nyquist.min(20_000.0);
    let f_min = opts.f_min_hz.clamp(1.0, f_max / 2.0);
    let bin_hz = sample_rate as f32 / n_fft as f32;
    // Row 0 is the top of the image and the highest frequency.
    let edges: Vec<f32> = (0..=height)
        .map(|r| f_min * (f_max / f_min).powf(r as f32 / height as f32))
        .collect();
    let row_bins: Vec<(usize, usize)> = (0..height as usize)
        .map(|row| {
            let r = height as usize - 1 - row;
            let lo = ((edges[r] / bin_hz).floor() as usize).clamp(1, half);
            let hi = ((edges[r + 1] / bin_hz).ceil() as usize).clamp(lo + 1, half + 1);
            (lo, hi)
        })
        .collect();

    let mut rgb = vec![0u8; width as usize * height as usize * 3];
    let mut buf = vec![Complex::new(0.0f32, 0.0); n_fft];
    let mut power = vec![0.0f32; half + 1];
    let range = (opts.db_ceil - opts.db_floor).max(1.0);
    for x in 0..width as usize {
        let centre = ((x as f64 + 0.5) * frames_per_px) as isize;
        power.iter_mut().for_each(|p| *p = 0.0);
        for c in 0..channels {
            for (i, slot) in buf.iter_mut().enumerate() {
                let f = centre - half as isize + i as isize;
                let v = if f >= 0 && (f as usize) < frames { samples[f as usize * channels + c] } else { 0.0 };
                *slot = Complex::new(v * window[i], 0.0);
            }
            fft.process(&mut buf);
            for (p, v) in power.iter_mut().zip(&buf[..=half]) {
                *p += v.norm_sqr();
            }
        }
        for (row, (lo, hi)) in row_bins.iter().enumerate() {
            let peak = power[*lo..*hi].iter().copied().fold(0.0, f32::max) * scale;
            let db = 10.0 * (peak + 1e-20).log10();
            let px = ramp((db - opts.db_floor) / range);
            let o = (row * width as usize + x) * 3;
            rgb[o..o + 3].copy_from_slice(&px);
        }
    }
    let png = encode_rgb(width, height, &rgb)?;
    Ok((
        png,
        ImageMeta {
            kind: "spectrogram".into(),
            width,
            height,
            sample_rate,
            start_frame,
            end_frame: start_frame + frames as u64,
            frames_per_px,
            f_min_hz: f_min,
            f_max_hz: f_max,
            db_floor: opts.db_floor,
            db_ceil: opts.db_ceil,
        },
    ))
}

/// Min and max waveform of an interleaved span as PNG bytes, one lane per channel.
pub fn waveform_png(
    samples: &[f32],
    channels: usize,
    sample_rate: u32,
    start_frame: u64,
    opts: &ImageOptions,
) -> Result<(Vec<u8>, ImageMeta)> {
    let (frames, width, height) = check(samples, channels, opts)?;
    let frames_per_px = frames as f64 / width as f64;
    let lane = (height as usize / channels).max(2);
    let height = (lane * channels) as u32;
    let mut rgb = vec![12u8; width as usize * height as usize * 3];
    let fg = [120u8, 200, 235];
    for x in 0..width as usize {
        let a = (x as f64 * frames_per_px) as usize;
        let b = (((x + 1) as f64 * frames_per_px).ceil() as usize).clamp(a + 1, frames).max(a + 1).min(frames);
        for c in 0..channels {
            let (mut lo, mut hi) = (f32::MAX, f32::MIN);
            for f in a.min(frames - 1)..b {
                let v = samples[f * channels + c];
                lo = lo.min(v);
                hi = hi.max(v);
            }
            let to_row = |v: f32| -> usize {
                let unit = (1.0 - v.clamp(-1.0, 1.0)) / 2.0;
                ((unit * (lane - 1) as f32).round() as usize).min(lane - 1)
            };
            let (top, bottom) = (to_row(hi), to_row(lo));
            for row in top..=bottom.max(top) {
                let o = ((c * lane + row) * width as usize + x) * 3;
                rgb[o..o + 3].copy_from_slice(&fg);
            }
        }
    }
    let png = encode_rgb(width, height, &rgb)?;
    Ok((
        png,
        ImageMeta {
            kind: "waveform".into(),
            width,
            height,
            sample_rate,
            start_frame,
            end_frame: start_frame + frames as u64,
            frames_per_px,
            f_min_hz: 0.0,
            f_max_hz: 0.0,
            db_floor: opts.db_floor,
            db_ceil: opts.db_ceil,
        },
    ))
}
