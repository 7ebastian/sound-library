//! Similarity search by catalog region or external local reference clip (R6).
//!
//! - Accepts either a catalog region key OR an external local audio file +
//!   optional frame/second interval analysed on the fly without importing into
//!   the catalog.
//! - Combines vector cosine similarity (using stored shard rows for catalog
//!   regions with no worker needed, or embedding an external clip on demand)
//!   with normalised acoustic descriptors weighted by [`SimilarFocus`] (rhythm,
//!   texture, spectral balance, or balanced).
//! - Excludes the reference region itself and overlapping windows of the same
//!   source file from the first page (R6, U5 test #6).

use crate::exclude::{
    apply_exclusions, find_lexical_excluded_files, Excludable, ExclusionConfig, ExclusionReport,
};
use crate::fuse::QueryFilters;
use crate::store::{
    acoustic_similarity, decode_cursor, diversify_by_family, encode_cursor, fingerprint_str,
    load_eligible_regions, load_files_by_ids, load_regions_by_keys, merge_same_file_overlaps,
    AcousticSimBreakdown, LoadedVectors, Rankable,
};
use crate::{
    build_region_hit, round3, spans_overlap, with_settled_catalog, AuditionStatus,
    CompactMeasurements, Evidence, EvidenceKind, MatchReason, Paging, QueryError, RegionHit,
    Result, ScoreBreakdown, SemanticStatus, SemanticSummary, source_family,
};
use serde::{Deserialize, Serialize};
use sl_catalog::{Catalog, RegionRecord};
use sl_core::{Config, Coverage, Degraded, Timings};
use sl_dsp::decode::{decode_region_with, Decoder};
use sl_dsp::resample::{resample_mono, to_mono};
use sl_dsp::measure;
use sl_vector::{ModelIdentity, WorkerError, WorkerLauncher};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

const RRF_K: f64 = 60.0;
const OVERLAP_MERGE_FRACTION: f64 = 0.25;

fn default_limit() -> usize {
    10
}

/// An external local audio clip analysed on the fly without touching the catalog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExternalClip {
    pub path: PathBuf,
    #[serde(default)]
    pub start_frame: Option<u64>,
    #[serde(default)]
    pub end_frame: Option<u64>,
    #[serde(default)]
    pub start_s: Option<f64>,
    #[serde(default)]
    pub end_s: Option<f64>,
}

/// Reference target for [`find_similar`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SimilarTarget {
    Region { key: String },
    ExternalClip(ExternalClip),
}

/// Emphasis preset for similarity scoring (R6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SimilarFocus {
    #[default]
    Balanced,
    Rhythm,
    Texture,
    SpectralBalance,
}

/// Explicit relative weights for semantic vs acoustic similarity dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct FocusWeights {
    pub semantic: f64,
    pub rhythm: f64,
    pub texture: f64,
    pub spectral_balance: f64,
}

impl SimilarFocus {
    pub fn weights(self) -> FocusWeights {
        match self {
            SimilarFocus::Balanced => FocusWeights {
                semantic: 1.2,
                rhythm: 0.4,
                texture: 0.4,
                spectral_balance: 0.4,
            },
            SimilarFocus::Rhythm => FocusWeights {
                semantic: 0.5,
                rhythm: 1.6,
                texture: 0.2,
                spectral_balance: 0.2,
            },
            SimilarFocus::Texture => FocusWeights {
                semantic: 0.5,
                rhythm: 0.2,
                texture: 1.6,
                spectral_balance: 0.3,
            },
            SimilarFocus::SpectralBalance => FocusWeights {
                semantic: 0.5,
                rhythm: 0.2,
                texture: 0.2,
                spectral_balance: 1.6,
            },
        }
    }
}

