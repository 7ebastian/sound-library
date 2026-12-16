//! One streaming pass over audio that gathers everything region planning and
//! measurement need: loudness, peaks, a fixed-grid band energy map, a fine
//! amplitude envelope, onsets and a waveform peak pyramid. Memory grows with
//! duration at a few kilobytes per second, never with the sample count.

use ebur128::{EbuR128, Mode};
use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};
use std::collections::VecDeque;
use std::sync::Arc;

pub const N_BANDS: usize = 8;
/// Octave-wide bands from 20 Hz to 20 kHz. Band `i` spans `[edge[i], edge[i+1])`.
pub const BAND_EDGES_HZ: [f32; N_BANDS + 1] =
    [20.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 20000.0];
/// Grid cells per second: the fixed grid is 50 ms.
pub const GRID_HZ: u32 = 20;
/// Envelope bins per second: 1 ms.
pub const ENV_HZ: u32 = 1000;
/// Waveform peak bins per second at the finest stored zoom level.
pub const PEAK_HZ: u32 = 100;

const FLUX_BANDS: usize = 24;
const FLUX_LAG: usize = 2;
const FLUX_FLOOR_DB: f32 = -100.0;
const GRID_DB_FLOOR: f32 = -120.0;
const GRID_DB_STEP: f32 = 0.5;

/// FFT length used for analysis at a sample rate (about 43 ms).
pub fn stft_size(sample_rate: u32) -> usize {
    ((sample_rate as f64 * 0.03) as usize).next_power_of_two().max(256)
}

/// Band energy over time on a fixed grid. Cell `k` covers source frames
/// `[k·hop_frames, (k+1)·hop_frames)`. Values are dB re full scale and
/// `-inf` marks digital silence.
#[derive(Debug, Clone, PartialEq)]
pub struct Grid {
    pub hop_frames: u32,
    pub level_db: Vec<f32>,
    /// `cells × N_BANDS`, row major.
    pub band_db: Vec<f32>,
}

impl Grid {
    pub fn cells(&self) -> usize {
        self.level_db.len()
    }

    pub fn band(&self, cell: usize, band: usize) -> f32 {
        self.band_db[cell * N_BANDS + band]
    }

    fn quantize(db: f32) -> u8 {
        if !db.is_finite() || db <= GRID_DB_FLOOR {
            0
        } else {
            ((db - GRID_DB_FLOOR) / GRID_DB_STEP).round().clamp(1.0, 255.0) as u8
        }
    }

    fn dequantize(q: u8) -> f32 {
        if q == 0 {
            f32::NEG_INFINITY
        } else {
            GRID_DB_FLOOR + q as f32 * GRID_DB_STEP
        }
    }

