//! Region planning (KTD3). Regions are the unit of search, and every boundary
//! is a source sample frame so results stay exact at any analysis rate.
//!
//! Four kinds share a recording:
//! - `window`: 10 s windows on a 5 s hop across the whole timeline, the last
//!   one anchored to the end, short files whole;
//! - `event`: onset to decay with handles, split at silences between takes;
//! - `gesture`: a longer take whose level evolves;
//! - `loop`: a steady stretch with loop points chosen for matching energy and
//!   spectrum on both sides of the seam.

use crate::profile::{FileProfile, N_BANDS};
use serde::{Deserialize, Serialize};

pub const WINDOW_SECONDS: u64 = 10;
pub const HOP_SECONDS: u64 = 5;
/// Longest event, gesture or loop region.
pub const MAX_SPAN_SECONDS: u64 = 30;
/// Most onset-driven events kept per file, strongest first.
pub const MAX_ONSET_EVENTS: usize = 16;
/// Most loop candidates kept per file, longest first.
pub const MAX_LOOPS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RegionKind {
    Window,
    Event,
    Gesture,
    Loop,
}

impl RegionKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            RegionKind::Window => "window",
            RegionKind::Event => "event",
            RegionKind::Gesture => "gesture",
            RegionKind::Loop => "loop",
        }
    }

    /// One letter used in stable region keys.
    pub fn letter(&self) -> char {
        match self {
            RegionKind::Window => 'w',
            RegionKind::Event => 'e',
            RegionKind::Gesture => 'g',
            RegionKind::Loop => 'l',
        }
    }

    pub fn parse(s: &str) -> Option<RegionKind> {
        match s {
            "window" => Some(RegionKind::Window),
            "event" => Some(RegionKind::Event),
            "gesture" => Some(RegionKind::Gesture),
            "loop" => Some(RegionKind::Loop),
            _ => None,
        }
    }
}

/// Why a region exists. All fields are optional hints for later editing.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RegionHints {
    /// Source frame of the onset that anchors an event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onset_frame: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onset_strength_db: Option<f32>,
    /// How the span was found: `take`, `onset`, `cue` or `steady`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// Explicit cue points inside the region, as source frames.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cue_frames: Vec<u64>,
    /// Level range across a loop candidate, in dB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steadiness_db: Option<f32>,
    /// Energy and spectrum mismatch across the loop seam on the grid, in dB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seam_mismatch_db: Option<f32>,
}

impl RegionHints {
    pub fn is_empty(&self) -> bool {
        *self == RegionHints::default()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RegionSpan {
    pub kind: RegionKind,
    pub start_frame: u64,
    pub end_frame: u64,
    pub hints: RegionHints,
}

impl RegionSpan {
    pub fn frames(&self) -> u64 {
        self.end_frame - self.start_frame
    }
}

/// 10 s windows on a 5 s hop. The last window is anchored to the end of the
/// file, identical spans are dropped and a file up to 10 s is one region.
pub fn base_windows(frames: u64, sample_rate: u32) -> Vec<(u64, u64)> {
    if frames == 0 || sample_rate == 0 {
        return Vec::new();
    }
    let window = WINDOW_SECONDS * sample_rate as u64;
    let hop = HOP_SECONDS * sample_rate as u64;
    if frames <= window {
        return vec![(0, frames)];
    }
    let mut out = Vec::new();
    let mut start = 0u64;
    while start + window <= frames {
        out.push((start, start + window));
        start += hop;
    }
    let last = (frames - window, frames);
    if out.last() != Some(&last) {
        out.push(last);
    }
    out
}

fn iou(a: (u64, u64), b: (u64, u64)) -> f64 {
    let inter = a.1.min(b.1).saturating_sub(a.0.max(b.0));
    let union = a.1.max(b.1) - a.0.min(b.0);
    if union == 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}

fn db(x: f32) -> f32 {
    if x > 1e-9 {
        20.0 * x.log10()
    } else {
        -180.0
    }
}

/// Sliding maximum over `radius` bins on each side.
fn hold_max(env: &[f32], radius: usize) -> Vec<f32> {
    let n = env.len();
    let mut out = vec![0.0f32; n];
    let mut dq: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
    let mut next = 0usize;
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = (i + radius + 1).min(n);
        while next < hi {
            while dq.back().map(|b| env[*b] <= env[next]).unwrap_or(false) {
                dq.pop_back();
            }
            dq.push_back(next);
            next += 1;
        }
        let lo = i.saturating_sub(radius);
        while dq.front().map(|f| *f < lo).unwrap_or(false) {
            dq.pop_front();
        }
        *slot = dq.front().map(|f| env[*f]).unwrap_or(0.0);
    }
    out
}

fn percentile(values: &[f32], q: f64) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let mut v = values.to_vec();
    let idx = ((v.len() - 1) as f64 * q).round() as usize;
    *v.select_nth_unstable_by(idx, |a, b| a.total_cmp(b)).1
}

