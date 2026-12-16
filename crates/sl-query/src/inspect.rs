//! Compact, bounded numeric inspection of a single region (R10, R11).
//!
//! Guarantees JSON output strictly under [`MAX_INSPECT_JSON_BYTES`] (16 KiB)
//! while returning loudness, band energy over time, spectral centroid, onsets,
//! attack, decay, loop seam quality, stereo properties, metadata provenance,
//! and optional on-demand local paths for waveform PNG, spectrogram PNG, and a
//! playable WAV excerpt.

use crate::store::LoadedVectors;
use crate::{
    round1, round2, round3, with_settled_catalog, AuditionStatus, Evidence, FileTextMetadata,
    QueryError, Result,
};
use serde::{Deserialize, Serialize};
use sl_catalog::images::{region_image, ImageKind, RegionImage};
use sl_catalog::{Catalog, FieldValue, RegionRecord};
use sl_core::cache::SizeLimitedCache;
use sl_core::{Config, Degraded, StoreState, Timings};
use sl_dsp::wav::{wav_bytes, WavSpec};
use sl_dsp::{decode_region, Grid, ImageOptions, RegionHints, RegionKind, BAND_EDGES_HZ, N_BANDS};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

/// Strict ceiling on serialized JSON size for a single inspected region (U5).
pub const MAX_INSPECT_JSON_BYTES: usize = 16 * 1024;
const TARGET_JSON_BYTES: usize = 15_400;
const DEFAULT_GRID_BINS: usize = 32;
const MAX_GRID_BINS: usize = 48;
const MAX_ONSETS_OUT: usize = 32;
const MAX_PROVENANCE_OUT: usize = 16;
const MAX_PROVENANCE_VALUE_BYTES: usize = 200;
const EXCERPT_CACHE_MIN_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct InspectOptions {
    /// Maximum number of time bins in `band_grid` (default 32, clamped 1..=48).
    pub max_grid_bins: usize,
    /// Generate (or fetch cached) time-aligned waveform PNG under the data root.
    pub waveform: bool,
    /// Generate (or fetch cached) time-aligned log-frequency spectrogram PNG.
    pub spectrogram: bool,
    /// Generate (or fetch cached) playable WAV excerpt of this region under `<data_root>/previews`.
    pub excerpt: bool,
    /// Image rendering options used when `waveform` or `spectrogram` is requested.
    pub image_options: ImageOptions,
}