/// Similarity search request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimilarRequest {
    pub target: SimilarTarget,
    #[serde(default)]
    pub focus: SimilarFocus,
    /// Optional explicit weight override (overrides `focus` preset when present).
    #[serde(default)]
    pub weights: Option<FocusWeights>,
    #[serde(default)]
    pub library: Option<String>,
    #[serde(default)]
    pub filters: QueryFilters,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub preserve_variants: bool,
    #[serde(default)]
    pub max_per_family: Option<usize>,
    /// Allow overlapping windows from the same file as a catalog target (default false).
    #[serde(default)]
    pub include_same_file_overlaps: bool,
    #[serde(default)]
    pub start_worker: bool,
    #[serde(default)]
    pub no_semantic: bool,
    #[serde(default)]
    pub exclusion_config: ExclusionConfig,
}

impl SimilarRequest {
    pub fn for_region(key: impl Into<String>) -> Self {
        SimilarRequest {
            target: SimilarTarget::Region { key: key.into() },
            focus: SimilarFocus::Balanced,
            weights: None,
            library: None,
            filters: QueryFilters::default(),
            exclude: Vec::new(),
            limit: default_limit(),
            cursor: None,
            preserve_variants: false,
            max_per_family: None,
            include_same_file_overlaps: false,
            start_worker: false,
            no_semantic: false,
            exclusion_config: ExclusionConfig::default(),
        }
    }

    pub fn for_external_clip(clip: ExternalClip) -> Self {
        SimilarRequest {
            target: SimilarTarget::ExternalClip(clip),
            ..Self::for_region("")
        }
    }
}

/// Summary of the reference target analysed for similarity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReferenceSummary {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region_key: Option<String>,
    pub start_frame: u64,
    pub end_frame: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub duration_s: f64,
    pub imported_into_catalog: bool,
    pub measurements: CompactMeasurements,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimilarResponse {
    pub reference: ReferenceSummary,
    pub focus: SimilarFocus,
    pub results: Vec<RegionHit>,
    pub same_file_overlaps_excluded: u64,
    pub exclusions: ExclusionReport,
    pub paging: Paging,
    pub coverage: Coverage,
    pub degraded: Vec<Degraded>,
    pub timings_ms: BTreeMap<String, f64>,
    pub semantic: SemanticSummary,
}

struct SimilarCandidate {
    region: RegionRecord,
    file_id: i64,
    family: String,
    semantic_cosine: Option<f64>,
    semantic_rank: Option<usize>,
    acoustic: AcousticSimBreakdown,
    acoustic_rank: usize,
    fused_score: f64,
    exclusion_penalty: Option<f64>,
    exclusion_note: Option<(String, f32)>,
    merged_overlaps: u32,
}

impl Excludable for SimilarCandidate {
    fn file_id(&self) -> i64 {
        self.file_id
    }
    fn region_key(&self) -> &str {
        &self.region.key
    }
    fn score(&self) -> f64 {
        self.fused_score
    }
    fn set_score(&mut self, score: f64) {
        self.fused_score = score;
    }
    fn mark_demoted(&mut self, penalty: f64, phrase: &str, cosine: f32) {
        self.exclusion_penalty = Some(penalty);
        self.exclusion_note = Some((phrase.to_string(), cosine));
    }
}

impl Rankable for SimilarCandidate {
    fn file_id(&self) -> i64 {
        self.file_id
    }
    fn span(&self) -> (u64, u64) {
        (self.region.start_frame, self.region.end_frame)
    }
    fn family(&self) -> &str {
        &self.family
    }
    fn add_merged_overlap(&mut self) {
        self.merged_overlaps += 1;
    }
}

fn similar_fingerprint(req: &SimilarRequest) -> String {
    let key = serde_json::json!({
        "target": req.target,
        "focus": req.focus,
        "weights": req.weights,
        "library": req.library,
        "filters": req.filters,
        "exclude": req.exclude,
        "preserve_variants": req.preserve_variants,
        "max_per_family": req.max_per_family,
        "include_same_file_overlaps": req.include_same_file_overlaps,
        "no_semantic": req.no_semantic,
    });
    fingerprint_str(&key.to_string())
}