/// A stretch of activity between silences, in envelope bins.
#[derive(Debug, Clone, Copy)]
struct Take {
    /// First and one-past-last bin above the activity threshold.
    core: (usize, usize),
    /// Core widened by the pre-roll and the tail.
    span: (usize, usize),
}

struct Activity {
    smooth: Vec<f32>,
    takes: Vec<Take>,
    floor: f32,
}

/// Split the envelope into takes separated by at least 200 ms of quiet.
fn find_takes(env: &[f32], bins_per_s: f64) -> Activity {
    let ms = |m: f64| ((m / 1000.0 * bins_per_s).round() as usize).max(1);
    let smooth = hold_max(env, ms(5.0));
    let peak = smooth.iter().copied().fold(0.0, f32::max);
    if peak <= 1e-6 {
        return Activity { smooth, takes: Vec::new(), floor: 0.0 };
    }
    let peak_db = db(peak);
    let floor = percentile(&smooth, 0.10);
    let floor_db = db(floor);
    // Trust the floor only when it is clearly quieter than the programme.
    let thr_db = if floor_db < peak_db - 30.0 {
        (peak_db - 50.0).max(floor_db + 10.0)
    } else {
        peak_db - 50.0
    }
    .max(-90.0);
    let thr = 10f32.powf(thr_db / 20.0);
    let tail_thr = 10f32.powf((thr_db - 15.0).max(floor_db + 3.0).max(-100.0) / 20.0).min(thr);

    // Active runs, joined across gaps shorter than 200 ms.
    let min_gap = ms(200.0);
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut i = 0usize;
    let n = smooth.len();
    while i < n {
        if smooth[i] >= thr {
            let start = i;
            while i < n && smooth[i] >= thr {
                i += 1;
            }
            match runs.last_mut() {
                Some(last) if start - last.1 < min_gap => last.1 = i,
                _ => runs.push((start, i)),
            }
        } else {
            i += 1;
        }
    }

    let pre = ms(10.0);
    let post = ms(20.0);
    let max_tail = ms(1000.0);
    let mut takes = Vec::with_capacity(runs.len());
    for (idx, &(a, b)) in runs.iter().enumerate() {
        let prev_end = if idx > 0 { runs[idx - 1].1 } else { 0 };
        let next_start = runs.get(idx + 1).map(|r| r.0).unwrap_or(n);
        let start = a.saturating_sub(pre).max(prev_end);
        // Follow the tail below the activity threshold so decays stay intact.
        let limit = next_start.saturating_sub(pre).max(b).min(b + max_tail).min(n);
        let mut end = b;
        while end < limit && smooth[end] >= tail_thr {
            end += 1;
        }
        let end = (end + post).min(next_start.saturating_sub(pre).max(end)).min(n);
        takes.push(Take { core: (a, b), span: (start, end) });
    }
    Activity { smooth, takes, floor }
}

