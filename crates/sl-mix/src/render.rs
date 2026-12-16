//! The offline renderer. A layer is cut at its source frames, resampled once
//! to the mix clock and processed in 32-bit float. No step depends on time,
//! threads or anything outside the recipe and the source bytes, so the same
//! recipe gives the same PCM on the same build and machine.
//!
//! Stems are written once and reused: a stem's file name carries a key
//! derived from everything that shapes its PCM, so a layer that is unchanged
//! between revisions keeps its stem, and a stem that is already printed
//! renders again even when its source has gone.

use crate::recipe::{canonical_json, FadeShape, Layer, LayerKind, LoopPoints, Op, Plan, Recipe};
use crate::{write_atomic, MixError, Result, Sources, Store, MIX_CHANNELS, MIX_RATE, RENDERER_VERSION};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sl_dsp::wav::{wav_bytes, SampleFormat, WavSpec};

/// Loudness a level-matched comparison preview is brought to.
pub const PREVIEW_LUFS: f64 = -23.0;
/// A level-matched preview never peaks above this.
pub const PREVIEW_PEAK_CEILING_DB: f64 = -1.0;

#[derive(Debug, Clone, Copy, Default)]
pub struct RenderOptions {
    /// Also write the summed master.
    pub master: bool,
    /// Also write a level-matched copy of the sum for comparison listening.
    /// Stems and the master are unaffected.
    pub preview_level_match: bool,
}

/// What is stored beside a stem.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StemInfo {
    pub key: String,
    pub role: String,
    pub variant: u32,
    pub renderer_version: u32,
    pub sample_rate: u32,
    pub channels: u16,
    pub frames: u64,
    /// BLAKE3 of the stem's samples as little-endian 32-bit floats.
    pub pcm_blake3: String,
    pub rms_db: Option<f64>,
    pub sample_peak_db: Option<f64>,
    pub true_peak_db: Option<f64>,
    pub lufs_i: Option<f64>,
}