/// Open the catalog with [`Catalog::open_settled`] (retrying via `open_existing`
/// if invalidated) and run [`find_similar`].
pub fn find_similar_at(
    config: &Config,
    req: &SimilarRequest,
    worker: Option<&WorkerLauncher>,
) -> Result<SimilarResponse> {
    let open_t = Instant::now();
    let mut catalog_open_ms = 0.0;
    let mut resp = with_settled_catalog(&config.catalog_path(), |catalog| {
        catalog_open_ms = open_t.elapsed().as_secs_f64() * 1000.0;
        find_similar(catalog, config, req, worker)
    })?;
    resp.timings_ms
        .insert("catalog_open".into(), round3(catalog_open_ms));
    Ok(resp)
}

/// Find catalog regions similar to a catalog region or an external local audio clip.
pub fn find_similar(
    catalog: &Catalog,
    config: &Config,
    req: &SimilarRequest,
    worker: Option<&WorkerLauncher>,
) -> Result<SimilarResponse> {
    let mut timings = Timings::new();
    let limit = if req.limit == 0 { 10 } else { req.limit.clamp(1, 100) };
    let fingerprint = similar_fingerprint(req);
    let offset = match req.cursor.as_deref() {
        Some(c) => decode_cursor(c, &fingerprint)?,
        None => 0,
    };
    let weights = req.weights.unwrap_or_else(|| req.focus.weights());
    let clean_excludes: Vec<String> = req
        .exclude
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    let mut degraded: Vec<Degraded> = Vec::new();
    let vectors = timings.stage("vector_load", || {
        LoadedVectors::load(config, req.library.as_deref())
    });
    degraded.extend(vectors.degraded.clone());

    // 1. Resolve reference measurement, optional vector, and same-file span.
    let mut ref_region_key: Option<String> = None;
    let mut ref_file_id: Option<i64> = None;
    let mut ref_span: Option<(u64, u64)> = None;
    let mut ref_vector: Option<(Vec<f32>, Option<ModelIdentity>, Option<String>)> = None;
    let mut semantic_summary = if req.no_semantic {
        SemanticSummary::disabled()
    } else {
        SemanticSummary::unavailable("no_vectors")
    };

    let (ref_measurement, reference_summary) = match &req.target {
        SimilarTarget::Region { key } => {
            let region = timings
                .stage("reference", || catalog.region_by_key(key))?
                .ok_or_else(|| QueryError::NotFound(format!("no catalog region with key '{key}'")))?;
            ref_region_key = Some(region.key.clone());
            ref_file_id = Some(region.file_id);
            ref_span = Some((region.start_frame, region.end_frame));

            if !req.no_semantic {
                if let Some((shard, vec)) = vectors.vector_for_key(&region.key) {
                    ref_vector = Some((vec.to_vec(), Some(shard.snapshot.identity.clone()), None));
                } else {
                    semantic_summary = SemanticSummary::unavailable("reference_not_embedded");
                    degraded.push(Degraded {
                        component: "vectors".into(),
                        reason: "reference_not_embedded".into(),
                        detail: Some(
                            "the reference region has no stored vector yet; ranking by measured acoustics"
                                .into(),
                        ),
                    });
                }
            }
            let summary = ReferenceSummary {
                kind: "catalog_region".into(),
                region_key: Some(region.key.clone()),
                start_frame: region.start_frame,
                end_frame: region.end_frame,
                sample_rate: region.sample_rate,
                channels: region.channels,
                duration_s: round3(region.duration_s),
                imported_into_catalog: false,
                measurements: CompactMeasurements::from_measurement(&region.measurement),
            };
            (region.measurement, summary)
        }
        SimilarTarget::ExternalClip(clip) => {
            if !clip.path.is_file() {
                return Err(QueryError::NotFound(format!(
                    "reference audio file does not exist: {}",
                    clip.path.display()
                )));
            }
            let (audio, start_frame, end_frame, m) = timings.stage("reference_analyze", || -> Result<_> {
                let mut dec = Decoder::open(&clip.path)?;
                let info = dec.info();
                let sr = info.sample_rate as f64;
                let start = clip
                    .start_frame
                    .or_else(|| clip.start_s.map(|s| (s.max(0.0) * sr).round() as u64))
                    .unwrap_or(0)
                    .min(info.frames);
                let end = clip
                    .end_frame
                    .or_else(|| clip.end_s.map(|s| (s.max(0.0) * sr).round() as u64))
                    .unwrap_or(info.frames)
                    .min(info.frames);
                if start >= end {
                    return Err(QueryError::InvalidRequest(format!(
                        "reference interval [{start}, {end}) is empty (file has {} frames)",
                        info.frames
                    )));
                }
                let buf = decode_region_with(&mut dec, start, end)?;
                let m = measure(&buf.samples, buf.channels, buf.sample_rate);
                Ok((buf, start, end, m))
            })?;

            if !req.no_semantic && !vectors.shards.is_empty() {
                if let Some(launcher) = worker {
                    let embed_res = timings.stage("reference_embed", || {
                        let mut client = if req.start_worker {
                            launcher.connect_or_start()?
                        } else {
                            launcher.connect()?
                        };
                        let info = client.info()?;
                        let mono = to_mono(&audio.samples, audio.channels);
                        let mut resampled = resample_mono(&mono, audio.sample_rate, info.sample_rate);
                        if resampled.len() > info.max_frames {
                            resampled.truncate(info.max_frames);
                        }
                        client.embed_audio(info.sample_rate, &[&resampled])
                    });
                    match embed_res {
                        Ok(emb) => {
                            ref_vector = Some((
                                emb.row(0).to_vec(),
                                Some(emb.identity.clone()),
                                Some(emb.device.clone()),
                            ));
                        }
                        Err(WorkerError::Unavailable { reason, detail }) => {
                            semantic_summary = SemanticSummary::unavailable(reason);
                            degraded.push(Degraded {
                                component: "worker".into(),
                                reason: reason.into(),
                                detail: Some(detail),
                            });
                        }
                        Err(e) => {
                            semantic_summary = SemanticSummary::unavailable("worker_error");
                            degraded.push(Degraded {
                                component: "worker".into(),
                                reason: "worker_error".into(),
                                detail: Some(e.to_string()),
                            });
                        }
                    }
                } else {
                    semantic_summary = SemanticSummary::unavailable("not_running");
                    degraded.push(Degraded {
                        component: "worker".into(),
                        reason: "not_running".into(),
                        detail: Some("no embedding worker running to embed the external clip; ranking by measured acoustics".into()),
                    });
                }
            } else if !req.no_semantic && vectors.shards.is_empty() {
                degraded.push(Degraded {
                    component: "vectors".into(),
                    reason: "not_embedded".into(),
                    detail: Some("no published vector shards exist yet; ranking by measured acoustics".into()),
                });
            }

            let summary = ReferenceSummary {
                kind: "external_clip".into(),
                region_key: None,
                start_frame,
                end_frame,
                sample_rate: audio.sample_rate,
                channels: audio.channels as u16,
                duration_s: round3(m.duration_s),
                imported_into_catalog: false,
                measurements: CompactMeasurements::from_measurement(&m),
            };
            (m, summary)
        }
    };

    // 2. Embed exclusion phrases if worker is available and exclusions requested.
    let mut exclude_vecs_owned: Vec<Vec<f32>> = Vec::new();
    if !clean_excludes.is_empty() && !req.no_semantic {
        if let Some(launcher) = worker {
            let texts: Vec<&str> = clean_excludes.iter().map(String::as_str).collect();
            let emb = timings.stage("exclude_embed", || {
                let mut client = if req.start_worker {
                    launcher.connect_or_start()?
                } else {
                    launcher.connect()?
                };
                client.embed_text(&texts)
            });
            if let Ok(e) = emb {
                for i in 0..e.count {
                    exclude_vecs_owned.push(e.row(i).to_vec());
                }
            }
        }
    }

    // 3. Gather candidate pool: eligible regions (filtered) and/or top vector hits.
    let candidate_depth = ((offset + limit) * 8).clamp(400, 3000);
    let mut region_pool: HashMap<String, RegionRecord> = HashMap::new();
    let eligible_keys: Option<HashSet<String>> = if req.filters.has_any() || req.library.is_some() {
        let regions = timings.stage("filter", || {
            load_eligible_regions(catalog, req.library.as_deref(), &req.filters, None)
        })?;
        let mut keys = HashSet::with_capacity(regions.len());
        for r in regions {
            keys.insert(r.key.clone());
            region_pool.insert(r.key.clone(), r);
        }
        Some(keys)
    } else {
        None
    };

    let mut semantic_hits: Vec<(String, f32)> = Vec::new();
    if let Some((qvec, identity, device)) = &ref_vector {
        let (hits, searched) = timings.stage("vector_search", || {
            vectors.search_matching(
                qvec,
                identity.as_ref(),
                candidate_depth,
                eligible_keys.as_ref(),
                &mut degraded,
            )
        })?;
        semantic_hits = hits;
        semantic_summary = SemanticSummary {
            status: if searched > 0 {
                SemanticStatus::Available
            } else {
                SemanticStatus::Unavailable
            },
            reason: if searched > 0 {
                None
            } else {
                Some("no_matching_vectors".into())
            },
            model: identity.as_ref().map(|i| i.model.clone()),
            checkpoint_sha256: identity.as_ref().map(|i| i.checkpoint_sha256.clone()),
            device: device.clone().or_else(|| Some("stored_shard".into())),
            vectors_searched: searched,
        };
    }

    // Load candidate regions into `region_pool`.
    if !semantic_hits.is_empty() {
        let missing: Vec<String> = semantic_hits
            .iter()
            .map(|(k, _)| k)
            .filter(|k| !region_pool.contains_key(*k))
            .cloned()
            .collect();
        if !missing.is_empty() {
            let extra = timings.stage("semantic_regions", || {
                load_regions_by_keys(catalog, &missing, req.library.as_deref(), &req.filters)
            })?;
            for r in extra {
                region_pool.insert(r.key.clone(), r);
            }
        }
    }
    // When semantic search did not run OR when focus heavily emphasises acoustics,
    // load all eligible regions across configured libraries so acoustically close
    // cross-library matches surface without single-library pool starvation.
    if region_pool.is_empty() || req.focus != SimilarFocus::Balanced {
        let extra = timings.stage("acoustic_pool", || {
            load_eligible_regions(catalog, req.library.as_deref(), &req.filters, None)
        })?;
        for r in extra {
            region_pool.entry(r.key.clone()).or_insert(r);
        }
    }

    // 4. Filter out the reference region itself and overlapping windows of the
    //    same source file (R6, U5 test #6).
    let mut same_file_overlaps_excluded = 0u64;
    let mut candidate_regions: Vec<RegionRecord> = Vec::with_capacity(region_pool.len());
    for (_, r) in region_pool {
        if ref_region_key.as_deref() == Some(r.key.as_str()) {
            continue;
        }
        if !req.include_same_file_overlaps {
            if let (Some(rfid), Some(rspan)) = (ref_file_id, ref_span) {
                if r.file_id == rfid && spans_overlap(rspan, (r.start_frame, r.end_frame), 0.0) {
                    same_file_overlaps_excluded += 1;
                    continue;
                }
            }
        }
        candidate_regions.push(r);
    }

    let file_ids: HashSet<i64> = candidate_regions.iter().map(|r| r.file_id).collect();
    let files = timings.stage("files", || load_files_by_ids(catalog, &file_ids))?;

    // 5. Score acoustic similarity and fuse with semantic rank.
    let semantic_map: HashMap<String, (usize, f64)> = semantic_hits
        .iter()
        .filter(|(k, _)| ref_region_key.as_deref() != Some(k.as_str()))
        .enumerate()
        .map(|(idx, (k, s))| (k.clone(), (idx + 1, *s as f64)))
        .collect();

    let mut scored_acoustic: Vec<(usize, AcousticSimBreakdown)> = timings.stage("acoustic", || {
        let mut v: Vec<(usize, AcousticSimBreakdown)> = candidate_regions
            .iter()
            .enumerate()
            .map(|(i, r)| (i, acoustic_similarity(&ref_measurement, &r.measurement, weights)))
            .collect();
        v.sort_by(|a, b| {
            b.1.combined
                .total_cmp(&a.1.combined)
                .then_with(|| candidate_regions[a.0].key.cmp(&candidate_regions[b.0].key))
        });
        v
    });
    let mut acoustic_rank_of: Vec<(usize, AcousticSimBreakdown)> =
        vec![(0, AcousticSimBreakdown::default()); candidate_regions.len()];
    for (rank0, (idx, breakdown)) in scored_acoustic.drain(..).enumerate() {
        acoustic_rank_of[idx] = (rank0 + 1, breakdown);
    }

    let acoustic_weight = (weights.rhythm + weights.texture + weights.spectral_balance).max(0.1);
    let mut fused: Vec<SimilarCandidate> = timings.stage("fuse", || {
        let mut out = Vec::with_capacity(candidate_regions.len());
        for (idx, region) in candidate_regions.into_iter().enumerate() {
            let Some(file) = files.get(&region.file_id) else { continue };
            let (aco_rank, aco) = acoustic_rank_of[idx];
            let sem = semantic_map.get(&region.key).copied();

            let mut score = acoustic_weight / (RRF_K + aco_rank as f64);
            // Blend direct acoustic closeness gently so close acoustic matches break RRF ties cleanly.
            score += 0.002 * aco.combined;
            if let Some((sem_rank, cos)) = sem {
                score += weights.semantic / (RRF_K + sem_rank as f64);
                score += 0.002 * cos.clamp(-1.0, 1.0);
            }

            out.push(SimilarCandidate {
                family: source_family(file),
                file_id: region.file_id,
                region,
                semantic_cosine: sem.map(|(_, c)| c),
                semantic_rank: sem.map(|(r, _)| r),
                acoustic: aco,
                acoustic_rank: aco_rank,
                fused_score: score,
                exclusion_penalty: None,
                exclusion_note: None,
                merged_overlaps: 0,
            });
        }
        sort_similar(&mut out);
        out
    });

    // 6. Optional exclusion pass.
    let exclusion_report = if !clean_excludes.is_empty() {
        let (surviving, report) = timings.stage("exclude", || -> Result<_> {
            let fts_excluded = find_lexical_excluded_files(catalog, &clean_excludes)?;
            let excl_refs: Vec<&[f32]> = exclude_vecs_owned.iter().map(|v| v.as_slice()).collect();
            let excl_opt = if excl_refs.is_empty() { None } else { Some(excl_refs.as_slice()) };
            let (mut surviving, report) = apply_exclusions(
                std::mem::take(&mut fused),
                &files,
                &clean_excludes,
                &fts_excluded,
                excl_opt,
                |key| vectors.vector_for_key(key).map(|(_, v)| v),
                req.exclusion_config,
            );
            sort_similar(&mut surviving);
            Ok((surviving, report))
        })?;
        fused = surviving;
        report
    } else {
        ExclusionReport::default()
    };

    // 7. Merge overlapping hits within each candidate file & diversify by source family.
    let ranked = timings.stage("diversify", || {
        let merged = merge_same_file_overlaps(fused, OVERLAP_MERGE_FRACTION);
        diversify_by_family(merged, req.preserve_variants, req.max_per_family.unwrap_or(1))
    });

    // 8. Cursor pagination.
    let total_candidates = ranked.len();
    let page_items: Vec<&SimilarCandidate> = ranked.iter().skip(offset).take(limit).collect();
    let returned = page_items.len();
    let has_more = offset + returned < total_candidates;
    let next_cursor = if has_more {
        Some(encode_cursor(offset + returned, &fingerprint))
    } else {
        None
    };

    let mut results = Vec::with_capacity(returned);
    for (i, cand) in page_items.into_iter().enumerate() {
        let Some(file) = files.get(&cand.file_id) else { continue };
        let mut reasons = Vec::new();
        if let Some(cos) = cand.semantic_cosine {
            reasons.push(MatchReason {
                kind: EvidenceKind::Embedding,
                signal: "vector_similarity".into(),
                detail: cand.semantic_rank.map(|r| format!("rank {r}")),
                score: Some(round3(cos)),
            });
        }
        reasons.push(MatchReason {
            kind: EvidenceKind::Measurement,
            signal: format!("acoustic_similarity:{:?}", req.focus).to_ascii_lowercase(),
            detail: Some(format!(
                "rhythm {}, texture {}, spectral {}",
                round3(cand.acoustic.rhythm),
                round3(cand.acoustic.texture),
                round3(cand.acoustic.spectral_balance)
            )),
            score: Some(round3(cand.acoustic.combined)),
        });
        if let Some((phrase, cos)) = &cand.exclusion_note {
            reasons.push(MatchReason {
                kind: EvidenceKind::Embedding,
                signal: "exclusion_demotion".into(),
                detail: Some(format!("demoted for similarity to '{phrase}'")),
                score: Some(round3(*cos as f64)),
            });
        }
        let evidence = Evidence {
            tag: req.filters.has_ucs(),
            measurement: true,
            embedding: cand.semantic_cosine.is_some(),
            audition: AuditionStatus::None,
        };
        let breakdown = ScoreBreakdown {
            fused: cand.fused_score,
            lexical_bm25: None,
            lexical_rank: None,
            semantic_cosine: cand.semantic_cosine,
            semantic_rank: cand.semantic_rank,
            acoustic_similarity: Some(cand.acoustic.combined),
            acoustic_rank: Some(cand.acoustic_rank),
            exclusion_penalty: cand.exclusion_penalty,
        };
        results.push(build_region_hit(
            offset + i + 1,
            &cand.region,
            file,
            cand.fused_score,
            breakdown,
            evidence,
            reasons,
            cand.merged_overlaps,
            cand.exclusion_penalty.is_some(),
        ));
    }

    let coverage = timings.stage("coverage", || catalog.coverage())?;
    if results.is_empty() {
        degraded.push(Degraded {
            component: "results".into(),
            reason: "no_similar_match".into(),
            detail: Some("no eligible regions remained after filters and overlap exclusion".into()),
        });
    }

    Ok(SimilarResponse {
        reference: reference_summary,
        focus: req.focus,
        results,
        same_file_overlaps_excluded,
        exclusions: exclusion_report,
        paging: Paging {
            limit,
            offset,
            returned,
            total_candidates,
            has_more,
            next_cursor,
        },
        coverage,
        degraded,
        timings_ms: timings.finish(),
        semantic: semantic_summary,
    })
}

fn sort_similar(list: &mut [SimilarCandidate]) {
    list.sort_by(|a, b| {
        b.fused_score
            .total_cmp(&a.fused_score)
            .then_with(|| {
                b.semantic_cosine
                    .unwrap_or(f64::NEG_INFINITY)
                    .total_cmp(&a.semantic_cosine.unwrap_or(f64::NEG_INFINITY))
            })
            .then_with(|| b.acoustic.combined.total_cmp(&a.acoustic.combined))
            .then_with(|| a.region.key.cmp(&b.region.key))
    });
}