/// Decide whether a take reads as an event, an evolving gesture or neither.
fn classify_take(smooth: &[f32], core: (usize, usize), bins_per_s: f64) -> Option<RegionKind> {
    let len = core.1 - core.0;
    let seconds = len as f64 / bins_per_s;
    if seconds < 1.5 {
        return Some(RegionKind::Event);
    }
    // Level contour in 100 ms steps.
    let step = ((bins_per_s / 10.0).round() as usize).max(1);
    let contour: Vec<f32> = smooth[core.0..core.1]
        .chunks(step)
        .map(|c| db(c.iter().copied().fold(0.0, f32::max)))
        .collect();
    if contour.len() < 4 {
        return Some(RegionKind::Event);
    }
    let (peak_idx, peak_db) = contour
        .iter()
        .copied()
        .enumerate()
        .fold((0usize, f32::MIN), |acc, (i, v)| if v > acc.1 { (i, v) } else { acc });
    let tail_from = contour.len() - (contour.len() / 5).max(1);
    let tail_db = contour[tail_from..].iter().copied().fold(f32::MIN, f32::max);
    if (peak_idx as f64) < contour.len() as f64 * 0.25 && tail_db <= peak_db - 12.0 {
        return Some(RegionKind::Event);
    }
    let low = percentile(&contour, 0.10);
    if peak_db - low >= 9.0 {
        return Some(RegionKind::Gesture);
    }
    None
}