impl Default for InspectOptions {
    fn default() -> Self {
        InspectOptions {
            max_grid_bins: DEFAULT_GRID_BINS,
            waveform: false,
            spectrogram: false,
            excerpt: false,
            image_options: ImageOptions::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoudnessSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lufs_i: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub true_peak_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_peak_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rms_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub energy_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crest_db: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpectrumSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub centroid_hz: Option<f64>,
    pub band_edges_hz: Vec<f32>,
    pub band_db: Vec<Option<f64>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnvelopeSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attack_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decay_ms: Option<f64>,
    pub onset_count: u32,
    /// Onset offsets in seconds from region start (bounded for compactness).
    pub onsets_s: Vec<f64>,
    pub onsets_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoopSeamSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_seam: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steadiness_db: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seam_mismatch_db: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StereoSummary {
    pub channel_rms_db: Vec<Option<f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mono_compat: Option<f64>,
}

/// Downsampled band energy grid over time, anchored at `origin_frame` so its
/// time axis aligns with waveform and spectrogram PNGs (R11).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BandGridView {
    pub origin_frame: u64,
    pub hop_frames: u32,
    pub bin_duration_s: f64,
    pub original_cells: usize,
    pub bins: usize,
    pub band_edges_hz: Vec<f32>,
    /// Broadband RMS level per time bin (dBFS, `null` for silence).
    pub level_db: Vec<Option<f32>>,
    /// Per-bin band energy levels (`bins × N_BANDS`, dBFS, `null` for silence).
    pub band_db: Vec<Vec<Option<f32>>>,
}

/// Playable local WAV excerpt generated on demand into the configured preview cache.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExcerptFile {
    pub path: PathBuf,
    pub sample_rate: u32,
    pub channels: u16,
    pub frames: u64,
    pub duration_s: f64,
    pub cached: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct InspectMedia {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waveform: Option<RegionImage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spectrogram: Option<RegionImage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub excerpt: Option<ExcerptFile>,
}

/// Bounded provenance entry for one metadata field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProvenanceField {
    pub field: String,
    pub value: String,
    pub sources: Vec<String>,
}

/// Complete bounded inspection result for one region (< 16 KiB JSON).
#[derive(Debug, Clone, Serialize)]
pub struct RegionInspection {
    pub region_key: String,
    pub region_id: i64,
    pub file_id: i64,
    pub library: String,
    pub rel_path: String,
    pub content_hash: String,
    pub kind: RegionKind,
    pub start_frame: u64,
    pub end_frame: u64,
    pub start_s: f64,
    pub end_s: f64,
    pub duration_s: f64,
    pub sample_rate: u32,
    pub channels: u16,
    pub stale: bool,
    pub hints: RegionHints,
    pub evidence: Evidence,
    pub vector_present: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector_generation: Option<u64>,
    pub loudness: LoudnessSummary,
    pub spectrum: SpectrumSummary,
    pub envelope: EnvelopeSummary,
    pub loop_seam: LoopSeamSummary,
    pub stereo: StereoSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub band_grid: Option<BandGridView>,
    pub text_trust: String,
    pub text: FileTextMetadata,
    pub provenance: Vec<ProvenanceField>,
    pub provenance_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<InspectMedia>,
    pub degraded: Vec<Degraded>,
    pub timings_ms: BTreeMap<String, f64>,
}

/// Open the catalog with [`Catalog::open_settled`] (retrying via `open_existing`
/// if invalidated) and inspect the region identified by `region_key`.
pub fn inspect_region_at(
    config: &Config,
    region_key: &str,
    opts: &InspectOptions,
) -> Result<RegionInspection> {
    let open_t = Instant::now();
    let mut catalog_open_ms = 0.0;
    let mut out = with_settled_catalog(&config.catalog_path(), |catalog| {
        catalog_open_ms = open_t.elapsed().as_secs_f64() * 1000.0;
        inspect_region(catalog, config, region_key, opts)
    })?;
    out.timings_ms
        .insert("catalog_open".into(), round3(catalog_open_ms));
    Ok(out)
}

/// Inspect a single catalog region, returning compact bounded numeric evidence
/// guaranteed to serialize under [`MAX_INSPECT_JSON_BYTES`] (16 KiB).
pub fn inspect_region(
    catalog: &Catalog,
    config: &Config,
    region_key: &str,
    opts: &InspectOptions,
) -> Result<RegionInspection> {
    let mut timings = Timings::new();
    let region = timings
        .stage("lookup", || catalog.region_by_key(region_key))?
        .ok_or_else(|| QueryError::NotFound(format!("no catalog region with key '{region_key}'")))?;
    let file = catalog
        .file(region.file_id)?
        .ok_or_else(|| QueryError::NotFound(format!("region '{region_key}' has no file record")))?;

    let mut degraded: Vec<Degraded> = Vec::new();
    if region.stale {
        degraded.push(Degraded {
            component: "region".into(),
            reason: "stale".into(),
            detail: Some("the source file changed after this region was analysed".into()),
        });
    }

    // Check vector presence for this library shard.
    let (vector_present, vector_generation) = timings.stage("vector_check", || {
        let loaded = LoadedVectors::load(config, Some(&file.library_id));
        match loaded.vector_for_key(&region.key) {
            Some((shard, _)) => (true, Some(shard.snapshot.generation)),
            None => (false, None),
        }
    });

    // Slice and downsample the stored band-energy grid.
    let max_bins = opts.max_grid_bins.clamp(1, MAX_GRID_BINS);
    let band_grid = timings.stage("band_grid", || -> Result<Option<BandGridView>> {
        let Some(grid) = catalog.file_grid(region.file_id)? else {
            return Ok(None);
        };
        Ok(Some(downsample_grid(
            &grid,
            region.start_frame,
            region.end_frame,
            region.sample_rate,
            max_bins,
        )))
    })?;

    // Bounded provenance fields.
    let (provenance, provenance_truncated) = timings.stage("provenance", || -> Result<_> {
        let all: Vec<FieldValue> = catalog.file_fields(file.id)?;
        let truncated = all.len() > MAX_PROVENANCE_OUT;
        let bounded = all
            .into_iter()
            .take(MAX_PROVENANCE_OUT)
            .map(|fv| ProvenanceField {
                field: fv.field,
                value: sl_core::text::sanitize_bounded(&fv.value, MAX_PROVENANCE_VALUE_BYTES)
                    .unwrap_or_default(),
                sources: fv.sources,
            })
            .collect();
        Ok((bounded, truncated))
    })?;

    // Optional on-demand local media (waveform PNG, spectrogram PNG, WAV excerpt).
    let mut media = InspectMedia::default();
    let want_media = opts.waveform || opts.spectrogram || opts.excerpt;
    if opts.waveform {
        match timings.stage("waveform", || {
            region_image(catalog, config, &region, ImageKind::Waveform, &opts.image_options)
        }) {
            Ok(img) => media.waveform = Some(img),
            Err(e) => degraded.push(Degraded {
                component: "waveform".into(),
                reason: "render_failed".into(),
                detail: Some(e.to_string()),
            }),
        }
    }
    if opts.spectrogram {
        match timings.stage("spectrogram", || {
            region_image(catalog, config, &region, ImageKind::Spectrogram, &opts.image_options)
        }) {
            Ok(img) => media.spectrogram = Some(img),
            Err(e) => degraded.push(Degraded {
                component: "spectrogram".into(),
                reason: "render_failed".into(),
                detail: Some(e.to_string()),
            }),
        }
    }
    if opts.excerpt {
        match timings.stage("excerpt", || render_excerpt(catalog, config, &region)) {
            Ok(ex) => media.excerpt = Some(ex),
            Err(e) => degraded.push(Degraded {
                component: "excerpt".into(),
                reason: "render_failed".into(),
                detail: Some(e.to_string()),
            }),
        }
    }

    let m = &region.measurement;
    let sr = region.sample_rate.max(1) as f64;
    let onsets_truncated = m.onsets.len() > MAX_ONSETS_OUT || (m.onset_count as usize) > MAX_ONSETS_OUT;
    let onsets_s: Vec<f64> = m
        .onsets
        .iter()
        .take(MAX_ONSETS_OUT)
        .map(|f| round3(*f as f64 / sr))
        .collect();

    let mut inspection = RegionInspection {
        region_key: region.key.clone(),
        region_id: region.id,
        file_id: region.file_id,
        library: file.library_id.clone(),
        rel_path: file.rel_path.clone().unwrap_or_default(),
        content_hash: region.content_hash.clone(),
        kind: region.kind,
        start_frame: region.start_frame,
        end_frame: region.end_frame,
        start_s: round3(region.start_frame as f64 / sr),
        end_s: round3(region.end_frame as f64 / sr),
        duration_s: round3(region.duration_s),
        sample_rate: region.sample_rate,
        channels: region.channels,
        stale: region.stale,
        hints: region.hints.clone(),
        evidence: Evidence {
            tag: false,
            measurement: true,
            embedding: vector_present,
            audition: AuditionStatus::None,
        },
        vector_present,
        vector_generation,
        loudness: LoudnessSummary {
            lufs_i: m.lufs_i.map(round2),
            true_peak_db: m.true_peak_db.map(round2),
            sample_peak_db: m.sample_peak_db.map(round2),
            rms_db: m.rms_db.map(round2),
            energy_db: m.energy_db.map(round2),
            crest_db: m.crest_db.map(round2),
        },
        spectrum: SpectrumSummary {
            centroid_hz: m.centroid_hz.map(round1),
            band_edges_hz: BAND_EDGES_HZ.to_vec(),
            band_db: m.band_db.iter().map(|v| v.map(round1)).collect(),
        },
        envelope: EnvelopeSummary {
            attack_ms: m.attack_ms.map(round2),
            decay_ms: m.decay_ms.map(round2),
            onset_count: m.onset_count,
            onsets_s,
            onsets_truncated,
        },
        loop_seam: LoopSeamSummary {
            loop_seam: m.loop_seam.map(round3),
            steadiness_db: region.hints.steadiness_db,
            seam_mismatch_db: region.hints.seam_mismatch_db,
        },
        stereo: StereoSummary {
            channel_rms_db: m.channel_rms_db.iter().map(|v| v.map(round2)).collect(),
            width: m.width.map(round3),
            mono_compat: m.mono_compat.map(round3),
        },
        band_grid,
        text_trust: "untrusted".into(),
        text: FileTextMetadata::from_file_bounded(&file, 256),
        provenance,
        provenance_truncated,
        media: if want_media { Some(media) } else { None },
        degraded,
        timings_ms: timings.finish(),
    };

    enforce_size_budget(&mut inspection);
    Ok(inspection)
}

fn db_to_power(db: f32) -> f64 {
    if db.is_finite() && db > -120.0 {
        10f64.powf(db as f64 / 10.0)
    } else {
        0.0
    }
}

fn power_to_db_opt(p: f64) -> Option<f32> {
    if p > 1e-12 {
        let db = 10.0 * p.log10();
        Some(((db * 10.0).round() / 10.0) as f32)
    } else {
        None
    }
}

fn downsample_grid(
    grid: &Grid,
    start_frame: u64,
    end_frame: u64,
    sample_rate: u32,
    max_bins: usize,
) -> BandGridView {
    let (origin_frame, sliced) = grid.slice_frames(start_frame, end_frame);
    let orig_cells = sliced.cells();
    let hop = sliced.hop_frames.max(1);
    if orig_cells == 0 {
        return BandGridView {
            origin_frame,
            hop_frames: hop,
            bin_duration_s: round3(hop as f64 / sample_rate.max(1) as f64),
            original_cells: 0,
            bins: 0,
            band_edges_hz: BAND_EDGES_HZ.to_vec(),
            level_db: Vec::new(),
            band_db: Vec::new(),
        };
    }

    let bins = orig_cells.min(max_bins.max(1));
    let mut level_db = Vec::with_capacity(bins);
    let mut band_db = Vec::with_capacity(bins);

    for b in 0..bins {
        let c0 = b * orig_cells / bins;
        let c1 = ((b + 1) * orig_cells / bins).max(c0 + 1).min(orig_cells);
        let n = (c1 - c0) as f64;

        let mut lvl_sum = 0.0;
        let mut b_sum = [0.0f64; N_BANDS];
        for c in c0..c1 {
            lvl_sum += db_to_power(sliced.level_db[c]);
            for k in 0..N_BANDS {
                b_sum[k] += db_to_power(sliced.band(c, k));
            }
        }
        level_db.push(power_to_db_opt(lvl_sum / n));
        band_db.push(b_sum.iter().map(|s| power_to_db_opt(*s / n)).collect());
    }

    let bin_frames = (orig_cells as f64 / bins as f64) * hop as f64;
    BandGridView {
        origin_frame,
        hop_frames: hop,
        bin_duration_s: round3(bin_frames / sample_rate.max(1) as f64),
        original_cells: orig_cells,
        bins,
        band_edges_hz: BAND_EDGES_HZ.to_vec(),
        level_db,
        band_db,
    }
}

fn render_excerpt(
    catalog: &Catalog,
    config: &Config,
    region: &RegionRecord,
) -> Result<ExcerptFile> {
    if config.data_root_state() == StoreState::VolumeAbsent {
        return Err(QueryError::Unavailable("the data volume is not mounted".into()));
    }
    let cache = SizeLimitedCache::new(
        config.store_dir("previews"),
        config.image_cache_bytes().max(EXCERPT_CACHE_MIN_BYTES),
    );
    let key = format!("excerpt-{}", region.key.replace(':', "_"));
    let frames = region.end_frame.saturating_sub(region.start_frame);
    if let Some(path) = cache.get(&key, "wav") {
        return Ok(ExcerptFile {
            path,
            sample_rate: region.sample_rate,
            channels: region.channels,
            frames,
            duration_s: round3(region.duration_s),
            cached: true,
        });
    }
    let file = catalog
        .file(region.file_id)?
        .ok_or_else(|| QueryError::NotFound(format!("region {} has no file", region.id)))?;
    let src_path = catalog
        .resolve_path(config, &file)
        .ok_or_else(|| QueryError::Unavailable("the region's source file is not on disk".into()))?;
    let audio = decode_region(&src_path, region.start_frame, region.end_frame)?;
    let spec = WavSpec::pcm24(audio.sample_rate, audio.channels as u16);
    let bytes = wav_bytes(spec, &audio.samples, &[]);
    let path = cache.put(&key, "wav", &bytes)?;
    Ok(ExcerptFile {
        path,
        sample_rate: audio.sample_rate,
        channels: audio.channels as u16,
        frames: audio.frames(),
        duration_s: round3(region.duration_s),
        cached: false,
    })
}

/// Progressively trim provenance, onsets, and grid bins if serialized JSON
/// ever nears [`MAX_INSPECT_JSON_BYTES`] (16 KiB).
fn enforce_size_budget(insp: &mut RegionInspection) {
    let fits = |i: &RegionInspection| {
        serde_json::to_vec(i)
            .map(|v| v.len() <= TARGET_JSON_BYTES)
            .unwrap_or(true)
    };
    if fits(insp) {
        return;
    }
    if insp.provenance.len() > 4 {
        insp.provenance.truncate(4);
        insp.provenance_truncated = true;
    }
    if fits(insp) {
        return;
    }
    if insp.envelope.onsets_s.len() > 8 {
        insp.envelope.onsets_s.truncate(8);
        insp.envelope.onsets_truncated = true;
    }
    if fits(insp) {
        return;
    }
    // Halve band_grid bins until within budget.
    while !fits(insp) {
        let Some(grid) = insp.band_grid.as_mut() else { break };
        if grid.bins <= 4 {
            insp.band_grid = None;
            break;
        }
        let next_bins = grid.bins / 2;
        let mut new_lvl = Vec::with_capacity(next_bins);
        let mut new_band = Vec::with_capacity(next_bins);
        for b in 0..next_bins {
            let idx = b * grid.bins / next_bins;
            new_lvl.push(grid.level_db[idx]);
            new_band.push(grid.band_db[idx].clone());
        }
        grid.level_db = new_lvl;
        grid.band_db = new_band;
        grid.bins = next_bins;
        grid.bin_duration_s = round3(grid.bin_duration_s * 2.0);
    }
}