    /// Compact storage: one byte per value in 0.5 dB steps from -120 dB,
    /// `cells × (1 + N_BANDS)` bytes with the broadband level first.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.cells() * (1 + N_BANDS));
        for c in 0..self.cells() {
            out.push(Self::quantize(self.level_db[c]));
            for b in 0..N_BANDS {
                out.push(Self::quantize(self.band(c, b)));
            }
        }
        out
    }

    pub fn from_bytes(hop_frames: u32, bytes: &[u8]) -> Grid {
        let cells = bytes.len() / (1 + N_BANDS);
        let mut level_db = Vec::with_capacity(cells);
        let mut band_db = Vec::with_capacity(cells * N_BANDS);
        for row in bytes.chunks_exact(1 + N_BANDS) {
            level_db.push(Self::dequantize(row[0]));
            band_db.extend(row[1..].iter().map(|q| Self::dequantize(*q)));
        }
        Grid { hop_frames, level_db, band_db }
    }

    /// The cells overlapping source frames `[start_frame, end_frame)` and the
    /// source frame at which the first returned cell begins.
    pub fn slice_frames(&self, start_frame: u64, end_frame: u64) -> (u64, Grid) {
        let hop = self.hop_frames.max(1) as u64;
        let first = ((start_frame / hop) as usize).min(self.cells());
        let last = (end_frame.div_ceil(hop) as usize).clamp(first, self.cells());
        (
            first as u64 * hop,
            Grid {
                hop_frames: self.hop_frames,
                level_db: self.level_db[first..last].to_vec(),
                band_db: self.band_db[first * N_BANDS..last * N_BANDS].to_vec(),
            },
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Onset {
    /// Source frame of the onset, refined on the 1 ms envelope.
    pub frame: u64,
    /// Mean rise across analysis bands above the local median, in dB.
    pub strength_db: f32,
}

/// Waveform minima and maxima at one zoom level, quantised to `i8`.
/// Layout: for each bin, for each channel, `[min, max]`.
#[derive(Debug, Clone, PartialEq)]
pub struct PeakLevel {
    pub frames_per_bin: u32,
    pub channels: u16,
    pub data: Vec<i8>,
}

impl PeakLevel {
    pub fn bins(&self) -> usize {
        self.data.len() / (self.channels.max(1) as usize * 2)
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        self.data.iter().map(|v| *v as u8).collect()
    }

    pub fn from_bytes(frames_per_bin: u32, channels: u16, bytes: &[u8]) -> PeakLevel {
        PeakLevel { frames_per_bin, channels, data: bytes.iter().map(|b| *b as i8).collect() }
    }
}

/// Result of one analysis pass.
#[derive(Debug, Clone)]
pub struct FileProfile {
    pub sample_rate: u32,
    pub channels: usize,
    pub frames: u64,
    pub grid: Grid,
    /// Frames per envelope bin (about 1 ms).
    pub env_bin_frames: u32,
    /// Peak absolute sample per envelope bin, across channels.
    pub env: Vec<f32>,
    pub n_fft: u32,
    pub stft_hop: u32,
    pub onsets: Vec<Onset>,
    /// Zoom levels from fine to coarse: 10 ms, 100 ms and 1 s bins.
    pub peaks: Vec<PeakLevel>,
    /// Sum of squares per channel.
    pub sum_sq: Vec<f64>,
    /// Sum of products of the first two channels.
    pub sum_lr: f64,
    /// Largest absolute sample per channel.
    pub sample_peak: Vec<f32>,
    /// Mean power per band, linear re full scale.
    pub band_power: [f64; N_BANDS],
    pub centroid_hz: Option<f64>,
    /// Integrated loudness per EBU R128, when defined.
    pub lufs_i: Option<f64>,
    /// Largest true peak across channels, linear.
    pub true_peak: Option<f64>,
}

impl FileProfile {
    pub fn peak(&self) -> f32 {
        self.sample_peak.iter().copied().fold(0.0, f32::max)
    }

    pub fn duration_s(&self) -> f64 {
        self.frames as f64 / self.sample_rate.max(1) as f64
    }
}

pub struct StreamAnalyzer {
    sr: u32,
    ch: usize,
    frames: u64,
    ebu: Option<EbuR128>,
    sum_sq: Vec<f64>,
    sum_lr: f64,
    peak: Vec<f32>,
    // 1 ms envelope
    env_bin: u32,
    env_fill: u32,
    env_cur: f32,
    env: Vec<f32>,
    // grid level
    grid_hop: u32,
    grid_fill: u32,
    grid_sum: f64,
    grid_level: Vec<f32>,
    // waveform peaks, finest level
    pk_bin: u32,
    pk_fill: u32,
    pk_min: Vec<f32>,
    pk_max: Vec<f32>,
    pk_data: Vec<i8>,
    // STFT
    n_fft: usize,
    hop: usize,
    window: Vec<f32>,
    win_sq_sum: f64,
    fft: Arc<dyn Fft<f32>>,
    scratch: Vec<Complex<f32>>,
    fbuf: Vec<Complex<f32>>,
    power: Vec<f32>,
    pending: Vec<Vec<f32>>,
    pend_pos: usize,
    stft_index: u64,
    band_bins: [(usize, usize); N_BANDS],
    flux_bins: Vec<(usize, usize)>,
    cell_band_sum: Vec<[f64; N_BANDS]>,
    cell_band_n: Vec<u32>,
    flux_prev: VecDeque<[f32; FLUX_BANDS]>,
    flux: Vec<f32>,
    band_power_total: [f64; N_BANDS],
    centroid_num: f64,
    centroid_den: f64,
}

fn bin_range(lo_hz: f32, hi_hz: f32, sr: u32, n_fft: usize) -> (usize, usize) {
    let bin_hz = sr as f32 / n_fft as f32;
    let nyq = n_fft / 2;
    let lo = ((lo_hz / bin_hz).ceil() as usize).clamp(1, nyq);
    let hi = ((hi_hz / bin_hz).ceil() as usize).clamp(lo, nyq + 1);
    (lo, hi)
}

impl StreamAnalyzer {
    pub fn new(sample_rate: u32, channels: usize) -> StreamAnalyzer {
        let sr = sample_rate.max(1);
        let ch = channels.max(1);
        let n_fft = stft_size(sr);
        let hop = n_fft / 4;
        let window: Vec<f32> = (0..n_fft)
            .map(|i| {
                (0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / n_fft as f64).cos()) as f32
            })
            .collect();
        let win_sq_sum = window.iter().map(|w| (*w as f64).powi(2)).sum();
        let fft = FftPlanner::<f32>::new().plan_fft_forward(n_fft);
        let scratch = vec![Complex::new(0.0, 0.0); fft.get_inplace_scratch_len()];
        let mut band_bins = [(0usize, 0usize); N_BANDS];
        for (b, bins) in band_bins.iter_mut().enumerate() {
            *bins = bin_range(BAND_EDGES_HZ[b], BAND_EDGES_HZ[b + 1], sr, n_fft);
        }
        let f_top = (sr as f32 / 2.0).min(20_000.0);
        let f_low = 40.0f32.min(f_top / 4.0);
        let ratio = (f_top / f_low).powf(1.0 / FLUX_BANDS as f32);
        let flux_bins = (0..FLUX_BANDS)
            .map(|b| {
                let (lo, hi) =
                    bin_range(f_low * ratio.powi(b as i32), f_low * ratio.powi(b as i32 + 1), sr, n_fft);
                (lo, hi.max(lo + 1).min(n_fft / 2 + 1))
            })
            .collect();
        let ebu = EbuR128::new(ch as u32, sr, Mode::I | Mode::TRUE_PEAK).ok();
        let mut flux_prev = VecDeque::with_capacity(FLUX_LAG);
        for _ in 0..FLUX_LAG {
            flux_prev.push_back([FLUX_FLOOR_DB; FLUX_BANDS]);
        }
        StreamAnalyzer {
            sr,
            ch,
            frames: 0,
            ebu,
            sum_sq: vec![0.0; ch],
            sum_lr: 0.0,
            peak: vec![0.0; ch],
            env_bin: (sr / ENV_HZ).max(1),
            env_fill: 0,
            env_cur: 0.0,
            env: Vec::new(),
            grid_hop: (sr / GRID_HZ).max(1),
            grid_fill: 0,
            grid_sum: 0.0,
            grid_level: Vec::new(),
            pk_bin: ((sr as f64 / PEAK_HZ as f64).round() as u32).max(1),
            pk_fill: 0,
            pk_min: vec![0.0; ch],
            pk_max: vec![0.0; ch],
            pk_data: Vec::new(),
            n_fft,
            hop,
            window,
            win_sq_sum,
            fft,
            scratch,
            fbuf: vec![Complex::new(0.0, 0.0); n_fft],
            power: vec![0.0; n_fft / 2 + 1],
            // Half a window of leading silence centres STFT frame j on j·hop.
            pending: vec![vec![0.0; n_fft / 2]; ch],
            pend_pos: 0,
            stft_index: 0,
            band_bins,
            flux_bins,
            cell_band_sum: Vec::new(),
            cell_band_n: Vec::new(),
            flux_prev,
            flux: Vec::new(),
            band_power_total: [0.0; N_BANDS],
            centroid_num: 0.0,
            centroid_den: 0.0,
        }
    }

    /// Feed interleaved samples. Any trailing partial frame is ignored.
    pub fn push(&mut self, interleaved: &[f32]) {
        let ch = self.ch;
        let usable = interleaved.len() - interleaved.len() % ch;
        let data = &interleaved[..usable];
        if data.is_empty() {
            return;
        }
        if let Some(ebu) = self.ebu.as_mut() {
            if ebu.add_frames_f32(data).is_err() {
                self.ebu = None;
            }
        }
        for frame in data.chunks_exact(ch) {
            let mut frame_peak = 0.0f32;
            let mut frame_sq = 0.0f64;
            for (c, &v) in frame.iter().enumerate() {
                let a = v.abs();
                if a > self.peak[c] {
                    self.peak[c] = a;
                }
                if a > frame_peak {
                    frame_peak = a;
                }
                let sq = v as f64 * v as f64;
                self.sum_sq[c] += sq;
                frame_sq += sq;
                if v < self.pk_min[c] {
                    self.pk_min[c] = v;
                }
                if v > self.pk_max[c] {
                    self.pk_max[c] = v;
                }
            }
            if ch >= 2 {
                self.sum_lr += frame[0] as f64 * frame[1] as f64;
            }
            if frame_peak > self.env_cur {
                self.env_cur = frame_peak;
            }
            self.env_fill += 1;
            if self.env_fill == self.env_bin {
                self.env.push(self.env_cur);
                self.env_cur = 0.0;
                self.env_fill = 0;
            }
            self.grid_sum += frame_sq;
            self.grid_fill += 1;
            if self.grid_fill == self.grid_hop {
                self.flush_grid_cell();
            }
            self.pk_fill += 1;
            if self.pk_fill == self.pk_bin {
                self.flush_peak_bin();
            }
        }
        let frames = data.len() / ch;
        self.frames += frames as u64;
        for c in 0..ch {
            let plane = &mut self.pending[c];
            plane.reserve(frames);
            plane.extend(data.iter().skip(c).step_by(ch));
        }
        self.run_stft(false);
    }

    fn flush_grid_cell(&mut self) {
        let n = self.grid_fill as f64 * self.ch as f64;
        let ms = if n > 0.0 { self.grid_sum / n } else { 0.0 };
        self.grid_level.push(if ms > 1e-18 { (10.0 * ms.log10()) as f32 } else { f32::NEG_INFINITY });
        self.grid_sum = 0.0;
        self.grid_fill = 0;
    }

    fn flush_peak_bin(&mut self) {
        for c in 0..self.ch {
            self.pk_data.push((self.pk_min[c] * 127.0).round().clamp(-127.0, 127.0) as i8);
            self.pk_data.push((self.pk_max[c] * 127.0).round().clamp(-127.0, 127.0) as i8);
            self.pk_min[c] = 0.0;
            self.pk_max[c] = 0.0;
        }
        self.pk_fill = 0;
    }

    fn run_stft(&mut self, flush: bool) {
        loop {
            let available = self.pending[0].len() - self.pend_pos;
            if available < self.n_fft {
                break;
            }
            if flush && self.stft_index * self.hop as u64 >= self.frames {
                break;
            }
            self.process_frame();
            self.pend_pos += self.hop;
            self.stft_index += 1;
            if self.pend_pos > 16 * self.n_fft {
                let pos = self.pend_pos;
                for plane in &mut self.pending {
                    plane.drain(..pos);
                }
                self.pend_pos = 0;
            }
        }
    }

    fn process_frame(&mut self) {
        let n = self.n_fft;
        let half = n / 2;
        self.power.iter_mut().for_each(|p| *p = 0.0);
        for c in 0..self.ch {
            let src = &self.pending[c][self.pend_pos..self.pend_pos + n];
            for ((dst, x), w) in self.fbuf.iter_mut().zip(src).zip(&self.window) {
                *dst = Complex::new(x * w, 0.0);
            }
            self.fft.process_with_scratch(&mut self.fbuf, &mut self.scratch);
            for (p, x) in self.power.iter_mut().zip(&self.fbuf[..=half]) {
                *p += x.norm_sqr();
            }
        }
        // One-sided power per bin so that the bins sum to the mean square.
        let scale = (2.0 / (self.ch as f64 * n as f64 * self.win_sq_sum)) as f32;
        let bin_hz = self.sr as f64 / n as f64;

        let mut bands = [0.0f64; N_BANDS];
        for (b, (lo, hi)) in self.band_bins.iter().enumerate() {
            let mut acc = 0.0f64;
            for k in *lo..*hi {
                let p = (self.power[k] * scale) as f64;
                acc += p;
                self.centroid_num += p * k as f64 * bin_hz;
                self.centroid_den += p;
            }
            bands[b] = acc;
            self.band_power_total[b] += acc;
        }
        let centre = self.stft_index * self.hop as u64;
        let cell = (centre / self.grid_hop as u64) as usize;
        if self.cell_band_sum.len() <= cell {
            self.cell_band_sum.resize(cell + 1, [0.0; N_BANDS]);
            self.cell_band_n.resize(cell + 1, 0);
        }
        for b in 0..N_BANDS {
            self.cell_band_sum[cell][b] += bands[b];
        }
        self.cell_band_n[cell] += 1;

        let mut cur = [FLUX_FLOOR_DB; FLUX_BANDS];
        let mut rise = 0.0f32;
        let prev = self.flux_prev.front().copied().unwrap_or([FLUX_FLOOR_DB; FLUX_BANDS]);
        for (b, (lo, hi)) in self.flux_bins.iter().enumerate() {
            let mut acc = 0.0f32;
            for k in *lo..*hi {
                acc += self.power[k];
            }
            let db = 10.0 * (acc * scale + 1e-10).log10();
            cur[b] = db;
            rise += (db - prev[b]).max(0.0);
        }
        self.flux.push(rise / FLUX_BANDS as f32);
        self.flux_prev.pop_front();
        self.flux_prev.push_back(cur);
    }

    pub fn finish(mut self) -> FileProfile {
        if self.env_fill > 0 {
            self.env.push(self.env_cur);
        }
        if self.grid_fill > 0 {
            self.flush_grid_cell();
        }
        if self.pk_fill > 0 {
            self.flush_peak_bin();
        }
        // Trailing silence lets every frame centred inside the audio run.
        let pad = self.n_fft;
        for plane in &mut self.pending {
            plane.extend(std::iter::repeat(0.0).take(pad));
        }
        self.run_stft(true);

        let cells = self.grid_level.len();
        let mut band_db = Vec::with_capacity(cells * N_BANDS);
        for cell in 0..cells {
            let (sum, n) = match self.cell_band_sum.get(cell) {
                Some(s) => (*s, self.cell_band_n[cell]),
                None => ([0.0; N_BANDS], 0),
            };
            for b in sum.iter() {
                let p = if n > 0 { b / n as f64 } else { 0.0 };
                band_db.push(if p > 1e-18 { (10.0 * p.log10()) as f32 } else { f32::NEG_INFINITY });
            }
        }
        let grid = Grid { hop_frames: self.grid_hop, level_db: self.grid_level.clone(), band_db };

        let stft_frames = self.flux.len().max(1) as f64;
        let mut band_power = [0.0f64; N_BANDS];
        for b in 0..N_BANDS {
            band_power[b] = self.band_power_total[b] / stft_frames;
        }
        let centroid_hz = if self.centroid_den > 1e-18 {
            Some(self.centroid_num / self.centroid_den)
        } else {
            None
        };

        let file_peak = self.peak.iter().copied().fold(0.0, f32::max);
        let onsets = self.pick_onsets(file_peak);
        let peaks = self.build_peak_levels();

        let (mut lufs_i, mut true_peak) = (None, None);
        if file_peak > 1e-9 {
            if let Some(ebu) = self.ebu.as_ref() {
                if let Ok(l) = ebu.loudness_global() {
                    if l.is_finite() {
                        lufs_i = Some(l);
                    }
                }
                let mut tp = 0.0f64;
                let mut ok = true;
                for c in 0..self.ch as u32 {
                    match ebu.true_peak(c) {
                        Ok(v) => tp = tp.max(v),
                        Err(_) => ok = false,
                    }
                }
                if ok && tp > 0.0 {
                    true_peak = Some(tp.max(file_peak as f64));
                }
            }
        }

        FileProfile {
            sample_rate: self.sr,
            channels: self.ch,
            frames: self.frames,
            grid,
            env_bin_frames: self.env_bin,
            env: self.env,
            n_fft: self.n_fft as u32,
            stft_hop: self.hop as u32,
            onsets,
            peaks,
            sum_sq: self.sum_sq,
            sum_lr: self.sum_lr,
            sample_peak: self.peak,
            band_power,
            centroid_hz,
            lufs_i,
            true_peak,
        }
    }

    fn build_peak_levels(&self) -> Vec<PeakLevel> {
        let ch = self.ch;
        let fine = PeakLevel {
            frames_per_bin: self.pk_bin,
            channels: ch as u16,
            data: self.pk_data.clone(),
        };
        let coarser = |src: &PeakLevel| -> PeakLevel {
            let stride = ch * 2;
            let mut data = Vec::with_capacity(src.data.len() / 10 + stride);
            for group in src.data.chunks(stride * 10) {
                for c in 0..ch {
                    let mut lo = i8::MAX;
                    let mut hi = i8::MIN;
                    for bin in group.chunks_exact(stride) {
                        lo = lo.min(bin[c * 2]);
                        hi = hi.max(bin[c * 2 + 1]);
                    }
                    data.push(lo);
                    data.push(hi);
                }
            }
            PeakLevel { frames_per_bin: src.frames_per_bin * 10, channels: ch as u16, data }
        };
        let mid = coarser(&fine);
        let coarse = coarser(&mid);
        vec![fine, mid, coarse]
    }

    fn pick_onsets(&self, file_peak: f32) -> Vec<Onset> {
        let flux = &self.flux;
        let n = flux.len();
        if n == 0 || file_peak <= 1e-9 || self.env.is_empty() {
            return Vec::new();
        }
        let hop_s = self.hop as f64 / self.sr as f64;
        let radius = ((0.5 / hop_s).round() as usize).max(4);
        let neighbourhood = 3usize;
        let env_bin = self.env_bin as u64;
        let gate = file_peak * 0.01;
        let mut window: Vec<f32> = Vec::with_capacity(2 * radius + 1);
        let mut found: Vec<Onset> = Vec::new();

        for j in 0..n {
            let v = flux[j];
            if v < 2.0 {
                continue;
            }
            let lo = j.saturating_sub(neighbourhood);
            let hi = (j + neighbourhood + 1).min(n);
            if flux[lo..j].iter().any(|x| *x >= v) || flux[j + 1..hi].iter().any(|x| *x > v) {
                continue;
            }
            let wlo = j.saturating_sub(radius);
            let whi = (j + radius + 1).min(n);
            window.clear();
            window.extend_from_slice(&flux[wlo..whi]);
            let mid = window.len() / 2;
            let (_, med, _) = window.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
            let med = *med;
            window.iter_mut().for_each(|x| *x = (*x - med).abs());
            let (_, mad, _) = window.select_nth_unstable_by(mid, |a, b| a.total_cmp(b));
            let mad = *mad;
            if v <= med + (4.0 * mad).max(2.0) {
                continue;
            }

            // Refine on the 1 ms envelope inside the span the frame can see.
            let centre = j as u64 * self.hop as u64;
            let back = (self.n_fft / 2 + FLUX_LAG * self.hop) as u64;
            let b0 = (centre.saturating_sub(back) / env_bin) as usize;
            let b1 = (((centre + self.n_fft as u64 / 2) / env_bin) as usize + 1).min(self.env.len());
            if b0 >= b1 {
                continue;
            }
            let span = &self.env[b0..b1];
            let peak = span.iter().copied().fold(0.0, f32::max);
            if peak < gate {
                continue;
            }
            let pre0 = b0.saturating_sub(30);
            let base = if b0 > pre0 {
                let mut pre: Vec<f32> = self.env[pre0..b0].to_vec();
                let m = pre.len() / 2;
                *pre.select_nth_unstable_by(m, |a, b| a.total_cmp(b)).1
            } else {
                0.0
            };
            let frame = if peak > base * 1.2 {
                let thr = base + 0.3 * (peak - base);
                let idx = span.iter().position(|e| *e >= thr).unwrap_or(0);
                (b0 + idx) as u64 * env_bin
            } else {
                centre.saturating_sub(self.hop as u64)
            };
            found.push(Onset { frame: frame.min(self.frames.saturating_sub(1)), strength_db: v - med });
        }

        // Keep the stronger of two onsets closer than 50 ms.
        found.sort_by_key(|o| o.frame);
        let min_gap = (self.sr as u64) / 20;
        let mut out: Vec<Onset> = Vec::with_capacity(found.len());
        for o in found {
            match out.last_mut() {
                Some(last) if o.frame.saturating_sub(last.frame) < min_gap => {
                    if o.strength_db > last.strength_db {
                        // Keep the earlier position: the later detection is the same rise.
                        last.strength_db = o.strength_db;
                    }
                }
                _ => out.push(o),
            }
        }
        out
    }
}

/// Analyse a buffer already in memory.
pub fn analyze_buffer(interleaved: &[f32], channels: usize, sample_rate: u32) -> FileProfile {
    let mut a = StreamAnalyzer::new(sample_rate, channels);
    // Bounded blocks keep the STFT backlog small.
    let block = 16_384 * channels.max(1);
    for chunk in interleaved.chunks(block) {
        a.push(chunk);
    }
    a.finish()
}
