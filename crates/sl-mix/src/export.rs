//! The exporter: encode printed stems into a consumer folder and write the
//! runtime manifest the consumer plays from.
//!
//! An export is built and checked inside the store, under
//! `exports/<recipe id>/`, before the consumer folder is touched. Activation
//! then copies the files in under their revision names and replaces
//! `manifest.json` last, by rename, so the consumer folder always holds one
//! complete export. Reverting is activating an earlier export again.

use crate::recipe::{Layer, LayerKind, LayerRef, LoopPoints, Recipe};
use crate::render::{apply_loop_crossfade, predict_seam, read_stem, stem_file, SeamReport};
use crate::{write_atomic, MixError, Result, Store, MIX_CHANNELS, MIX_RATE};
use serde::{Deserialize, Serialize};
use sl_dsp::wav::{wav_bytes, SampleFormat, WavSpec};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

pub const MANIFEST_SCHEMA: &str = "sound-library.manifest/1";
pub const MANIFEST_FILE: &str = "manifest.json";
/// The consumer's limit on decoded audio: the sum of `frames·channels·4`
/// must stay under this.
pub const MEMORY_BUDGET_BYTES: u64 = 24 * 1024 * 1024;
/// With `gain_db` applied, a loop sits at this RMS level.
pub const LOOP_RMS_DBFS: f64 = -18.0;
/// With `gain_db` applied, a oneshot peaks at this level.
pub const ONESHOT_PEAK_DBFS: f64 = -12.0;
/// Default post-splice, post-gain peak ceiling enforced during export QA.
pub const DEFAULT_PEAK_CEILING_DBFS: f64 = -1.0;

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    /// AAC in MPEG-4, encoded by FFmpeg's own AAC encoder.
    #[default]
    M4a,
    /// Opus in WebM, encoded via libopus at 48 kHz (128k stereo / 80k mono).
    WebmOpus,
    /// 24-bit PCM.
    Wav,
}

impl Format {
    pub fn extension(&self) -> &'static str {
        match self {
            Format::M4a => "m4a",
            Format::WebmOpus => "webm",
            Format::Wav => "wav",
        }
    }
}

/// One file of the manifest. Positions are frames of the decoded file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Asset {
    pub role: String,
    pub kind: LayerKind,
    pub file: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub frames: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_start: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_end: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crossfade_frames: Option<u64>,
    pub start_offset: u64,
    pub gain_db: f64,
    pub variant: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub optional: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub baked_loop: bool,
}

/// Machine-readable structural diff between two manifests.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestDiff {
    #[serde(default)]
    pub added_roles: Vec<String>,
    #[serde(default)]
    pub dropped_roles: Vec<String>,
    #[serde(default)]
    pub changed_assets: Vec<String>,
    #[serde(default)]
    pub reordered_variants: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: String,
    pub revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_from_parent: Option<ManifestDiff>,
    pub assets: Vec<Asset>,
}

impl Manifest {
    /// Decoded size the consumer will hold, in bytes.
    pub fn decoded_bytes(&self) -> u64 {
        self.assets
            .iter()
            .fold(0u64, |acc, a| acc.saturating_add(a.frames.saturating_mul(a.channels as u64).saturating_mul(4)))
    }

    /// Compute the machine-readable diff from `prev` to `next`.
    pub fn diff(prev: &Manifest, next: &Manifest) -> ManifestDiff {
        let prev_roles: BTreeSet<&str> = prev.assets.iter().map(|a| a.role.as_str()).collect();
        let next_roles: BTreeSet<&str> = next.assets.iter().map(|a| a.role.as_str()).collect();

        let added_roles: Vec<String> = next_roles.difference(&prev_roles).map(|r| (*r).to_string()).collect();
        let dropped_roles: Vec<String> = prev_roles.difference(&next_roles).map(|r| (*r).to_string()).collect();

        let mut changed_assets = Vec::new();
        let mut reordered_variants = Vec::new();

        for role in prev_roles.intersection(&next_roles) {
            let prev_list: Vec<&Asset> = prev.assets.iter().filter(|a| a.role == *role).collect();
            let next_list: Vec<&Asset> = next.assets.iter().filter(|a| a.role == *role).collect();
            let prev_map: BTreeMap<u32, &Asset> = prev_list.iter().map(|a| (a.variant, *a)).collect();
            let next_map: BTreeMap<u32, &Asset> = next_list.iter().map(|a| (a.variant, *a)).collect();

            let all_variants: BTreeSet<u32> = prev_map.keys().chain(next_map.keys()).copied().collect();
            for variant in all_variants {
                let label = if variant == 0 { (*role).to_string() } else { format!("{role}:{variant}") };
                match (prev_map.get(&variant), next_map.get(&variant)) {
                    (Some(a), Some(b)) => {
                        if !assets_semantically_equal(a, b) {
                            changed_assets.push(label);
                        }
                    }
                    _ => changed_assets.push(label),
                }
            }

            let prev_common_order: Vec<u32> =
                prev_list.iter().map(|a| a.variant).filter(|v| next_map.contains_key(v)).collect();
            let next_common_order: Vec<u32> =
                next_list.iter().map(|a| a.variant).filter(|v| prev_map.contains_key(v)).collect();
            let order_changed = prev_common_order != next_common_order;

            let intents_reordered = {
                let prev_intents: Vec<Option<&str>> = prev_map.values().map(|a| a.intent.as_deref()).collect();
                let next_intents: Vec<Option<&str>> = next_map.values().map(|a| a.intent.as_deref()).collect();
                if prev_intents.len() >= 2
                    && prev_intents.len() == next_intents.len()
                    && prev_intents.iter().any(Option::is_some)
                    && prev_intents != next_intents
                {
                    let mut p_sorted = prev_intents;
                    let mut n_sorted = next_intents;
                    p_sorted.sort();
                    n_sorted.sort();
                    p_sorted == n_sorted
                } else {
                    false
                }
            };

            if order_changed || intents_reordered {
                reordered_variants.push((*role).to_string());
            }
        }

        changed_assets.sort();
        changed_assets.dedup();
        reordered_variants.sort();
        reordered_variants.dedup();

        ManifestDiff { added_roles, dropped_roles, changed_assets, reordered_variants }
    }