/// Plan every region of a file from its analysis profile. `cues` are explicit
/// cue points from the file, kept as hints.
pub fn plan_regions(profile: &FileProfile, cues: &[u64]) -> Vec<RegionSpan> {
    let frames = profile.frames;
    let sr = profile.sample_rate;
    let mut out: Vec<RegionSpan> = base_windows(frames, sr)
        .into_iter()
        .map(|(s, e)| RegionSpan { kind: RegionKind::Window, start_frame: s, end_frame: e, hints: RegionHints::default() })
        .collect();
    if frames == 0 || profile.env.is_empty() {
        return out;
    }
    let windows: Vec<(u64, u64)> = out.iter().map(|r| (r.start_frame, r.end_frame)).collect();
    let env_bin = profile.env_bin_frames.max(1) as u64;
    let bins_per_s = sr as f64 / env_bin as f64;
    let to_frame = |bin: usize| (bin as u64 * env_bin).min(frames);
    let max_span = MAX_SPAN_SECONDS * sr as u64;
    let covered_by_window = |span: (u64, u64)| windows.iter().any(|w| iou(*w, span) >= 0.9);

    let activity = find_takes(&profile.env, bins_per_s);
    let smooth = &activity.smooth;
    let mut shaped: Vec<RegionSpan> = Vec::new();

    // Takes between silences.
    for take in &activity.takes {
        let span = (to_frame(take.span.0), to_frame(take.span.1));
        if span.1 <= span.0 || span.1 - span.0 > max_span {
            continue;
        }
        let Some(kind) = classify_take(smooth, take.core, bins_per_s) else { continue };
        if covered_by_window(span) {
            continue;
        }
        shaped.push(RegionSpan {
            kind,
            start_frame: span.0,
            end_frame: span.1,
            hints: RegionHints {
                onset_frame: Some(to_frame(take.core.0)),
                origin: Some("take".into()),
                ..RegionHints::default()
            },
        });
    }

    // Onsets inside continuing sound, strongest first. Cue points count as onsets.
    let ms = |m: f64| ((m / 1000.0 * bins_per_s).round() as usize).max(1);
    let mut candidates: Vec<(u64, f32, &'static str)> = profile
        .onsets
        .iter()
        .filter(|o| o.strength_db >= 5.0)
        .map(|o| (o.frame, o.strength_db, "onset"))
        .collect();
    for c in cues.iter().filter(|c| **c > 0 && **c < frames) {
        candidates.push((*c, f32::MAX, "cue"));
    }
    candidates.sort_by(|a, b| b.1.total_cmp(&a.1));
    let near = sr as u64 / 20;
    let mut onset_events = 0usize;
    for (frame, strength, origin) in candidates {
        if onset_events >= MAX_ONSET_EVENTS {
            break;
        }
        if shaped.iter().any(|r| frame.abs_diff(r.hints.onset_frame.unwrap_or(r.start_frame)) < near) {
            continue;
        }
        let o = (frame / env_bin) as usize;
        if o >= smooth.len() {
            continue;
        }
        let Some(take) = activity.takes.iter().find(|t| o + ms(5.0) >= t.core.0 && o < t.span.1) else {
            continue;
        };
        let peak_end = (o + ms(100.0)).min(smooth.len());
        let (peak_off, peak) = smooth[o..peak_end]
            .iter()
            .copied()
            .enumerate()
            .fold((0usize, 0.0f32), |acc, (i, v)| if v > acc.1 { (i, v) } else { acc });
        let pre_lo = o.saturating_sub(ms(60.0));
        let pre_hi = o.saturating_sub(ms(10.0));
        let pre = if pre_hi > pre_lo { percentile(&smooth[pre_lo..pre_hi], 0.5) } else { 0.0 };
        if origin == "onset" && peak < pre * 2.0 {
            continue;
        }
        // Decay: back near the level before the onset, or 30 dB down, held for 30 ms.
        let target = (pre * 1.4).max(peak * 0.03).max(activity.floor);
        let hold = ms(30.0);
        let limit = take.span.1.min(o + (WINDOW_SECONDS as f64 * bins_per_s) as usize).min(smooth.len());
        let mut d = o + peak_off;
        let mut below = 0usize;
        while d < limit {
            if smooth[d] <= target {
                below += 1;
                if below >= hold {
                    d = d + 1 - hold;
                    break;
                }
            } else {
                below = 0;
            }
            d += 1;
        }
        let start_bin = o.saturating_sub(ms(10.0)).max(take.span.0);
        let end_bin = (d + ms(20.0)).min(take.span.1).min(smooth.len());
        let span = (to_frame(start_bin), to_frame(end_bin));
        if span.1 <= span.0 || (span.1 - span.0) < (sr as u64 * 40 / 1000) {
            continue;
        }
        if covered_by_window(span)
            || shaped.iter().any(|r| iou((r.start_frame, r.end_frame), span) >= 0.8)
        {
            continue;
        }
        shaped.push(RegionSpan {
            kind: RegionKind::Event,
            start_frame: span.0,
            end_frame: span.1,
            hints: RegionHints {
                onset_frame: Some(frame),
                onset_strength_db: if strength.is_finite() && strength < f32::MAX { Some(strength) } else { None },
                origin: Some(origin.into()),
                ..RegionHints::default()
            },
        });
        onset_events += 1;
    }

    shaped.extend(loop_candidates(profile));
    shaped.sort_by_key(|r| (r.start_frame, r.end_frame, r.kind.letter()));
    for r in &mut shaped {
        r.hints.cue_frames = cues
            .iter()
            .copied()
            .filter(|c| *c >= r.start_frame && *c < r.end_frame)
            .collect();
    }
    for r in &mut out {
        r.hints.cue_frames = cues
            .iter()
            .copied()
            .filter(|c| *c >= r.start_frame && *c < r.end_frame)
            .collect();
    }
    out.extend(shaped);
    out
}

/// Monotonic deque tracking the range of a series inside a sliding window.
struct RangeTracker {
    min: std::collections::VecDeque<(usize, f32)>,
    max: std::collections::VecDeque<(usize, f32)>,
}

impl RangeTracker {
    fn new() -> Self {
        RangeTracker { min: Default::default(), max: Default::default() }
    }
    fn push(&mut self, i: usize, v: f32) {
        while self.min.back().map(|b| b.1 >= v).unwrap_or(false) {
            self.min.pop_back();
        }
        self.min.push_back((i, v));
        while self.max.back().map(|b| b.1 <= v).unwrap_or(false) {
            self.max.pop_back();
        }
        self.max.push_back((i, v));
    }
    fn evict_before(&mut self, lo: usize) {
        while self.min.front().map(|f| f.0 < lo).unwrap_or(false) {
            self.min.pop_front();
        }
        while self.max.front().map(|f| f.0 < lo).unwrap_or(false) {
            self.max.pop_front();
        }
    }
    fn range(&self) -> f32 {
        match (self.min.front(), self.max.front()) {
            (Some(a), Some(b)) => b.1 - a.1,
            _ => 0.0,
        }
    }
    fn clear(&mut self) {
        self.min.clear();
        self.max.clear();
    }
}

/// Steady stretches of at least 2 s with loop points chosen so energy and
/// spectrum match on both sides of the seam.
fn loop_candidates(profile: &FileProfile) -> Vec<RegionSpan> {
    let grid = &profile.grid;
    let cells = grid.cells();
    let hop = grid.hop_frames.max(1) as u64;
    let cells_per_s = (profile.sample_rate as f64 / hop as f64).max(1.0);
    let min_cells = (2.0 * cells_per_s).round() as usize;
    if cells < min_cells {
        return Vec::new();
    }
    const SILENT: f32 = -140.0;
    let clean = |v: f32| if v.is_finite() { v } else { SILENT };

    // Smooth each series over 0.5 s so texture grain does not break a stretch.
    let radius = ((0.25 * cells_per_s).round() as usize).max(1);
    let smooth_series = |get: &dyn Fn(usize) -> f32| -> Vec<f32> {
        let raw: Vec<f32> = (0..cells).map(|i| clean(get(i))).collect();
        let mut prefix = vec![0.0f64; cells + 1];
        for i in 0..cells {
            prefix[i + 1] = prefix[i] + raw[i] as f64;
        }
        (0..cells)
            .map(|i| {
                let lo = i.saturating_sub(radius);
                let hi = (i + radius + 1).min(cells);
                ((prefix[hi] - prefix[lo]) / (hi - lo) as f64) as f32
            })
            .collect()
    };
    let level = smooth_series(&|i| grid.level_db[i]);
    let peak_level = level.iter().copied().fold(f32::MIN, f32::max);
    if peak_level <= -100.0 {
        return Vec::new();
    }
    let band_mean: Vec<f64> = profile.band_power.iter().map(|p| 10.0 * (p + 1e-18).log10()).collect();
    let loudest = band_mean.iter().copied().fold(f64::MIN, f64::max);
    let significant: Vec<usize> = (0..N_BANDS).filter(|b| band_mean[*b] >= loudest - 30.0).collect();
    let bands: Vec<Vec<f32>> = significant.iter().map(|b| smooth_series(&|i| grid.band(i, *b))).collect();

    const LEVEL_RANGE_DB: f32 = 3.0;
    const BAND_RANGE_DB: f32 = 6.0;
    let active = |i: usize| level[i] >= peak_level - 40.0;

    // Two-pointer scan for maximal windows inside the range limits.
    let mut level_tr = RangeTracker::new();
    let mut band_tr: Vec<RangeTracker> = bands.iter().map(|_| RangeTracker::new()).collect();
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut lo = 0usize;
    let mut best_for_lo: Option<(usize, usize)> = None;
    let flush = |best: &mut Option<(usize, usize)>, runs: &mut Vec<(usize, usize)>| {
        if let Some((a, b)) = best.take() {
            if b - a >= min_cells {
                runs.push((a, b));
            }
        }
    };
    for hi in 0..cells {
        if !active(hi) {
            flush(&mut best_for_lo, &mut runs);
            level_tr.clear();
            band_tr.iter_mut().for_each(|t| t.clear());
            lo = hi + 1;
            continue;
        }
        level_tr.push(hi, level[hi]);
        for (t, series) in band_tr.iter_mut().zip(&bands) {
            t.push(hi, series[hi]);
        }
        let mut moved = false;
        while level_tr.range() > LEVEL_RANGE_DB || band_tr.iter().any(|t| t.range() > BAND_RANGE_DB) {
            lo += 1;
            moved = true;
            level_tr.evict_before(lo);
            band_tr.iter_mut().for_each(|t| t.evict_before(lo));
        }
        if moved {
            flush(&mut best_for_lo, &mut runs);
        }
        if lo <= hi {
            best_for_lo = Some((lo, hi + 1));
        }
    }
    flush(&mut best_for_lo, &mut runs);

    // Longest first, without overlap.
    runs.sort_by_key(|r| std::cmp::Reverse(r.1 - r.0));
    let mut chosen: Vec<(usize, usize)> = Vec::new();
    for r in runs {
        if chosen.len() >= MAX_LOOPS {
            break;
        }
        if chosen.iter().all(|c| r.1 <= c.0 || r.0 >= c.1) {
            chosen.push(r);
        }
    }

    let max_cells = (MAX_SPAN_SECONDS as f64 * cells_per_s) as usize;
    let seam = |a: usize, b: usize| -> f32 {
        // Compare the 100 ms after the start with the 100 ms before the end.
        let head = |get: &dyn Fn(usize) -> f32| (clean(get(a)) + clean(get((a + 1).min(cells - 1)))) / 2.0;
        let tail = |get: &dyn Fn(usize) -> f32| (clean(get(b - 1)) + clean(get(b.saturating_sub(2)))) / 2.0;
        let mut d = (head(&|i| grid.level_db[i]) - tail(&|i| grid.level_db[i])).abs();
        let mut spec = 0.0f32;
        for b_idx in &significant {
            spec += (head(&|i| grid.band(i, *b_idx)) - tail(&|i| grid.band(i, *b_idx))).abs();
        }
        if !significant.is_empty() {
            d += spec / significant.len() as f32;
        }
        d
    };

    let mut out = Vec::new();
    for (mut a, mut b) in chosen {
        if b - a > max_cells {
            let mid = (a + b) / 2;
            a = mid - max_cells / 2;
            b = a + max_cells;
        }
        // Move each end inside its outer quarter to the best matching pair.
        let quarter = ((b - a) / 4).max(1);
        let step = (quarter / 8).max(1);
        let mut best = (a, b, seam(a, b));
        let mut s = a;
        while s < a + quarter {
            let mut e = b;
            while e > b - quarter {
                if e - s >= min_cells {
                    let d = seam(s, e);
                    if d < best.2 {
                        best = (s, e, d);
                    }
                }
                match e.checked_sub(step) {
                    Some(next) => e = next,
                    None => break,
                }
            }
            s += step;
        }
        let (s, e, mismatch) = best;
        let span_level = &level[s..e];
        let range = span_level.iter().copied().fold(f32::MIN, f32::max)
            - span_level.iter().copied().fold(f32::MAX, f32::min);
        let start_frame = s as u64 * hop;
        let end_frame = (e as u64 * hop).min(profile.frames);
        if end_frame <= start_frame {
            continue;
        }
        out.push(RegionSpan {
            kind: RegionKind::Loop,
            start_frame,
            end_frame,
            hints: RegionHints {
                origin: Some("steady".into()),
                steadiness_db: Some(range),
                seam_mismatch_db: Some(mismatch),
                ..RegionHints::default()
            },
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_file_is_one_region() {
        assert_eq!(base_windows(48_000 * 4, 48_000), vec![(0, 48_000 * 4)]);
        assert_eq!(base_windows(48_000 * 10, 48_000), vec![(0, 48_000 * 10)]);
        assert!(base_windows(0, 48_000).is_empty());
    }

    #[test]
    fn last_window_is_anchored_and_not_repeated() {
        let sr = 1000u32;
        // 20 s: 0-10, 5-15, 10-20 and no duplicate of the last.
        assert_eq!(base_windows(20_000, sr), vec![(0, 10_000), (5_000, 15_000), (10_000, 20_000)]);
        // 12 s: 0-10 then the end-anchored 2-12.
        assert_eq!(base_windows(12_000, sr), vec![(0, 10_000), (2_000, 12_000)]);
    }

    #[test]
    fn hold_max_matches_brute_force() {
        let env: Vec<f32> = (0..200).map(|i| ((i * 37) % 23) as f32).collect();
        let fast = hold_max(&env, 4);
        for i in 0..env.len() {
            let lo = i.saturating_sub(4);
            let hi = (i + 5).min(env.len());
            let brute = env[lo..hi].iter().copied().fold(0.0, f32::max);
            assert_eq!(fast[i], brute, "bin {i}");
        }
    }
}