/// How a loop will sound at its wrap once the player has applied its
/// crossfade.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SeamReport {
    /// 0 to 1, from `sl_dsp::loop_seam` on the loop body after the crossfade.
    pub quality: Option<f64>,
    /// The same score for a hard wrap with no crossfade.
    pub hard_wrap_quality: Option<f64>,
    /// Largest sample step across the wrap, over the channels.
    pub wrap_step: f64,
    /// RMS sample step between neighbouring frames around the wrap.
    pub typical_step: f64,
    /// Level of the crossfaded frames against the whole loop body, in
    /// decibels. Near 0 means the crossfade neither dips nor bumps.
    pub crossfade_level_db: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StemLoop {
    pub start: u64,
    pub end: u64,
    pub crossfade_frames: u64,
    pub seam: SeamReport,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StemReport {
    pub role: String,
    pub variant: u32,
    pub kind: LayerKind,
    /// Path relative to the store.
    pub file: String,
    pub key: String,
    pub pcm_blake3: String,
    pub frames: u64,
    pub duration_s: f64,
    /// True when an already printed stem was used.
    pub reused: bool,
    pub rms_db: Option<f64>,
    pub sample_peak_db: Option<f64>,
    pub true_peak_db: Option<f64>,
    pub lufs_i: Option<f64>,
    #[serde(rename = "loop")]
    pub loop_points: Option<StemLoop>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MasterReport {
    pub file: String,
    pub pcm_blake3: String,
    pub frames: u64,
    pub rms_db: Option<f64>,
    pub sample_peak_db: Option<f64>,
    pub lufs_i: Option<f64>,
    /// The sum exceeds full scale. The float master keeps it unclipped.
    pub over_full_scale: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PreviewReport {
    pub file: String,
    pub pcm_blake3: String,
    /// Gain applied to the sum to make the preview.
    pub gain_db: f64,
    /// `lufs` when integrated loudness could be measured, otherwise `rms`.
    pub matched_by: String,
    pub target: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RenderReport {
    pub recipe: String,
    pub parent: Option<String>,
    pub renderer_version: u32,
    pub sample_rate: u32,
    pub channels: u16,
    pub stems: Vec<StemReport>,
    pub master: Option<MasterReport>,
    pub preview: Option<PreviewReport>,
}

/// Render every layer of a recipe into the store.
pub fn render(store: &Store, recipe: &Recipe, sources: &dyn Sources, opts: &RenderOptions) -> Result<RenderReport> {
    recipe.validate()?;
    let mut stems = Vec::with_capacity(recipe.layers.len());
    let mut printed: Vec<(u64, Vec<f32>)> = Vec::new();
    let keep_pcm = opts.master || opts.preview_level_match;
    for layer in &recipe.layers {
        let (info, samples, reused) = match load_stem(store, recipe, layer) {
            Some((info, samples)) => (info, samples, true),
            None => {
                let (info, samples) = print_stem(store, recipe, layer, sources)?;
                (info, samples, false)
            }
        };
        let loop_points = match &layer.loop_points {
            Some(points) => {
                points
                    .validate(info.frames)
                    .map_err(|m| MixError::Invalid(format!("layer {}: {m}", layer.label())))?;
                Some(StemLoop {
                    start: points.start,
                    end: points.end,
                    crossfade_frames: points.crossfade_frames,
                    seam: predict_seam(&samples, MIX_CHANNELS, MIX_RATE, points),
                })
            }
            None => None,
        };
        stems.push(StemReport {
            role: layer.role.clone(),
            variant: layer.variant,
            kind: layer.kind,
            file: stem_file(layer, &info.key),
            key: info.key.clone(),
            pcm_blake3: info.pcm_blake3.clone(),
            frames: info.frames,
            duration_s: info.frames as f64 / MIX_RATE as f64,
            reused,
            rms_db: info.rms_db,
            sample_peak_db: info.sample_peak_db,
            true_peak_db: info.true_peak_db,
            lufs_i: info.lufs_i,
            loop_points,
        });
        if keep_pcm {
            printed.push((layer.offset_frames, samples));
        }
    }

    let (mut master, mut preview) = (None, None);
    if keep_pcm {
        let sum = sum_stems(&printed);
        let levels = sl_dsp::measure(&sum, MIX_CHANNELS, MIX_RATE);
        if opts.master {
            let file = format!("masters/{}.wav", recipe.id);
            write_float_wav(store, &file, &sum)?;
            master = Some(MasterReport {
                file,
                pcm_blake3: pcm_digest(&sum),
                frames: (sum.len() / MIX_CHANNELS) as u64,
                rms_db: levels.rms_db,
                sample_peak_db: levels.sample_peak_db,
                lufs_i: levels.lufs_i,
                over_full_scale: levels.sample_peak_db.is_some_and(|p| p > 0.0),
            });
        }
        if opts.preview_level_match {
            let (matched_by, mut gain_db) = match (levels.lufs_i, levels.rms_db) {
                (Some(lufs), _) => ("lufs", PREVIEW_LUFS - lufs),
                (None, Some(rms)) => ("rms", PREVIEW_LUFS - rms),
                (None, None) => ("rms", 0.0),
            };
            if let Some(peak) = levels.sample_peak_db {
                gain_db = gain_db.min(PREVIEW_PEAK_CEILING_DB - peak);
            }
            let gain = db_to_amp(gain_db) as f32;
            let matched: Vec<f32> = sum.iter().map(|v| v * gain).collect();
            let file = format!("previews/{}.level-matched.wav", recipe.id);
            write_float_wav(store, &file, &matched)?;
            preview = Some(PreviewReport {
                file,
                pcm_blake3: pcm_digest(&matched),
                gain_db,
                matched_by: matched_by.to_string(),
                target: PREVIEW_LUFS,
            });
        }
    }

    Ok(RenderReport {
        recipe: recipe.id.clone(),
        parent: recipe.parent.clone(),
        renderer_version: RENDERER_VERSION,
        sample_rate: MIX_RATE,
        channels: MIX_CHANNELS as u16,
        stems,
        master,
        preview,
    })
}

/// Key of a layer's stem: a hash of everything that shapes its PCM. Loop
/// points and the place in the master do not, so moving them keeps the stem.
/// The layer seed counts only when the layer draws from it.
pub fn stem_key(recipe: &Recipe, layer: &Layer) -> String {
    let seed = layer.has_op("vary").then(|| layer.seed(recipe.seed));
    let inputs = json!({
        "renderer_version": recipe.renderer_version,
        "mix": recipe.mix,
        "source": layer.source,
        "trim": layer.trim,
        "fade_in": layer.fade_in,
        "fade_out": layer.fade_out,
        "gain_db": layer.gain_db,
        "process": layer.process,
        "seed": seed,
    });
    blake3::hash(canonical_json(&inputs).as_bytes()).to_hex()[..16].to_string()
}

/// Path of a layer's stem, relative to the store.
pub fn stem_file(layer: &Layer, key: &str) -> String {
    format!("stems/{}.v{}.{key}.wav", layer.role, layer.variant)
}

/// A printed stem and its samples, or `NotRendered`.
pub fn read_stem(store: &Store, recipe: &Recipe, layer: &Layer) -> Result<(StemInfo, Vec<f32>)> {
    load_stem(store, recipe, layer)
        .ok_or_else(|| MixError::NotRendered { role: layer.role.clone(), variant: layer.variant })
}

/// A printed stem whose samples still match the digest recorded beside it.
fn load_stem(store: &Store, recipe: &Recipe, layer: &Layer) -> Option<(StemInfo, Vec<f32>)> {
    let key = stem_key(recipe, layer);
    let path = store.path(&stem_file(layer, &key));
    let info: StemInfo = serde_json::from_slice(&std::fs::read(path.with_extension("json")).ok()?).ok()?;
    let audio = sl_dsp::decode_file(&path).ok()?;
    let intact = info.key == key
        && audio.sample_rate == MIX_RATE
        && audio.channels == MIX_CHANNELS
        && audio.frames() == info.frames
        && pcm_digest(&audio.samples) == info.pcm_blake3;
    intact.then_some((info, audio.samples))
}

/// Render one layer from its source and store the stem.
fn print_stem(store: &Store, recipe: &Recipe, layer: &Layer, sources: &dyn Sources) -> Result<(StemInfo, Vec<f32>)> {
    let invalid = |m: String| MixError::Invalid(format!("layer {}: {m}", layer.label()));
    let plan = layer.plan(recipe.seed).map_err(invalid)?;
    let path = sources.locate(&layer.role, &layer.source)?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let source = &layer.source;
    let audio = sl_dsp::decode_region(&path, source.start_frame, source.end_frame).map_err(|e| match e {
        sl_dsp::DspError::InvalidRange(_) => {
            invalid(format!("source frames {}..{} are outside {name}", source.start_frame, source.end_frame))
        }
        other => MixError::SourceUnreadable { role: layer.role.clone(), file: name.clone(), reason: other.to_string() },
    })?;
    if audio.sample_rate != source.sample_rate {
        return Err(invalid(format!(
            "{name} is at {} Hz, the recipe counts its frames at {} Hz",
            audio.sample_rate, source.sample_rate
        )));
    }
    let samples = process_layer(layer, &plan, audio).map_err(invalid)?;
    if (samples.len() / MIX_CHANNELS) as u64 != plan.frames {
        return Err(invalid(format!(
            "rendered {} frames where {} were planned",
            samples.len() / MIX_CHANNELS,
            plan.frames
        )));
    }

    let key = stem_key(recipe, layer);
    let levels = sl_dsp::measure(&samples, MIX_CHANNELS, MIX_RATE);
    let info = StemInfo {
        key: key.clone(),
        role: layer.role.clone(),
        variant: layer.variant,
        renderer_version: RENDERER_VERSION,
        sample_rate: MIX_RATE,
        channels: MIX_CHANNELS as u16,
        frames: plan.frames,
        pcm_blake3: pcm_digest(&samples),
        rms_db: levels.rms_db,
        sample_peak_db: levels.sample_peak_db,
        true_peak_db: levels.true_peak_db,
        lufs_i: levels.lufs_i,
    };
    let file = stem_file(layer, &key);
    write_float_wav(store, &file, &samples)?;
    let mut text = serde_json::to_string_pretty(&info)?;
    text.push('\n');
    write_atomic(&store.path(&file).with_extension("json"), text.as_bytes())?;
    Ok((info, samples))
}

fn write_float_wav(store: &Store, file: &str, samples: &[f32]) -> Result<()> {
    let spec = WavSpec { sample_rate: MIX_RATE, channels: MIX_CHANNELS as u16, format: SampleFormat::Float32 };
    Ok(write_atomic(&store.path(file), &wav_bytes(spec, samples, &[]))?)
}

/// BLAKE3 of samples as little-endian 32-bit floats.
pub fn pcm_digest(samples: &[f32]) -> String {
    let mut hasher = blake3::Hasher::new();
    let mut block = Vec::with_capacity(1 << 16);
    for chunk in samples.chunks(1 << 14) {
        block.clear();
        for s in chunk {
            block.extend_from_slice(&s.to_le_bytes());
        }
        hasher.update(&block);
    }
    hasher.finalize().to_hex().to_string()
}

fn db_to_amp(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

/// Stems laid at their offsets and added, in layer order.
fn sum_stems(stems: &[(u64, Vec<f32>)]) -> Vec<f32> {
    let frames =
        stems.iter().map(|(offset, s)| *offset as usize + s.len() / MIX_CHANNELS).max().unwrap_or(0);
    let mut sum = vec![0.0f32; frames * MIX_CHANNELS];
    for (offset, samples) in stems {
        let at = *offset as usize * MIX_CHANNELS;
        for (out, s) in sum[at..at + samples.len()].iter_mut().zip(samples) {
            *out += s;
        }
    }
    sum
}

/// The fixed processing order of a layer, from decoded source to stem.
fn process_layer(layer: &Layer, plan: &Plan, audio: sl_dsp::AudioBuffer) -> std::result::Result<Vec<f32>, String> {
    // Source to stereo.
    let mut x = match audio.channels {
        1 => audio.samples.iter().flat_map(|s| [*s, *s]).collect(),
        2 => audio.samples,
        n => return Err(format!("the source has {n} channels; mono and stereo are supported")),
    };
    let op = |name: &str| layer.process.iter().find(|o| o.name() == name);

    if op("reverse").is_some() {
        let frames = x.len() / MIX_CHANNELS;
        for i in 0..frames / 2 {
            let j = frames - 1 - i;
            x.swap(i * 2, j * 2);
            x.swap(i * 2 + 1, j * 2 + 1);
        }
    }

    // The one resampling pass: rate conversion, varispeed and pitch variation.
    let mut x = sl_dsp::resample_interleaved(&x, MIX_CHANNELS, plan.resample_from, MIX_RATE);

    let (head, tail) = (layer.trim.start_frames as usize * MIX_CHANNELS, layer.trim.end_frames as usize * MIX_CHANNELS);
    if head + tail >= x.len() {
        return Err("trim removes the whole render".into());
    }
    x.truncate(x.len() - tail);
    x.drain(..head);
    let frames = x.len() / MIX_CHANNELS;

    for step in &layer.process {
        let filter = match step {
            Op::Highpass { hz } => Some(Biquad::highpass(*hz)),
            Op::Lowpass { hz } => Some(Biquad::lowpass(*hz)),
            Op::LowShelf { hz, gain_db } => Some(Biquad::low_shelf(*hz, *gain_db)),
            Op::HighShelf { hz, gain_db } => Some(Biquad::high_shelf(*hz, *gain_db)),
            _ => None,
        };
        if let Some(filter) = filter {
            filter.run(&mut x);
        }
    }

    if let Some(Op::Automation { points }) = op("automation") {
        let mut segment = 0;
        for frame in 0..frames {
            while segment + 1 < points.len() && points[segment + 1].frame <= frame as u64 {
                segment += 1;
            }
            let here = points[segment];
            let db = match points.get(segment + 1) {
                _ if (frame as u64) <= here.frame => here.db,
                Some(next) => {
                    let t = (frame as u64 - here.frame) as f64 / (next.frame - here.frame) as f64;
                    here.db + (next.db - here.db) * t
                }
                None => here.db,
            };
            let gain = db_to_amp(db) as f32;
            x[frame * 2] *= gain;
            x[frame * 2 + 1] *= gain;
        }
    }

    let gain = db_to_amp(layer.gain_db + plan.vary_gain_db) as f32;
    if gain != 1.0 {
        x.iter_mut().for_each(|s| *s *= gain);
    }

    apply_fade(&mut x, layer.fade_in.frames as usize, layer.fade_in.shape, false);
    apply_fade(&mut x, layer.fade_out.frames as usize, layer.fade_out.shape, true);
    Ok(x)
}

/// Fade the first `n` frames in, or the last `n` frames out.
fn apply_fade(x: &mut [f32], n: usize, shape: FadeShape, out: bool) {
    let frames = x.len() / MIX_CHANNELS;
    for i in 0..n.min(frames) {
        let gain = shape.gain(i as f64 / n as f64) as f32;
        let frame = if out { frames - 1 - i } else { i };
        x[frame * 2] *= gain;
        x[frame * 2 + 1] *= gain;
    }
}

/// A second-order filter section at the mix rate, after the Audio EQ
/// Cookbook. State is kept in 64-bit floats; samples stay 32-bit.
struct Biquad {
    b: [f64; 3],
    a: [f64; 2],
}

impl Biquad {
    fn new(b: [f64; 3], a: [f64; 3]) -> Biquad {
        Biquad { b: [b[0] / a[0], b[1] / a[0], b[2] / a[0]], a: [a[1] / a[0], a[2] / a[0]] }
    }

    /// `(cos ω, sin ω)` of a corner frequency.
    fn corner(hz: f64) -> (f64, f64) {
        let w = 2.0 * std::f64::consts::PI * hz / MIX_RATE as f64;
        (w.cos(), w.sin())
    }

    fn lowpass(hz: f64) -> Biquad {
        let (cos, sin) = Biquad::corner(hz);
        let alpha = sin / std::f64::consts::SQRT_2;
        Biquad::new([(1.0 - cos) / 2.0, 1.0 - cos, (1.0 - cos) / 2.0], [1.0 + alpha, -2.0 * cos, 1.0 - alpha])
    }

    fn highpass(hz: f64) -> Biquad {
        let (cos, sin) = Biquad::corner(hz);
        let alpha = sin / std::f64::consts::SQRT_2;
        Biquad::new([(1.0 + cos) / 2.0, -(1.0 + cos), (1.0 + cos) / 2.0], [1.0 + alpha, -2.0 * cos, 1.0 - alpha])
    }

    fn low_shelf(hz: f64, gain_db: f64) -> Biquad {
        let (cos, sin) = Biquad::corner(hz);
        let a = 10f64.powf(gain_db / 40.0);
        let beta = 2.0 * a.sqrt() * sin / std::f64::consts::SQRT_2;
        Biquad::new(
            [
                a * ((a + 1.0) - (a - 1.0) * cos + beta),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
                a * ((a + 1.0) - (a - 1.0) * cos - beta),
            ],
            [(a + 1.0) + (a - 1.0) * cos + beta, -2.0 * ((a - 1.0) + (a + 1.0) * cos), (a + 1.0) + (a - 1.0) * cos - beta],
        )
    }

    fn high_shelf(hz: f64, gain_db: f64) -> Biquad {
        let (cos, sin) = Biquad::corner(hz);
        let a = 10f64.powf(gain_db / 40.0);
        let beta = 2.0 * a.sqrt() * sin / std::f64::consts::SQRT_2;
        Biquad::new(
            [
                a * ((a + 1.0) + (a - 1.0) * cos + beta),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
                a * ((a + 1.0) + (a - 1.0) * cos - beta),
            ],
            [(a + 1.0) - (a - 1.0) * cos + beta, 2.0 * ((a - 1.0) - (a + 1.0) * cos), (a + 1.0) - (a - 1.0) * cos - beta],
        )
    }

    /// Filter interleaved stereo in place, each channel from rest.
    fn run(&self, x: &mut [f32]) {
        for channel in 0..MIX_CHANNELS {
            let (mut z1, mut z2) = (0.0f64, 0.0f64);
            for s in x.iter_mut().skip(channel).step_by(MIX_CHANNELS) {
                let input = *s as f64;
                let output = self.b[0] * input + z1;
                z1 = self.b[1] * input - self.a[0] * output + z2;
                z2 = self.b[2] * input - self.a[1] * output;
                *s = output as f32;
            }
        }
    }
}

/// Apply the player's loop crossfade in place: for `i` in `0..n`,
/// `s[end - n + i] = s[end - n + i]·cos(π/2·i/n) + s[start - n + i]·sin(π/2·i/n)`.
/// Points that do not fit the samples leave them unchanged.
pub fn apply_loop_crossfade(samples: &mut [f32], channels: usize, points: &LoopPoints) {
    let frames = (samples.len() / channels.max(1)) as u64;
    if channels == 0 || points.validate(frames).is_err() {
        return;
    }
    let (n, start, end) = (points.crossfade_frames as usize, points.start as usize, points.end as usize);
    for i in 0..n {
        let t = std::f64::consts::FRAC_PI_2 * i as f64 / n as f64;
        let (fade_out, fade_in) = (t.cos(), t.sin());
        for c in 0..channels {
            let (tail, lead) = ((end - n + i) * channels + c, (start - n + i) * channels + c);
            samples[tail] = (samples[tail] as f64 * fade_out + samples[lead] as f64 * fade_in) as f32;
        }
    }
}

/// Predict the seam of a loop by applying the player's crossfade to a copy
/// and scoring the loop body as it plays end to start.
pub fn predict_seam(samples: &[f32], channels: usize, sample_rate: u32, points: &LoopPoints) -> SeamReport {
    let mut report =
        SeamReport { quality: None, hard_wrap_quality: None, wrap_step: 0.0, typical_step: 0.0, crossfade_level_db: None };
    let frames = (samples.len() / channels.max(1)) as u64;
    if channels == 0 || points.validate(frames).is_err() {
        return report;
    }
    let (n, start, end) = (points.crossfade_frames as usize, points.start as usize, points.end as usize);
    report.hard_wrap_quality = sl_dsp::loop_seam(&samples[start * channels..end * channels], channels, sample_rate);

    // Work on the lead-in and the body alone.
    let mut played = samples[(start - n) * channels..end * channels].to_vec();
    let local = LoopPoints { start: n as u64, end: (end - start + n) as u64, crossfade_frames: n as u64 };
    apply_loop_crossfade(&mut played, channels, &local);
    let body = &played[n * channels..];
    let len = end - start;
    report.quality = sl_dsp::loop_seam(body, channels, sample_rate);

    let at = |frame: usize, c: usize| body[frame * channels + c] as f64;
    let window = (len / 4).clamp(1, 256);
    let (mut sum, mut count) = (0.0f64, 0usize);
    for c in 0..channels {
        report.wrap_step = report.wrap_step.max((at(0, c) - at(len - 1, c)).abs());
        for i in 1..window {
            let (head, tail) = (at(i, c) - at(i - 1, c), at(len - i, c) - at(len - i - 1, c));
            sum += head * head + tail * tail;
            count += 2;
        }
    }
    if count > 0 {
        report.typical_step = (sum / count as f64).sqrt();
    }
    if n > 0 {
        let mean_square = |x: &[f32]| x.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / x.len() as f64;
        let (faded, whole) = (mean_square(&body[(len - n) * channels..]), mean_square(body));
        if faded > 1e-18 && whole > 1e-18 {
            report.crossfade_level_db = Some(10.0 * (faded / whole).log10());
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(hz: f64, frames: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|i| {
                let v = (0.5 * (2.0 * std::f64::consts::PI * hz * i as f64 / MIX_RATE as f64).sin()) as f32;
                [v, v]
            })
            .collect()
    }

    /// Level of a filtered tone against the tone, in decibels, once settled.
    fn response(filter: &Biquad, hz: f64) -> f64 {
        let dry = tone(hz, 48_000);
        let mut wet = dry.clone();
        filter.run(&mut wet);
        let power = |x: &[f32]| x[24_000..].iter().map(|v| (*v as f64).powi(2)).sum::<f64>();
        10.0 * (power(&wet) / power(&dry)).log10()
    }

    #[test]
    fn filters_have_the_expected_response() {
        assert!((response(&Biquad::highpass(1_000.0), 1_000.0) + 3.0).abs() < 0.1);
        assert!(response(&Biquad::highpass(1_000.0), 100.0) < -38.0);
        assert!(response(&Biquad::highpass(1_000.0), 10_000.0).abs() < 0.1);
        assert!((response(&Biquad::lowpass(1_000.0), 1_000.0) + 3.0).abs() < 0.1);
        assert!(response(&Biquad::lowpass(1_000.0), 10_000.0) < -38.0);
        assert!(response(&Biquad::lowpass(1_000.0), 100.0).abs() < 0.1);
        assert!((response(&Biquad::low_shelf(500.0, 6.0), 40.0) - 6.0).abs() < 0.2);
        assert!(response(&Biquad::low_shelf(500.0, 6.0), 8_000.0).abs() < 0.2);
        assert!((response(&Biquad::high_shelf(4_000.0, -6.0), 16_000.0) + 6.0).abs() < 0.3);
        assert!(response(&Biquad::high_shelf(4_000.0, -6.0), 200.0).abs() < 0.2);
    }

    #[test]
    fn fades_start_silent_and_reach_full_level() {
        let mut x = vec![1.0f32; 200];
        apply_fade(&mut x, 10, FadeShape::Linear, false);
        apply_fade(&mut x, 10, FadeShape::EqualPower, true);
        assert_eq!(x[0], 0.0);
        assert!((x[2 * 5] - 0.5).abs() < 1e-6);
        assert_eq!(x[2 * 10], 1.0);
        assert_eq!(x[199], 0.0);
        assert!((x[2 * 94] - (std::f64::consts::FRAC_PI_4).sin() as f32).abs() < 1e-6);
        assert_eq!(x[2 * 89], 1.0);
    }

    #[test]
    fn the_crossfade_follows_the_players_formula() {
        // Two channels of a ramp, so every frame is identifiable.
        let mut x: Vec<f32> = (0..100).flat_map(|i| [i as f32, -(i as f32)]).collect();
        let before = x.clone();
        let points = LoopPoints { start: 20, end: 90, crossfade_frames: 10 };
        apply_loop_crossfade(&mut x, 2, &points);
        for i in 0..10usize {
            let t = std::f64::consts::FRAC_PI_2 * i as f64 / 10.0;
            let expected = (80 + i) as f64 * t.cos() + (10 + i) as f64 * t.sin();
            assert!((x[(80 + i) * 2] as f64 - expected).abs() < 1e-4);
            assert!((x[(80 + i) * 2 + 1] as f64 + expected).abs() < 1e-4);
        }
        assert_eq!(x[..80 * 2], before[..80 * 2]);
        assert_eq!(x[90 * 2..], before[90 * 2..]);
        // Points that do not fit are ignored.
        let mut y = before.clone();
        apply_loop_crossfade(&mut y, 2, &LoopPoints { start: 5, end: 90, crossfade_frames: 10 });
        assert_eq!(y, before);
    }

    #[test]
    fn a_crossfade_into_the_lead_in_closes_the_wrap() {
        // A slow tone that does not fit the loop length: a hard wrap jumps.
        let x = tone(37.0, 48_000);
        let hard = predict_seam(&x, 2, MIX_RATE, &LoopPoints { start: 4_800, end: 40_000, crossfade_frames: 0 });
        let faded = predict_seam(&x, 2, MIX_RATE, &LoopPoints { start: 4_800, end: 40_000, crossfade_frames: 4_800 });
        assert!(hard.wrap_step > 20.0 * hard.typical_step, "{hard:?}");
        assert!(faded.wrap_step < 2.0 * faded.typical_step, "{faded:?}");
        assert_eq!(hard.quality, hard.hard_wrap_quality);
        assert!(faded.quality.unwrap() > faded.hard_wrap_quality.unwrap(), "{faded:?}");
        assert!(hard.crossfade_level_db.is_none() && faded.crossfade_level_db.is_some());
    }
}