    /// Check every bound the consumer enforces.
    pub fn validate(&self) -> std::result::Result<(), String> {
        if self.schema != MANIFEST_SCHEMA {
            return Err(format!("schema must be {MANIFEST_SCHEMA}"));
        }
        if self.revision.trim().is_empty() || self.revision.contains('/') || self.revision.contains('\\') {
            return Err("revision must be a non-empty identifier without path separators".into());
        }
        if let Some(ref parent) = self.parent_revision {
            if parent.trim().is_empty() || parent.contains('/') || parent.contains('\\') {
                return Err("parent_revision must be a non-empty identifier without path separators".into());
            }
        }
        let mut seen_keys = BTreeSet::new();
        let mut seen_files = BTreeSet::new();
        for asset in &self.assets {
            let role_ok = !asset.role.is_empty()
                && asset.role.len() <= 48
                && asset.role.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            if !role_ok {
                return Err(format!("asset role {:?} is invalid", asset.role));
            }
            if !seen_keys.insert((asset.role.as_str(), asset.variant)) {
                return Err(format!("asset {}:{} appears more than once", asset.role, asset.variant));
            }
            let file_ok = !asset.file.is_empty()
                && !asset.file.starts_with('.')
                && !asset.file.contains("..")
                && asset.file.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                && (asset.file.ends_with(".m4a") || asset.file.ends_with(".webm") || asset.file.ends_with(".wav"));
            if !file_ok {
                return Err(format!(
                    "asset file {:?} must be a bare .m4a, .webm or .wav name using letters, digits, '.', '_' or '-'",
                    asset.file
                ));
            }
            if !seen_files.insert(asset.file.as_str()) {
                return Err(format!("asset file {:?} appears more than once", asset.file));
            }
            if let Some(ref intent) = asset.intent {
                if intent.trim().is_empty() || intent.contains('/') || intent.contains('\\') {
                    return Err(format!("asset {}: intent {:?} is invalid", asset.file, intent));
                }
            }
            if asset.sample_rate == 0 {
                return Err(format!("asset {}: sample_rate must be above 0", asset.file));
            }
            if !matches!(asset.channels, 1 | 2) {
                return Err(format!("asset {}: channels must be 1 or 2", asset.file));
            }
            if asset.frames == 0 {
                return Err(format!("asset {}: frames must be above 0", asset.file));
            }
            if asset.start_offset >= asset.frames {
                return Err(format!(
                    "asset {}: start_offset {} must be below frames {}",
                    asset.file, asset.start_offset, asset.frames
                ));
            }
            if !asset.gain_db.is_finite() {
                return Err(format!("asset {}: gain_db must be finite", asset.file));
            }
            match asset.kind {
                LayerKind::Loop => {
                    let (Some(start), Some(end), Some(fade)) =
                        (asset.loop_start, asset.loop_end, asset.crossfade_frames)
                    else {
                        return Err(format!(
                            "loop asset {} must specify loop_start, loop_end and crossfade_frames",
                            asset.file
                        ));
                    };
                    if fade > start {
                        return Err(format!(
                            "loop asset {}: crossfade_frames {fade} exceeds loop_start {start}",
                            asset.file
                        ));
                    }
                    if start >= end {
                        return Err(format!(
                            "loop asset {}: loop_start {start} must be below loop_end {end}",
                            asset.file
                        ));
                    }
                    if end > asset.frames {
                        return Err(format!(
                            "loop asset {}: loop_end {end} exceeds frames {}",
                            asset.file, asset.frames
                        ));
                    }
                    if fade > end - start {
                        return Err(format!(
                            "loop asset {}: crossfade_frames {fade} exceeds loop length {}",
                            asset.file,
                            end - start
                        ));
                    }
                    if asset.start_offset >= end {
                        return Err(format!(
                            "loop asset {}: start_offset {} must be below loop_end {end}",
                            asset.file, asset.start_offset
                        ));
                    }
                }
                LayerKind::Oneshot => {
                    if asset.loop_start.is_some()
                        || asset.loop_end.is_some()
                        || asset.crossfade_frames.is_some()
                    {
                        return Err(format!(
                            "oneshot asset {} must omit loop_start, loop_end and crossfade_frames",
                            asset.file
                        ));
                    }
                }
            }
        }
        let bytes = self.decoded_bytes();
        if bytes >= MEMORY_BUDGET_BYTES {
            return Err(format!(
                "decoded audio needs {bytes} bytes, over the {MEMORY_BUDGET_BYTES} byte budget"
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct ExportOptions {
    pub format: Format,
    /// Layers to export. Empty selects every layer.
    pub layers: Vec<LayerRef>,
    /// Fold the crossfade into each loop and export the loop body alone, for
    /// a player that repeats a whole file. Off for the manifest's own player,
    /// which applies the crossfade itself.
    pub bake_loops: bool,
    /// `gain_db` to write for the named layers in place of the computed trim.
    pub gain_db: Vec<(LayerRef, f64)>,
    /// Hard post-splice, post-gain peak ceiling enforced during export QA (dBFS).
    pub peak_ceiling_dbfs: f64,
    /// Allow export to proceed even if an asset exceeds `peak_ceiling_dbfs`.
    /// Dynamics are never silently limited.
    pub allow_clip: bool,
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

impl Default for ExportOptions {
    fn default() -> Self {
        ExportOptions {
            format: Format::M4a,
            layers: Vec::new(),
            bake_loops: false,
            gain_db: Vec::new(),
            peak_ceiling_dbfs: DEFAULT_PEAK_CEILING_DBFS,
            allow_clip: false,
            ffmpeg: PathBuf::from("ffmpeg"),
            ffprobe: PathBuf::from("ffprobe"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LevelReport {
    /// `loop_rms` over the loop body or `oneshot_peak` over the file.
    pub basis: String,
    /// Level of the decoded file, dBFS. `None` for silence.
    pub measured_db: Option<f64>,
    pub target_db: f64,
    /// True when `gain_db` was given instead of computed.
    pub overridden: bool,
}

/// Post-decode, post-splice, post-gain QA report for a single delivery asset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssetQa {
    pub file: String,
    pub role: String,
    pub variant: u32,
    pub source_frames: u64,
    pub decoded_frames: u64,
    pub frame_delta: i64,
    pub decoded_sample_rate: u32,
    pub decoded_channels: u16,
    pub pre_splice_peak_dbfs: Option<f64>,
    pub post_splice_peak_dbfs: Option<f64>,
    pub true_peak_dbfs: Option<f64>,
    pub rms_dbfs: Option<f64>,
    pub lufs_i: Option<f64>,
    pub max_100ms_dbfs: Option<f64>,
    pub max_100ms_at_s: Option<f64>,
    pub mono_compat: Option<f64>,
    pub baked_loop: bool,
    pub loop_legal: bool,
    pub warnings: Vec<String>,
    pub passed: bool,
}

/// Recommended export rate or channel optimization hint for one asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleHint {
    pub role: String,
    pub variant: u32,
    pub file: String,
    pub message: String,
}

/// Full Web Audio validation report for an export folder.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ValidationReport {
    pub revision: String,
    pub schema: String,
    pub peak_ceiling_dbfs: f64,
    pub manifest_valid: bool,
    pub retained_pcm_bytes: u64,
    pub peak_decode_scratch_bytes: u64,
    pub memory_budget_bytes: u64,
    pub over_budget: bool,
    pub assets: Vec<AssetQa>,
    pub hints: Vec<RoleHint>,
    pub errors: Vec<String>,
    pub passed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AssetReport {
    #[serde(flatten)]
    pub asset: Asset,
    /// Size of the exported file.
    pub bytes: u64,
    /// Frames handed to the encoder.
    pub encoded_from_frames: u64,
    /// Frames the decoded file starts later than the audio handed to the
    /// encoder. Loop points are moved by this.
    pub lag_frames: i64,
    pub level: LevelReport,
    /// Seam of the decoded file, for loops.
    pub seam: Option<SeamReport>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ActivateReport {
    pub revision: String,
    /// Revision of the manifest that was replaced.
    pub previous_revision: Option<String>,
    /// Every file now in use, the manifest included.
    pub files: Vec<String>,
    /// Files of the replaced export that were removed.
    pub pruned: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExportReport {
    pub revision: String,
    pub format: Format,
    pub baked_loops: bool,
    pub manifest: String,
    /// The checked copy of this export, relative to the store.
    pub snapshot: String,
    pub assets: Vec<AssetReport>,
    pub qa: Vec<AssetQa>,
    pub decoded_bytes: u64,
    pub memory_budget_bytes: u64,
    pub activation: ActivateReport,
}

/// Encode the selected layers of a rendered recipe and activate the result
/// in `export_dir`.
pub fn export(store: &Store, recipe: &Recipe, export_dir: &Path, opts: &ExportOptions) -> Result<ExportReport> {
    recipe.validate()?;
    if !opts.peak_ceiling_dbfs.is_finite() {
        return Err(MixError::Invalid("peak_ceiling_dbfs must be finite".into()));
    }
    let selected = recipe.select(&opts.layers)?;

    for (layer_ref, db) in &opts.gain_db {
        if !db.is_finite() {
            return Err(MixError::Invalid(format!("gain_db override for {layer_ref} must be finite")));
        }
        if !recipe.layers.iter().any(|l| layer_ref.matches(l)) {
            return Err(MixError::Invalid(format!("recipe {} has no layer {layer_ref}", recipe.id)));
        }
    }

    if opts.format == Format::WebmOpus {
        check_libopus_support(&opts.ffmpeg)?;
    }

    struct PreparedLayer<'a> {
        layer: &'a Layer,
        stem_path: PathBuf,
        input_samples: Vec<f32>,
        input_frames: u64,
        target_sample_rate: u32,
        target_channels: u16,
        needs_temp_wav: bool,
        loop_points: Option<LoopPoints>,
        gain_override: Option<f64>,
    }

    let mut prepared = Vec::with_capacity(selected.len());
    let mut estimated_bytes = 0u64;
    for layer in selected {
        let target_channels = layer.export_channels.unwrap_or(MIX_CHANNELS as u16);
        if !matches!(target_channels, 1 | 2) {
            return Err(MixError::Invalid(format!(
                "layer {}: export_channels must be 1 or 2, got {target_channels}",
                layer.label()
            )));
        }
        let target_sample_rate = match (opts.format, layer.export_sample_rate) {
            (Format::WebmOpus, Some(sr)) if sr != MIX_RATE => {
                return Err(MixError::Export(format!(
                    "layer {}: webm_opus requires 48000 Hz output (got export_sample_rate {sr}); \
                     Opus always decodes at 48 kHz in Web Audio",
                    layer.label()
                )));
            }
            (Format::WebmOpus, _) => MIX_RATE,
            (_, Some(sr)) => sr,
            (_, None) => MIX_RATE,
        };

        let (info, mut samples) = read_stem(store, recipe, layer)?;
        let stem_path = store.path(&stem_file(layer, &info.key));
        let (mut input_samples, mut input_frames, mut needs_temp_wav, mut loop_points) =
            match (layer.kind, layer.loop_points) {
                (LayerKind::Loop, Some(points)) => {
                    points
                        .validate(info.frames)
                        .map_err(|m| MixError::Invalid(format!("layer {}: {m}", layer.label())))?;
                    if opts.bake_loops {
                        apply_loop_crossfade(&mut samples, MIX_CHANNELS, &points);
                        let start = points.start as usize * MIX_CHANNELS;
                        let end = points.end as usize * MIX_CHANNELS;
                        let body = samples[start..end].to_vec();
                        let body_frames = points.end - points.start;
                        (
                            body,
                            body_frames,
                            true,
                            Some(LoopPoints { start: 0, end: body_frames, crossfade_frames: 0 }),
                        )
                    } else {
                        (samples, info.frames, false, Some(points))
                    }
                }
                (LayerKind::Loop, None) => {
                    return Err(MixError::Invalid(format!("layer {}: a loop needs loop points", layer.label())));
                }
                (LayerKind::Oneshot, _) => (samples, info.frames, false, None),
            };

        if target_channels == 1 {
            input_samples = sl_dsp::to_mono(&input_samples, MIX_CHANNELS);
            needs_temp_wav = true;
        }
        if target_sample_rate != MIX_RATE {
            input_samples = sl_dsp::resample_interleaved(
                &input_samples,
                target_channels as usize,
                MIX_RATE,
                target_sample_rate,
            );
            input_frames = (input_samples.len() / target_channels as usize) as u64;
            needs_temp_wav = true;
            if let Some(points) = loop_points {
                let scaled = scale_loop_points(points, MIX_RATE, target_sample_rate, input_frames, opts.bake_loops)
                    .map_err(|m| {
                        MixError::Export(format!(
                            "layer {}: cannot scale loop points to {target_sample_rate} Hz: {m}",
                            layer.label()
                        ))
                    })?;
                loop_points = Some(scaled);
            }
        }

        estimated_bytes = estimated_bytes
            .saturating_add(input_frames.saturating_mul(target_channels as u64).saturating_mul(4));
        let gain_override = opts.gain_db.iter().rev().find(|(r, _)| r.matches(layer)).map(|(_, db)| *db);
        prepared.push(PreparedLayer {
            layer,
            stem_path,
            input_samples,
            input_frames,
            target_sample_rate,
            target_channels,
            needs_temp_wav,
            loop_points,
            gain_override,
        });
    }

    if estimated_bytes >= MEMORY_BUDGET_BYTES {
        return Err(MixError::OverBudget { bytes: estimated_bytes, budget: MEMORY_BUDGET_BYTES });
    }

    let exports_root = store.path("exports");
    std::fs::create_dir_all(&exports_root)?;
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging_dir = exports_root.join(format!(".staging-{}-{}-{seq}", recipe.id, std::process::id()));
    std::fs::create_dir_all(&staging_dir)?;
    let mut guard = DirCleanup::new(staging_dir.clone());

    let mut manifest_assets = Vec::with_capacity(prepared.len());
    let mut asset_reports = Vec::with_capacity(prepared.len());
    let mut qa_reports = Vec::with_capacity(prepared.len());

    for item in &prepared {
        let file = asset_filename(item.layer, &recipe.id, opts.format);
        let out_path = staging_dir.join(&file);

        let temp_input = if item.needs_temp_wav {
            let tmp = staging_dir.join(format!(".in-{file}.wav"));
            let spec = WavSpec {
                sample_rate: item.target_sample_rate,
                channels: item.target_channels,
                format: SampleFormat::Float32,
            };
            std::fs::write(&tmp, wav_bytes(spec, &item.input_samples, &[]))?;
            Some(tmp)
        } else {
            None
        };
        let encode_src = temp_input.as_deref().unwrap_or(&item.stem_path);
        let encode_res = encode_audio(
            &opts.ffmpeg,
            encode_src,
            &out_path,
            opts.format,
            item.target_sample_rate,
            item.target_channels,
        );
        if let Some(tmp) = temp_input {
            let _ = std::fs::remove_file(tmp);
        }
        encode_res?;

        let (sample_rate, channels, decoded) = decode_wav_via_ffmpeg(&opts.ffmpeg, &out_path)?;
        if channels != item.target_channels {
            return Err(MixError::Export(format!(
                "{file}: expected {} channels, encoder wrote {channels}",
                item.target_channels
            )));
        }
        if sample_rate != item.target_sample_rate {
            return Err(MixError::Export(format!(
                "{file}: expected {} Hz, encoder wrote {sample_rate} Hz",
                item.target_sample_rate
            )));
        }
        let decoded_frames = (decoded.len() / channels as usize) as u64;
        if decoded_frames == 0 {
            return Err(MixError::Export(format!("{file}: decoded to 0 frames")));
        }

        let lag_frames = detect_lag(&item.input_samples, &decoded, channels as usize);
        let start_offset = lag_frames.max(0) as u64;
        if start_offset >= decoded_frames {
            return Err(MixError::Export(format!(
                "{file}: start_offset {start_offset} exceeds decoded length {decoded_frames}"
            )));
        }

        let adjusted_loop = match item.loop_points {
            Some(points) => {
                let start = points.start as i64 + lag_frames;
                let end = points.end as i64 + lag_frames;
                if start < 0 || end <= start || end as u64 > decoded_frames {
                    return Err(MixError::Export(format!(
                        "{file}: loop points {start}..{end} (lag {lag_frames}) fall outside {decoded_frames} decoded frames"
                    )));
                }
                let adjusted = LoopPoints {
                    start: start as u64,
                    end: end as u64,
                    crossfade_frames: points.crossfade_frames,
                };
                adjusted
                    .validate(decoded_frames)
                    .map_err(|m| MixError::Export(format!("{file}: {m}")))?;
                Some(adjusted)
            }
            None => None,
        };

        let (basis, target_db, measured_db) = match (item.layer.kind, adjusted_loop) {
            (LayerKind::Loop, Some(points)) => {
                let body = &decoded[points.start as usize * channels as usize..points.end as usize * channels as usize];
                let mean_sq = body.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / body.len() as f64;
                ("loop_rms", LOOP_RMS_DBFS, sl_dsp::power_to_db(mean_sq))
            }
            (LayerKind::Oneshot, _) => {
                let slice = &decoded[start_offset as usize * channels as usize..];
                let peak = slice.iter().fold(0.0f64, |m, v| m.max(v.abs() as f64));
                ("oneshot_peak", ONESHOT_PEAK_DBFS, sl_dsp::amp_to_db(peak))
            }
            (LayerKind::Loop, None) => unreachable!("loop layers always have loop points"),
        };

        let (gain_db, overridden) = match item.gain_override {
            Some(db) => (db, true),
            None => {
                let computed = match measured_db {
                    Some(m) => round_db(target_db - m),
                    None => 0.0,
                };
                (computed, false)
            }
        };

        let asset = Asset {
            role: item.layer.role.clone(),
            kind: item.layer.kind,
            file: file.clone(),
            sample_rate,
            channels,
            frames: decoded_frames,
            loop_start: adjusted_loop.map(|p| p.start),
            loop_end: adjusted_loop.map(|p| p.end),
            crossfade_frames: adjusted_loop.map(|p| p.crossfade_frames),
            start_offset,
            gain_db,
            variant: item.layer.variant,
            intent: item.layer.intent.clone(),
            optional: item.layer.optional,
            baked_loop: opts.bake_loops && item.layer.kind == LayerKind::Loop,
        };

        let (qa, _centroid) = evaluate_asset_qa(
            &asset,
            item.input_frames,
            sample_rate,
            channels,
            &decoded,
            opts.peak_ceiling_dbfs,
            false,
        );
        if !opts.allow_clip {
            if let Some(post_peak) = qa.post_splice_peak_dbfs {
                if post_peak > opts.peak_ceiling_dbfs {
                    let suggested_gain_db = round_db(gain_db - (post_peak - opts.peak_ceiling_dbfs) - 0.1);
                    return Err(MixError::PeakCeilingExceeded {
                        file: asset.file.clone(),
                        role: asset.role.clone(),
                        variant: asset.variant,
                        gain_db,
                        post_splice_peak_dbfs: post_peak,
                        ceiling_dbfs: opts.peak_ceiling_dbfs,
                        max_100ms_at_s: qa.max_100ms_at_s.unwrap_or(0.0),
                        suggested_gain_db,
                    });
                }
            }
        }

        let seam = adjusted_loop.map(|points| predict_seam(&decoded, channels as usize, sample_rate, &points));
        let bytes = std::fs::metadata(&out_path)?.len();

        manifest_assets.push(asset.clone());
        asset_reports.push(AssetReport {
            asset,
            bytes,
            encoded_from_frames: item.input_frames,
            lag_frames,
            level: LevelReport { basis: basis.to_string(), measured_db, target_db, overridden },
            seam,
        });
        qa_reports.push(qa);
    }

    let mut manifest = Manifest {
        schema: MANIFEST_SCHEMA.to_string(),
        revision: recipe.id.clone(),
        parent_revision: recipe.parent.clone(),
        diff_from_parent: None,
        assets: manifest_assets,
    };
    if let Some(ref parent_id) = recipe.parent {
        let parent_manifest_path = store.path(&format!("exports/{parent_id}/{MANIFEST_FILE}"));
        if parent_manifest_path.is_file() {
            if let Ok(bytes) = std::fs::read(&parent_manifest_path) {
                if let Ok(parent_manifest) = serde_json::from_slice::<Manifest>(&bytes) {
                    manifest.diff_from_parent = Some(Manifest::diff(&parent_manifest, &manifest));
                }
            }
        }
    }

    let decoded_bytes = manifest.decoded_bytes();
    if decoded_bytes >= MEMORY_BUDGET_BYTES {
        return Err(MixError::OverBudget { bytes: decoded_bytes, budget: MEMORY_BUDGET_BYTES });
    }
    manifest.validate().map_err(MixError::Export)?;

    let mut manifest_text = serde_json::to_string_pretty(&manifest)?;
    manifest_text.push('\n');
    write_atomic(&staging_dir.join(MANIFEST_FILE), manifest_text.as_bytes())?;

    let snapshot_dir = exports_root.join(&recipe.id);
    replace_dir_atomic(&staging_dir, &snapshot_dir)?;
    guard.disarm();

    let activation = activate(store, &recipe.id, export_dir)?;
    Ok(ExportReport {
        revision: recipe.id.clone(),
        format: opts.format,
        baked_loops: opts.bake_loops,
        manifest: MANIFEST_FILE.to_string(),
        snapshot: format!("exports/{}", recipe.id),
        assets: asset_reports,
        qa: qa_reports,
        decoded_bytes,
        memory_budget_bytes: MEMORY_BUDGET_BYTES,
        activation,
    })
}

/// Validate an export folder against the Web Audio preset: schema checks,
/// FFmpeg re-decode of every delivery file, post-splice + post-gain QA,
/// retained PCM and decode scratch memory accounting, and role hints.
pub fn validate_export(export_dir: &Path, peak_ceiling_dbfs: f64) -> Result<ValidationReport> {
    validate_export_with_ffmpeg(export_dir, peak_ceiling_dbfs, Path::new("ffmpeg"))
}

/// Like [`validate_export`], using an explicit `ffmpeg` binary path.
pub fn validate_export_with_ffmpeg(
    export_dir: &Path,
    peak_ceiling_dbfs: f64,
    ffmpeg: &Path,
) -> Result<ValidationReport> {
    if !peak_ceiling_dbfs.is_finite() {
        return Err(MixError::Invalid("peak_ceiling_dbfs must be finite".into()));
    }
    let manifest_path = export_dir.join(MANIFEST_FILE);
    let manifest_bytes = std::fs::read(&manifest_path)
        .map_err(|e| MixError::Export(format!("cannot read {}: {e}", manifest_path.display())))?;
    let manifest: Manifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|e| MixError::Export(format!("invalid {}: {e}", manifest_path.display())))?;

    let mut errors = Vec::new();
    let manifest_valid = match manifest.validate() {
        Ok(()) => true,
        Err(msg) => {
            errors.push(format!("manifest validation failed: {msg}"));
            false
        }
    };
    if !manifest_valid {
        return Ok(ValidationReport {
            revision: manifest.revision,
            schema: manifest.schema,
            peak_ceiling_dbfs,
            manifest_valid: false,
            retained_pcm_bytes: 0,
            peak_decode_scratch_bytes: 0,
            memory_budget_bytes: MEMORY_BUDGET_BYTES,
            over_budget: false,
            assets: Vec::new(),
            hints: Vec::new(),
            errors,
            passed: false,
        });
    }

    let mut assets_qa = Vec::with_capacity(manifest.assets.len());
    let mut hints = Vec::new();
    let mut retained_pcm_bytes = 0u64;
    let mut largest_asset_pcm_bytes = 0u64;

    for asset in &manifest.assets {
        let asset_path = export_dir.join(&asset.file);
        if !asset_path.is_file() {
            let msg = format!("missing delivery file {}", asset.file);
            errors.push(msg.clone());
            assets_qa.push(failed_decode_qa(asset, msg));
            continue;
        }
        match decode_wav_via_ffmpeg(ffmpeg, &asset_path) {
            Ok((sr, ch, decoded)) => {
                let decoded_frames = if ch > 0 { (decoded.len() / ch as usize) as u64 } else { 0 };
                let pcm_bytes = decoded_frames.saturating_mul(ch as u64).saturating_mul(4);
                retained_pcm_bytes = retained_pcm_bytes.saturating_add(pcm_bytes);
                largest_asset_pcm_bytes = largest_asset_pcm_bytes.max(pcm_bytes);

                let (qa, centroid_hz) =
                    evaluate_asset_qa(asset, asset.frames, sr, ch, &decoded, peak_ceiling_dbfs, true);
                if !qa.passed {
                    for w in &qa.warnings {
                        errors.push(format!("{}: {w}", asset.file));
                    }
                    if qa.warnings.is_empty() {
                        errors.push(format!("{}: failed QA", asset.file));
                    }
                }
                hints.extend(role_hints_for_asset(asset, &qa, centroid_hz));
                assets_qa.push(qa);
            }
            Err(e) => {
                let msg = format!("failed to decode {}: {e}", asset.file);
                errors.push(msg.clone());
                assets_qa.push(failed_decode_qa(asset, msg));
            }
        }
    }

    let peak_decode_scratch_bytes = largest_asset_pcm_bytes.saturating_mul(2);
    let over_budget = retained_pcm_bytes >= MEMORY_BUDGET_BYTES;
    if over_budget {
        errors.push(format!(
            "retained float32 PCM is {retained_pcm_bytes} bytes, over the {MEMORY_BUDGET_BYTES} byte budget"
        ));
    }

    let passed = manifest_valid && !over_budget && errors.is_empty() && assets_qa.iter().all(|a| a.passed);

    Ok(ValidationReport {
        revision: manifest.revision,
        schema: manifest.schema,
        peak_ceiling_dbfs,
        manifest_valid,
        retained_pcm_bytes,
        peak_decode_scratch_bytes,
        memory_budget_bytes: MEMORY_BUDGET_BYTES,
        over_budget,
        assets: assets_qa,
        hints,
        errors,
        passed,
    })
}

/// Make an earlier export of this store the active one in `export_dir`.
pub fn activate(store: &Store, revision: &str, export_dir: &Path) -> Result<ActivateReport> {
    let rev_ok = !revision.is_empty() && revision.chars().all(|c| c.is_ascii_hexdigit());
    let snapshot_dir = store.path(&format!("exports/{revision}"));
    let snapshot_manifest = snapshot_dir.join(MANIFEST_FILE);
    if !rev_ok || !snapshot_manifest.is_file() {
        return Err(MixError::Export(format!("no export for revision {revision} in this store")));
    }

    let manifest_bytes = std::fs::read(&snapshot_manifest)?;
    let manifest: Manifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|e| MixError::Export(format!("corrupt snapshot manifest for {revision}: {e}")))?;
    if manifest.revision != revision {
        return Err(MixError::Export(format!(
            "snapshot manifest revision {} does not match {revision}",
            manifest.revision
        )));
    }
    manifest.validate().map_err(MixError::Export)?;

    let mut asset_payloads: Vec<(&str, PathBuf)> = Vec::with_capacity(manifest.assets.len());
    for asset in &manifest.assets {
        let src = snapshot_dir.join(&asset.file);
        if !src.is_file() {
            return Err(MixError::Export(format!("snapshot {revision} is missing {}", asset.file)));
        }
        asset_payloads.push((asset.file.as_str(), src));
    }

    let active_manifest_path = export_dir.join(MANIFEST_FILE);
    let (previous_revision, previous_files) = if active_manifest_path.is_file() {
        let prev_bytes = std::fs::read(&active_manifest_path)?;
        let prev: Manifest = serde_json::from_slice(&prev_bytes)
            .map_err(|e| MixError::Export(format!("existing manifest in export folder is invalid: {e}")))?;
        prev.validate().map_err(|msg| {
            MixError::Export(format!("existing manifest in export folder failed validation: {msg}"))
        })?;
        let files: BTreeSet<String> = prev.assets.into_iter().map(|a| a.file).collect();
        (Some(prev.revision), files)
    } else {
        (None, BTreeSet::new())
    };

    std::fs::create_dir_all(export_dir)?;

    let mut copied_new: Vec<PathBuf> = Vec::new();
    for (file, src) in &asset_payloads {
        let bytes = std::fs::read(src)?;
        let dst = export_dir.join(file);
        if let Err(e) = write_atomic(&dst, &bytes) {
            for p in &copied_new {
                let _ = std::fs::remove_file(p);
            }
            return Err(e.into());
        }
        if !previous_files.contains(*file) {
            copied_new.push(dst);
        }
    }

    if let Err(e) = write_atomic(&active_manifest_path, &manifest_bytes) {
        for p in &copied_new {
            let _ = std::fs::remove_file(p);
        }
        return Err(e.into());
    }

    let new_files: BTreeSet<&str> = manifest.assets.iter().map(|a| a.file.as_str()).collect();
    let mut pruned = Vec::new();
    for old_file in &previous_files {
        if !new_files.contains(old_file.as_str()) {
            let mut comps = Path::new(old_file).components();
            let is_single_normal = matches!(
                (comps.next(), comps.next()),
                (Some(std::path::Component::Normal(_)), None)
            );
            if !is_single_normal {
                return Err(MixError::Export(format!(
                    "refusing to prune non-local filename {old_file:?}"
                )));
            }
            let old_path = export_dir.join(old_file);
            match std::fs::remove_file(&old_path) {
                Ok(()) => pruned.push(old_file.clone()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    pruned.sort();

    let mut files: Vec<String> = manifest.assets.iter().map(|a| a.file.clone()).collect();
    files.push(MANIFEST_FILE.to_string());

    Ok(ActivateReport { revision: manifest.revision, previous_revision, files, pruned })
}

struct DirCleanup(Option<PathBuf>);

impl DirCleanup {
    fn new(path: PathBuf) -> Self {
        DirCleanup(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for DirCleanup {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn asset_filename(layer: &Layer, revision: &str, format: Format) -> String {
    if layer.variant == 0 {
        format!("{}.{}.{}", layer.role, revision, format.extension())
    } else {
        format!("{}-{}.{}.{}", layer.role, layer.variant, revision, format.extension())
    }
}

fn round_db(db: f64) -> f64 {
    let rounded = (db * 1000.0).round() / 1000.0;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn replace_dir_atomic(staging: &Path, target: &Path) -> Result<()> {
    if !target.exists() {
        std::fs::rename(staging, target)?;
        return Ok(());
    }
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let seq = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
    let backup = target.with_file_name(format!(".backup-{name}-{}-{seq}", std::process::id()));
    std::fs::rename(target, &backup)?;
    if let Err(e) = std::fs::rename(staging, target) {
        let _ = std::fs::rename(&backup, target);
        return Err(e.into());
    }
    let _ = std::fs::remove_dir_all(&backup);
    Ok(())
}

fn file_extension(name: &str) -> &str {
    name.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("")
}

fn assets_semantically_equal(a: &Asset, b: &Asset) -> bool {
    a.kind == b.kind
        && file_extension(&a.file) == file_extension(&b.file)
        && a.sample_rate == b.sample_rate
        && a.channels == b.channels
        && a.frames == b.frames
        && a.loop_start == b.loop_start
        && a.loop_end == b.loop_end
        && a.crossfade_frames == b.crossfade_frames
        && a.start_offset == b.start_offset
        && (a.gain_db - b.gain_db).abs() <= 1e-6
        && a.intent == b.intent
        && a.optional == b.optional
        && a.baked_loop == b.baked_loop
}

fn scale_loop_points(
    points: LoopPoints,
    from_rate: u32,
    to_rate: u32,
    target_frames: u64,
    baked: bool,
) -> std::result::Result<LoopPoints, String> {
    if baked {
        return Ok(LoopPoints { start: 0, end: target_frames, crossfade_frames: 0 });
    }
    let scale = |f: u64| -> u64 {
        ((f as u128 * to_rate as u128 + (from_rate as u128 / 2)) / from_rate as u128) as u64
    };
    let start = scale(points.start).min(target_frames.saturating_sub(1));
    let end = scale(points.end).min(target_frames);
    let crossfade_frames = scale(points.crossfade_frames).min(start).min(end.saturating_sub(start));
    let scaled = LoopPoints { start, end, crossfade_frames };
    scaled.validate(target_frames)?;
    Ok(scaled)
}

fn round_ms(seconds: f64) -> f64 {
    let rounded = (seconds * 1000.0).round() / 1000.0;
    if rounded == 0.0 {
        0.0
    } else {
        rounded
    }
}

fn sample_peak_dbfs(samples: &[f32]) -> Option<f64> {
    let peak = samples.iter().fold(0.0f64, |m, v| m.max(v.abs() as f64));
    sl_dsp::amp_to_db(peak)
}

fn compute_max_100ms(
    samples: &[f32],
    channels: usize,
    sample_rate: u32,
    slice_start_frame: u64,
) -> (Option<f64>, Option<f64>) {
    if channels == 0 || sample_rate == 0 {
        return (None, None);
    }
    let total_frames = samples.len() / channels;
    if total_frames == 0 {
        return (None, None);
    }
    let win_frames = ((sample_rate as f64 * 0.1).round() as usize).max(1);
    if total_frames <= win_frames {
        let mean_sq = samples.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / samples.len() as f64;
        let db = sl_dsp::power_to_db(mean_sq);
        let at_s = db.map(|_| round_ms(slice_start_frame as f64 / sample_rate as f64));
        return (db, at_s);
    }
    // 10 ms sub-blocks (10 sub-blocks = 100 ms): O(N) time, O(1) memory, zero floating-point drift.
    let sub_frames = (win_frames / 10).max(1);
    let win_subs = (win_frames / sub_frames).max(1);
    let n_subs = total_frames / sub_frames;
    if n_subs < win_subs {
        let mean_sq = samples.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / samples.len() as f64;
        let db = sl_dsp::power_to_db(mean_sq);
        let at_s = db.map(|_| round_ms(slice_start_frame as f64 / sample_rate as f64));
        return (db, at_s);
    }

    let mut ring = vec![0.0f64; win_subs];
    let mut ring_idx = 0usize;
    let mut best_power = 0.0f64;
    let mut best_frame = 0usize;
    let samples_per_win = (win_subs * sub_frames * channels) as f64;

    for sub in 0..n_subs {
        let start = sub * sub_frames * channels;
        let end = start + sub_frames * channels;
        let sum_sq: f64 = samples[start..end].iter().map(|v| (*v as f64).powi(2)).sum();
        ring[ring_idx] = sum_sq;
        ring_idx = (ring_idx + 1) % win_subs;
        if sub + 1 >= win_subs {
            let win_sum: f64 = ring.iter().sum();
            let mean_sq = win_sum / samples_per_win;
            if mean_sq > best_power {
                best_power = mean_sq;
                best_frame = (sub + 1 - win_subs) * sub_frames;
            }
        }
    }

    let tail_start = total_frames - win_frames;
    let tail_slice = &samples[tail_start * channels..total_frames * channels];
    let tail_mean_sq = tail_slice.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / tail_slice.len() as f64;
    if tail_mean_sq > best_power {
        best_power = tail_mean_sq;
        best_frame = tail_start;
    }

    match sl_dsp::power_to_db(best_power) {
        Some(db) => (
            Some(db),
            Some(round_ms((slice_start_frame + best_frame as u64) as f64 / sample_rate as f64)),
        ),
        None => (None, None),
    }
}

fn failed_decode_qa(asset: &Asset, message: String) -> AssetQa {
    AssetQa {
        file: asset.file.clone(),
        role: asset.role.clone(),
        variant: asset.variant,
        source_frames: asset.frames,
        decoded_frames: 0,
        frame_delta: -(asset.frames as i64),
        decoded_sample_rate: 0,
        decoded_channels: 0,
        pre_splice_peak_dbfs: None,
        post_splice_peak_dbfs: None,
        true_peak_dbfs: None,
        rms_dbfs: None,
        lufs_i: None,
        max_100ms_dbfs: None,
        max_100ms_at_s: None,
        mono_compat: None,
        baked_loop: asset.baked_loop,
        loop_legal: false,
        warnings: vec![message],
        passed: false,
    }
}

fn evaluate_asset_qa(
    asset: &Asset,
    source_frames: u64,
    decoded_sample_rate: u32,
    decoded_channels: u16,
    decoded: &[f32],
    peak_ceiling_dbfs: f64,
    strict_manifest_match: bool,
) -> (AssetQa, Option<f64>) {
    let ch = decoded_channels as usize;
    let decoded_frames = if ch > 0 { (decoded.len() / ch) as u64 } else { 0 };
    let frame_delta = decoded_frames as i64 - source_frames as i64;
    let mut warnings = Vec::new();
    let mut passed = true;

    if decoded_frames == 0 || ch == 0 || decoded_sample_rate == 0 {
        warnings.push("decoded file has no audio frames".into());
        return (
            AssetQa {
                file: asset.file.clone(),
                role: asset.role.clone(),
                variant: asset.variant,
                source_frames,
                decoded_frames,
                frame_delta,
                decoded_sample_rate,
                decoded_channels,
                pre_splice_peak_dbfs: None,
                post_splice_peak_dbfs: None,
                true_peak_dbfs: None,
                rms_dbfs: None,
                lufs_i: None,
                max_100ms_dbfs: None,
                max_100ms_at_s: None,
                mono_compat: None,
                baked_loop: asset.baked_loop,
                loop_legal: false,
                warnings,
                passed: false,
            },
            None,
        );
    }

    if strict_manifest_match {
        if decoded_frames != asset.frames {
            warnings.push(format!(
                "decoded frame count {decoded_frames} does not match manifest frames {} (delta {frame_delta:+})",
                asset.frames
            ));
            passed = false;
        }
        if decoded_sample_rate != asset.sample_rate {
            warnings.push(format!(
                "decoded sample_rate {decoded_sample_rate} Hz does not match manifest {} Hz",
                asset.sample_rate
            ));
            passed = false;
        }
        if decoded_channels != asset.channels {
            warnings.push(format!(
                "decoded channels {decoded_channels} does not match manifest {}",
                asset.channels
            ));
            passed = false;
        }
    }

    let (loop_legal, loop_pts) = match asset.kind {
        LayerKind::Loop => match (asset.loop_start, asset.loop_end, asset.crossfade_frames) {
            (Some(start), Some(end), Some(fade)) => {
                let pts = LoopPoints { start, end, crossfade_frames: fade };
                if let Err(m) = pts.validate(decoded_frames) {
                    warnings.push(format!("illegal loop points against decoded audio: {m}"));
                    passed = false;
                    (false, None)
                } else if asset.start_offset >= end {
                    warnings.push(format!(
                        "illegal start_offset {} for loop_end {end}",
                        asset.start_offset
                    ));
                    passed = false;
                    (false, None)
                } else {
                    (true, Some(pts))
                }
            }
            _ => {
                warnings.push("loop asset is missing loop_start, loop_end or crossfade_frames".into());
                passed = false;
                (false, None)
            }
        },
        LayerKind::Oneshot => {
            if asset.loop_start.is_some() || asset.loop_end.is_some() || asset.crossfade_frames.is_some() {
                warnings.push("oneshot asset must omit loop points".into());
                passed = false;
                (false, None)
            } else if asset.start_offset >= decoded_frames {
                warnings.push(format!(
                    "start_offset {} exceeds decoded frames {decoded_frames}",
                    asset.start_offset
                ));
                passed = false;
                (false, None)
            } else {
                (true, None)
            }
        }
    };

    let gain_amp = 10f64.powf(asset.gain_db / 20.0) as f32;
    let mut buf: Vec<f32> = decoded.iter().map(|s| s * gain_amp).collect();

    let (slice_start_frame, slice_end_frame) = match (asset.kind, loop_pts) {
        (LayerKind::Loop, Some(pts)) => (pts.start, pts.end),
        _ => {
            let start = asset.start_offset.min(decoded_frames.saturating_sub(1));
            (start, decoded_frames)
        }
    };
    let active_range = slice_start_frame as usize * ch..slice_end_frame as usize * ch;
    let pre_splice_peak_dbfs = sample_peak_dbfs(&buf[active_range.clone()]);

    if let Some(pts) = loop_pts {
        if pts.crossfade_frames > 0 {
            apply_loop_crossfade(&mut buf, ch, &pts);
        }
    }

    let eval_slice = &buf[active_range];
    let meas = sl_dsp::measure(eval_slice, ch, decoded_sample_rate);
    let post_splice_peak_dbfs = meas.sample_peak_db;
    let true_peak_dbfs = meas.true_peak_db;
    let rms_dbfs = meas.rms_db;
    let lufs_i = meas.lufs_i;
    let mono_compat = meas.mono_compat;
    let (max_100ms_dbfs, max_100ms_at_s) =
        compute_max_100ms(eval_slice, ch, decoded_sample_rate, slice_start_frame);

    if let Some(post_peak) = post_splice_peak_dbfs {
        if post_peak > peak_ceiling_dbfs {
            passed = false;
            warnings.push(format!(
                "post-splice peak {post_peak:.2} dBFS exceeds ceiling {peak_ceiling_dbfs:.2} dBFS \
                 (gain_db {:+.2} dB, max 100ms at {:.3}s)",
                asset.gain_db,
                max_100ms_at_s.unwrap_or(0.0)
            ));
        } else if let Some(tp) = true_peak_dbfs {
            if tp > peak_ceiling_dbfs {
                warnings.push(format!(
                    "true peak {tp:.2} dBTP exceeds ceiling {peak_ceiling_dbfs:.2} dBFS (intersample overshoot)"
                ));
            }
        }
        if let Some(pre_peak) = pre_splice_peak_dbfs {
            if post_peak - pre_peak > 1.5 {
                warnings.push(format!(
                    "loop crossfade splice raised peak by +{:.2} dB ({pre_peak:.2} -> {post_peak:.2} dBFS)",
                    post_peak - pre_peak
                ));
            }
        }
    } else {
        warnings.push("decoded asset is silent".into());
    }

    if asset.gain_db > 12.0 {
        warnings.push(format!(
            "high positive gain_db ({:+.2} dB) may amplify noise floor or transients",
            asset.gain_db
        ));
    }
    if let Some(mc) = mono_compat {
        if mc < 0.0 {
            warnings.push(format!(
                "negative stereo correlation ({mc:.2}); phase cancellation risk on mono folddown"
            ));
        }
    }
    if !strict_manifest_match && frame_delta.abs() > 4096 {
        warnings.push(format!("large codec frame delta ({frame_delta:+} frames vs source)"));
    }

    let qa = AssetQa {
        file: asset.file.clone(),
        role: asset.role.clone(),
        variant: asset.variant,
        source_frames,
        decoded_frames,
        frame_delta,
        decoded_sample_rate,
        decoded_channels,
        pre_splice_peak_dbfs,
        post_splice_peak_dbfs,
        true_peak_dbfs,
        rms_dbfs,
        lufs_i,
        max_100ms_dbfs,
        max_100ms_at_s,
        mono_compat,
        baked_loop: asset.baked_loop,
        loop_legal,
        warnings,
        passed,
    };
    (qa, meas.centroid_hz)
}

fn role_hints_for_asset(asset: &Asset, qa: &AssetQa, centroid_hz: Option<f64>) -> Vec<RoleHint> {
    let mut hints = Vec::new();
    let role_lc = asset.role.to_ascii_lowercase();
    let intent_lc = asset.intent.as_deref().unwrap_or("").to_ascii_lowercase();

    if asset.kind == LayerKind::Oneshot && qa.decoded_channels == 2 {
        let compat_note = match qa.mono_compat {
            Some(c) if c >= 0.9 => format!(" (stereo correlation {c:.2}, nearly mono)"),
            Some(c) => format!(" (stereo correlation {c:.2})"),
            None => String::new(),
        };
        hints.push(RoleHint {
            role: asset.role.clone(),
            variant: asset.variant,
            file: asset.file.clone(),
            message: format!(
                "point-source oneshot is stereo{compat_note}; consider export_channels: 1 (mono) \
                 to halve Web Audio retained PCM bytes"
            ),
        });
    }

    let is_low_bed_role = ["submerged", "underwater", "swell", "rumble", "bed", "deep", "ambient", "wash", "low"]
        .iter()
        .any(|kw| role_lc.contains(kw) || intent_lc.contains(kw));
    let is_low_centroid = centroid_hz.is_some_and(|c| c < 2_500.0);
    if asset.kind == LayerKind::Loop
        && qa.decoded_sample_rate > 24_000
        && !asset.file.ends_with(".webm")
        && (is_low_bed_role || is_low_centroid)
    {
        let centroid_note = match centroid_hz {
            Some(c) => format!(" (spectral centroid {c:.0} Hz)"),
            None => String::new(),
        };
        hints.push(RoleHint {
            role: asset.role.clone(),
            variant: asset.variant,
            file: asset.file.clone(),
            message: format!(
                "low-passed/submerged or bed loop at {} Hz{centroid_note}; consider \
                 export_sample_rate: 24000 to halve Web Audio retained PCM bytes",
                qa.decoded_sample_rate
            ),
        });
    }

    hints
}

fn check_libopus_support(ffmpeg: &Path) -> Result<()> {
    let out = Command::new(ffmpeg)
        .args(["-nostdin", "-v", "error", "-encoders"])
        .output()
        .map_err(|e| MixError::Export(format!("cannot run {}: {e}", ffmpeg.display())))?;
    if !out.status.success() {
        let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(MixError::Export(format!(
            "failed to query {} encoders: {detail}",
            ffmpeg.display()
        )));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let supported = stdout.lines().any(|line| {
        let mut parts = line.split_whitespace();
        let Some(flags) = parts.next() else { return false };
        let Some(name) = parts.next() else { return false };
        flags.starts_with('A') && name == "libopus"
    });
    if !supported {
        return Err(MixError::Export(format!(
            "{} does not support the libopus encoder required for webm_opus export",
            ffmpeg.display()
        )));
    }
    Ok(())
}

fn encode_audio(
    ffmpeg: &Path,
    input: &Path,
    output: &Path,
    format: Format,
    sample_rate: u32,
    channels: u16,
) -> Result<()> {
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-nostdin", "-v", "error", "-y", "-i"])
        .arg(input)
        .args(["-map", "0:a:0", "-map_metadata", "-1", "-fflags", "+bitexact"]);
    let sr_str = sample_rate.to_string();
    let ch_str = channels.to_string();
    match format {
        Format::M4a => {
            let bitrate = if channels == 1 { "192k" } else { "384k" };
            cmd.args([
                "-flags:a",
                "+bitexact",
                "-c:a",
                "aac",
                "-b:a",
                bitrate,
                "-ar",
                &sr_str,
                "-ac",
                &ch_str,
                "-movflags",
                "+faststart",
            ]);
        }
        Format::WebmOpus => {
            let bitrate = if channels == 1 { "80k" } else { "128k" };
            cmd.args([
                "-c:a",
                "libopus",
                "-b:a",
                bitrate,
                "-ar",
                "48000",
                "-ac",
                &ch_str,
                "-f",
                "webm",
            ]);
        }
        Format::Wav => {
            cmd.args(["-c:a", "pcm_s24le", "-ar", &sr_str, "-ac", &ch_str]);
        }
    }
    cmd.arg(output);
    let out = cmd
        .output()
        .map_err(|e| MixError::Export(format!("cannot run {}: {e}", ffmpeg.display())))?;
    if !out.status.success() {
        let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let msg = if detail.is_empty() {
            format!("{} exited with {}", ffmpeg.display(), out.status)
        } else {
            detail
        };
        return Err(MixError::Export(msg));
    }
    Ok(())
}

/// Re-decode a delivery audio file via FFmpeg into 32-bit float WAV over stdout,
/// returning `(sample_rate, channels, interleaved_samples)`.
fn decode_wav_via_ffmpeg(ffmpeg: &Path, path: &Path) -> Result<(u32, u16, Vec<f32>)> {
    let out = Command::new(ffmpeg)
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-f", "wav", "-acodec", "pcm_f32le", "pipe:1"])
        .output()
        .map_err(|e| MixError::Export(format!("cannot run {}: {e}", ffmpeg.display())))?;
    if !out.status.success() {
        let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let msg = if detail.is_empty() {
            format!("{} exited with {}", ffmpeg.display(), out.status)
        } else {
            detail
        };
        return Err(MixError::Export(format!("decode failed: {msg}")));
    }
    parse_wav_f32le(&out.stdout)
}

fn parse_wav_f32le(buf: &[u8]) -> Result<(u32, u16, Vec<f32>)> {
    if buf.len() < 12 || &buf[0..4] != b"RIFF" || &buf[8..12] != b"WAVE" {
        return Err(MixError::Export("decoded WAV stream has invalid RIFF/WAVE header".into()));
    }
    let mut pos = 12usize;
    let mut sample_rate = 0u32;
    let mut channels = 0u16;
    let mut got_fmt = false;

    while pos + 8 <= buf.len() {
        let id = &buf[pos..pos + 4];
        let size = u32::from_le_bytes([buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7]]);
        let payload_start = pos + 8;

        if id == b"fmt " {
            let chunk_end = payload_start
                .checked_add(size as usize)
                .ok_or_else(|| MixError::Export("corrupt WAV fmt chunk size".into()))?;
            if chunk_end > buf.len() || size < 16 {
                return Err(MixError::Export("truncated WAV fmt chunk".into()));
            }
            let fmt = &buf[payload_start..chunk_end];
            let audio_format = u16::from_le_bytes([fmt[0], fmt[1]]);
            let ch = u16::from_le_bytes([fmt[2], fmt[3]]);
            let sr = u32::from_le_bytes([fmt[4], fmt[5], fmt[6], fmt[7]]);
            let bits = u16::from_le_bytes([fmt[14], fmt[15]]);
            let is_ieee_float = audio_format == 3
                || (audio_format == 0xFFFE
                    && fmt.len() >= 40
                    && u16::from_le_bytes([fmt[24], fmt[25]]) == 3);
            if !is_ieee_float || bits != 32 {
                return Err(MixError::Export(format!(
                    "unexpected decoded WAV format tag 0x{audio_format:04x}, {bits} bits"
                )));
            }
            if ch == 0 || sr == 0 {
                return Err(MixError::Export("decoded WAV stream reported 0 channels or 0 Hz".into()));
            }
            channels = ch;
            sample_rate = sr;
            got_fmt = true;
            pos = chunk_end + (size as usize & 1);
            continue;
        }

        if id == b"data" {
            if !got_fmt {
                return Err(MixError::Export("decoded WAV data chunk appeared before fmt chunk".into()));
            }
            let data = if size == u32::MAX || payload_start.saturating_add(size as usize) > buf.len() {
                &buf[payload_start..]
            } else {
                &buf[payload_start..payload_start + size as usize]
            };
            if data.len() % (4 * channels as usize) != 0 {
                return Err(MixError::Export(
                    "decoded PCM byte length is not a whole number of frames".into(),
                ));
            }
            let (chunks, _) = data.as_chunks::<4>();
            let samples: Vec<f32> = chunks.iter().map(|b| f32::from_le_bytes(*b)).collect();
            return Ok((sample_rate, channels, samples));
        }

        let Some(next) = payload_start.checked_add(size as usize).and_then(|n| n.checked_add(size as usize & 1)) else {
            break;
        };
        if next > buf.len() {
            break;
        }
        pos = next;
    }

    Err(MixError::Export("decoded WAV stream is missing data chunk".into()))
}

/// Measure how many frames `decoded` is shifted later relative to `input`
/// (`decoded[i + lag]` aligns with `input[i]`).
fn detect_lag(input: &[f32], decoded: &[f32], channels: usize) -> i64 {
    if channels == 0 {
        return 0;
    }
    let in_frames = input.len() / channels;
    let dec_frames = decoded.len() / channels;
    if in_frames == 0 || dec_frames == 0 {
        return 0;
    }

    let mut peak_frame = 0usize;
    let mut peak_amp = 0.0f32;
    for f in 0..in_frames {
        let mut amp = 0.0f32;
        for c in 0..channels {
            amp = amp.max(input[f * channels + c].abs());
        }
        if amp > peak_amp {
            peak_amp = amp;
            peak_frame = f;
        }
    }
    if peak_amp < 1e-6 {
        return 0;
    }

    let window_around = |width: usize| -> (usize, usize) {
        let w = width.min(in_frames).min(dec_frames).max(1);
        let start = peak_frame.saturating_sub(w / 2).min(in_frames - w);
        (start, start + w)
    };

    let (w_start, w_end) = window_around(2048);
    let corr0 = normalized_corr(input, decoded, channels, w_start, w_end, 0).unwrap_or(-1.0);
    if corr0 >= 0.85 {
        let (mut best_lag, mut best_corr) = (0i64, corr0);
        for lag in -16..=16 {
            if lag == 0 {
                continue;
            }
            if let Some(c) = normalized_corr(input, decoded, channels, w_start, w_end, lag) {
                if c > best_corr + 1e-4 {
                    best_corr = c;
                    best_lag = lag;
                }
            }
        }
        return best_lag;
    }

    // Broad sweep on a compact window around the peak, then refine on the full window.
    let (c_start, c_end) = window_around(512);
    let max_pos = 4096i64.min(dec_frames as i64 - 1);
    let max_neg = 2048i64.min(in_frames as i64 - 1);
    let (mut coarse_lag, mut coarse_corr) = (0i64, -1.0f64);
    for lag in -max_neg..=max_pos {
        if let Some(c) = normalized_corr(input, decoded, channels, c_start, c_end, lag) {
            if c > coarse_corr {
                coarse_corr = c;
                coarse_lag = lag;
            }
        }
    }
    let (mut best_lag, mut best_corr) = (0i64, corr0);
    let lo = (coarse_lag - 32).max(-max_neg);
    let hi = (coarse_lag + 32).min(max_pos);
    for lag in lo..=hi {
        if let Some(c) = normalized_corr(input, decoded, channels, w_start, w_end, lag) {
            if c > best_corr {
                best_corr = c;
                best_lag = lag;
            }
        }
    }
    if best_corr >= 0.5 && best_corr > corr0 + 0.05 {
        best_lag
    } else {
        0
    }
}

fn normalized_corr(
    input: &[f32],
    decoded: &[f32],
    channels: usize,
    w_start: usize,
    w_end: usize,
    lag: i64,
) -> Option<f64> {
    let dec_frames = decoded.len() / channels;
    let i_start = (w_start as i64).max(-lag) as usize;
    let i_end = (w_end as i64).min(dec_frames as i64 - lag).max(0) as usize;
    if i_end <= i_start {
        return None;
    }
    let overlap = i_end - i_start;
    let win = w_end - w_start;
    if overlap * 2 < win {
        return None;
    }
    let (mut dot, mut e_in, mut e_dec) = (0.0f64, 0.0f64, 0.0f64);
    for i in i_start..i_end {
        let j = (i as i64 + lag) as usize;
        for c in 0..channels {
            let a = input[i * channels + c] as f64;
            let b = decoded[j * channels + c] as f64;
            dot += a * b;
            e_in += a * a;
            e_dec += b * b;
        }
    }
    let denom = (e_in * e_dec).sqrt();
    (denom > 1e-18).then_some(dot / denom)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_manifest() -> Manifest {
        Manifest {
            schema: MANIFEST_SCHEMA.into(),
            revision: "0123456789abcdef".into(),
            parent_revision: None,
            diff_from_parent: None,
            assets: vec![
                Asset {
                    role: "wake-wash".into(),
                    kind: LayerKind::Loop,
                    file: "wake-wash.0123456789abcdef.m4a".into(),
                    sample_rate: 48_000,
                    channels: 2,
                    frames: 144_000,
                    loop_start: Some(4_800),
                    loop_end: Some(144_000),
                    crossfade_frames: Some(4_800),
                    start_offset: 0,
                    gain_db: 0.0,
                    variant: 0,
                    intent: None,
                    optional: false,
                    baked_loop: false,
                },
                Asset {
                    role: "spray".into(),
                    kind: LayerKind::Oneshot,
                    file: "spray-1.0123456789abcdef.m4a".into(),
                    sample_rate: 48_000,
                    channels: 2,
                    frames: 24_000,
                    loop_start: None,
                    loop_end: None,
                    crossfade_frames: None,
                    start_offset: 0,
                    gain_db: -6.0,
                    variant: 1,
                    intent: None,
                    optional: false,
                    baked_loop: false,
                },
            ],
        }
    }

    #[test]
    fn manifest_validation_enforces_contract_bounds() {
        let base = valid_manifest();
        assert!(base.validate().is_ok());

        let mut bad = base.clone();
        bad.schema = "wrong".into();
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.assets[0].file = "sub/wake.m4a".into();
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.assets[0].file = "wake.mp3".into();
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.assets[0].loop_end = Some(144_001);
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.assets[0].crossfade_frames = Some(4_801);
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.assets[0].start_offset = 144_000;
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.assets[1].loop_start = Some(0);
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.assets.push(bad.assets[1].clone());
        assert!(bad.validate().is_err());

        let mut bad = base.clone();
        bad.assets[0].frames = MEMORY_BUDGET_BYTES / 8;
        assert!(bad.validate().is_err());

        let mut empty = base.clone();
        empty.assets.clear();
        assert!(empty.validate().is_ok());

        let mut webm = base.clone();
        webm.assets[0].file = "wake-wash.0123456789abcdef.webm".into();
        assert!(webm.validate().is_ok());
    }

    #[test]
    fn legacy_v1_manifest_deserializes_and_validates() {
        let legacy_json = r#"{
            "schema": "sound-library.manifest/1",
            "revision": "0123456789abcdef",
            "assets": [
                {
                    "role": "wake-wash",
                    "kind": "loop",
                    "file": "wake-wash.0123456789abcdef.m4a",
                    "sample_rate": 48000,
                    "channels": 2,
                    "frames": 144000,
                    "loop_start": 4800,
                    "loop_end": 144000,
                    "crossfade_frames": 4800,
                    "start_offset": 0,
                    "gain_db": -1.5,
                    "variant": 0
                }
            ]
        }"#;
        let parsed: Manifest = serde_json::from_str(legacy_json).unwrap();
        assert!(parsed.validate().is_ok());
        assert_eq!(parsed.parent_revision, None);
        assert_eq!(parsed.diff_from_parent, None);
        assert_eq!(parsed.assets[0].intent, None);
        assert!(!parsed.assets[0].optional);
        assert!(!parsed.assets[0].baked_loop);
    }

    #[test]
    fn manifest_diff_reports_added_dropped_changed_and_reordered() {
        let make_asset = |role: &str, variant: u32, rev: &str, gain_db: f64, intent: Option<&str>| Asset {
            role: role.into(),
            kind: LayerKind::Oneshot,
            file: if variant == 0 {
                format!("{role}.{rev}.m4a")
            } else {
                format!("{role}-{variant}.{rev}.m4a")
            },
            sample_rate: 48_000,
            channels: 2,
            frames: 24_000,
            loop_start: None,
            loop_end: None,
            crossfade_frames: None,
            start_offset: 0,
            gain_db,
            variant,
            intent: intent.map(str::to_string),
            optional: false,
            baked_loop: false,
        };

        let prev = Manifest {
            schema: MANIFEST_SCHEMA.into(),
            revision: "aaaa000000000001".into(),
            parent_revision: None,
            diff_from_parent: None,
            assets: vec![
                make_asset("bed", 0, "aaaa000000000001", -6.0, Some("ambient_bed")),
                make_asset("old-drop", 0, "aaaa000000000001", -4.0, None),
                make_asset("splash", 1, "aaaa000000000001", -10.0, Some("short")),
                make_asset("splash", 2, "aaaa000000000001", -10.0, Some("sustained")),
                make_asset("ripple", 1, "aaaa000000000001", -8.0, None),
                make_asset("ripple", 2, "aaaa000000000001", -8.0, None),
                make_asset("steady", 0, "aaaa000000000001", -5.0, None),
            ],
        };

        let next = Manifest {
            schema: MANIFEST_SCHEMA.into(),
            revision: "bbbb000000000002".into(),
            parent_revision: Some("aaaa000000000001".into()),
            diff_from_parent: None,
            assets: vec![
                // Changed gain_db
                make_asset("bed", 0, "bbbb000000000002", -9.0, Some("ambient_bed")),
                // Added role
                make_asset("new-gesture", 0, "bbbb000000000002", -12.0, Some("signature_gesture")),
                // Swapped intents across variant slots 1 & 2
                make_asset("splash", 1, "bbbb000000000002", -10.0, Some("sustained")),
                make_asset("splash", 2, "bbbb000000000002", -10.0, Some("short")),
                // Physically reordered variants 2 before 1 (otherwise identical)
                make_asset("ripple", 2, "bbbb000000000002", -8.0, None),
                make_asset("ripple", 1, "bbbb000000000002", -8.0, None),
                // Completely unchanged (only revision in filename differs)
                make_asset("steady", 0, "bbbb000000000002", -5.0, None),
            ],
        };

        let diff = Manifest::diff(&prev, &next);
        assert_eq!(diff.added_roles, vec!["new-gesture"]);
        assert_eq!(diff.dropped_roles, vec!["old-drop"]);
        assert_eq!(diff.changed_assets, vec!["bed", "splash:1", "splash:2"]);
        assert_eq!(diff.reordered_variants, vec!["ripple", "splash"]);
    }

    #[test]
    fn parse_wav_f32le_handles_streaming_pipe_sizes() {
        let samples = vec![0.25f32, -0.25, 0.5, -0.5];
        let mut bytes = wav_bytes(
            WavSpec { sample_rate: 24_000, channels: 2, format: SampleFormat::Float32 },
            &samples,
            &[],
        );
        // Simulate ffmpeg pipe:1 writing 0xFFFFFFFF in RIFF and data chunk sizes.
        bytes[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        let data_pos = bytes.windows(4).position(|w| w == b"data").unwrap();
        bytes[data_pos + 4..data_pos + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        let (sr, ch, decoded) = parse_wav_f32le(&bytes).unwrap();
        assert_eq!((sr, ch), (24_000, 2));
        assert_eq!(decoded, samples);
    }

    #[test]
    fn lag_detector_finds_zero_and_priming_delays() {
        // Deterministic noise burst after 2400 frames of silence.
        let mut state = 12345u64;
        let mut next = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((state >> 40) as f32 / (1u64 << 23) as f32) - 1.0
        };
        let frames = 16_000usize;
        let mut input = vec![0.0f32; frames * 2];
        for f in 2_400..6_000 {
            input[f * 2] = next() * 0.5;
            input[f * 2 + 1] = next() * 0.5;
        }
        assert_eq!(detect_lag(&input, &input, 2), 0);

        // Simulate 1024 priming frames prepended by an AAC encoder.
        let mut delayed = vec![0.0f32; 1024 * 2];
        delayed.extend_from_slice(&input);
        assert_eq!(detect_lag(&input, &delayed, 2), 1024);

        // Simulate 2112 priming frames (CoreAudio AAC).
        let mut delayed2 = vec![0.0f32; 2112 * 2];
        delayed2.extend_from_slice(&input);
        assert_eq!(detect_lag(&input, &delayed2, 2), 2112);

        // Simulate trimmed head (-128 frames).
        let trimmed = input[128 * 2..].to_vec();
        assert_eq!(detect_lag(&input, &trimmed, 2), -128);

        // Silence returns 0.
        let silent = vec![0.0f32; 4096 * 2];
        assert_eq!(detect_lag(&silent, &silent, 2), 0);
    }

    #[test]
    fn activate_refuses_destination_manifest_with_traversal_path() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::new(tmp.path().join("store"));
        let rev = "0123456789abcdef";
        let snap_dir = store.path(&format!("exports/{rev}"));
        std::fs::create_dir_all(&snap_dir).unwrap();
        std::fs::write(snap_dir.join("wake.v0.wav"), b"RIFFdemo").unwrap();
        let good_manifest = Manifest {
            schema: MANIFEST_SCHEMA.to_string(),
            revision: rev.to_string(),
            parent_revision: None,
            diff_from_parent: None,
            assets: vec![Asset {
                role: "wake".into(),
                kind: LayerKind::Oneshot,
                file: "wake.v0.wav".into(),
                sample_rate: 48_000,
                channels: 2,
                frames: 48_000,
                loop_start: None,
                loop_end: None,
                crossfade_frames: None,
                start_offset: 0,
                gain_db: 0.0,
                variant: 0,
                intent: None,
                optional: false,
                baked_loop: false,
            }],
        };
        std::fs::write(
            snap_dir.join(MANIFEST_FILE),
            serde_json::to_vec_pretty(&good_manifest).unwrap(),
        )
        .unwrap();

        let outside_victim = tmp.path().join("do-not-delete.txt");
        std::fs::write(&outside_victim, b"precious").unwrap();

        let export_dir = tmp.path().join("out");
        std::fs::create_dir_all(&export_dir).unwrap();
        let mut bad_prev = good_manifest.clone();
        bad_prev.revision = "fedcba9876543210".to_string();
        bad_prev.assets[0].file = "../do-not-delete.txt".to_string();
        std::fs::write(
            export_dir.join(MANIFEST_FILE),
            serde_json::to_vec_pretty(&bad_prev).unwrap(),
        )
        .unwrap();

        let err = activate(&store, rev, &export_dir).unwrap_err();
        assert!(err.to_string().contains("failed validation"), "{err}");
        assert!(outside_victim.is_file(), "victim file outside export_dir was deleted");

        // validate_export must also stop immediately on an invalid manifest.
        let vrep = validate_export(&export_dir, DEFAULT_PEAK_CEILING_DBFS).unwrap();
        assert!(!vrep.manifest_valid);
        assert!(!vrep.passed);
        assert!(vrep.assets.is_empty());
    }
}
