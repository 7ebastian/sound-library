//! Hybrid ranked query execution (R5, R7, R8, R9, R10, KTD7, AE1, AE2, AE3, AE6).
//!
//! Pipeline stages (each timed independently in `timings_ms`):
//! 1. `catalog_open` — settled lockless read (`Catalog::open_settled`), retrying
//!    via `open_existing` if invalidated by a concurrent writer.
//! 2. `filter` — pre-select eligible playable region pool when structural, UCS,
//!    or acoustic filters are active (KTD7).
//! 3. `lexical` — FTS5 BM25 search over playable entries and listed-only rows
//!    (with automatic `Any`-word fallback when `All` yields few playable hits).
//! 4. `text_embed` — embed positive query text and any exclusion phrases via
//!    the local worker; degrades cleanly when the worker is unavailable (AE6).
//! 5. `vector_load` & `vector_search` — load verified f16 shards (exact or saved
//!    USearch ANN), check checkpoint identity, and search the eligible pool.
//! 6. `acoustic` — score candidates against optional [`AcousticTarget`].
//! 7. `fuse` — reciprocal rank fusion of BM25, semantic, and acoustic ranks.
//! 8. `exclude` — separate lexical + semantic exclusion pass ([`crate::exclude`]).
//! 9. Overlap merge within the same file, source-family diversification
//!    (preserving explicitly requested variants), and deterministic cursor paging.

use crate::exclude::{
    apply_exclusions, find_lexical_excluded_files, Excludable, ExclusionConfig, ExclusionReport,
};
use crate::store::{
    acoustic_target_score, decode_cursor, diversify_by_family, encode_cursor, file_matches_ucs,
    fingerprint_str, load_eligible_regions, load_files_by_ids, load_regions_by_keys,
    load_regions_for_files, merge_same_file_overlaps, query_requests_variants, LoadedVectors,
    Rankable,
};
use crate::{
    build_region_hit, round1, round2, round3, with_settled_catalog, AuditionStatus, Evidence,
    EvidenceKind, FileTextMetadata, ListedOnlyHit, MatchReason, Paging, QueryError, RegionHit,
    Result, ScoreBreakdown, SemanticStatus, SemanticSummary, source_family,
};
use serde::{Deserialize, Serialize};
use sl_catalog::{Catalog, FileState, MatchMode, RegionRecord};
use sl_core::{Config, Coverage, Degraded, Timings};
use sl_dsp::RegionKind;
use sl_vector::{WorkerError, WorkerLauncher};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Instant;

const RRF_K: f64 = 60.0;
const WEIGHT_LEXICAL: f64 = 1.0;
const WEIGHT_SEMANTIC: f64 = 1.2;
const WEIGHT_ACOUSTIC: f64 = 0.8;
const OVERLAP_MERGE_FRACTION: f64 = 0.25;
const MAX_LISTED_ONLY_HITS: usize = 10;

fn default_limit() -> usize {
    10
}

/// Structural, UCS metadata, and measured acoustic filters applied before ranking (R5, KTD7).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueryFilters {
    /// UCS CatID prefix (case-insensitive, e.g. `"WATR"` or `"WATRTurb"`).
    #[serde(default)]
    pub cat_id: Option<String>,
    /// UCS Category substring (case-insensitive, e.g. `"WATER"`).
    #[serde(default)]
    pub category: Option<String>,
    /// UCS SubCategory substring (case-insensitive, e.g. `"TURBULENT"`).
    #[serde(default)]
    pub sub_category: Option<String>,
    /// Region kinds to include; empty means every kind.
    #[serde(default)]
    pub kinds: Vec<RegionKind>,
    #[serde(default)]
    pub min_duration_s: Option<f64>,
    #[serde(default)]
    pub max_duration_s: Option<f64>,
    #[serde(default)]
    pub min_lufs_i: Option<f64>,
    #[serde(default)]
    pub max_lufs_i: Option<f64>,
    #[serde(default)]
    pub min_rms_db: Option<f64>,
    #[serde(default)]
    pub max_rms_db: Option<f64>,
    #[serde(default)]
    pub min_energy_db: Option<f64>,
    #[serde(default)]
    pub max_energy_db: Option<f64>,
    #[serde(default)]
    pub min_true_peak_db: Option<f64>,
    #[serde(default)]
    pub max_true_peak_db: Option<f64>,
    #[serde(default)]
    pub min_centroid_hz: Option<f64>,
    #[serde(default)]
    pub max_centroid_hz: Option<f64>,
    #[serde(default)]
    pub min_loop_seam: Option<f64>,
    #[serde(default)]
    pub max_loop_seam: Option<f64>,
    #[serde(default)]
    pub min_attack_ms: Option<f64>,
    #[serde(default)]
    pub max_attack_ms: Option<f64>,
    #[serde(default)]
    pub min_decay_ms: Option<f64>,
    #[serde(default)]
    pub max_decay_ms: Option<f64>,
    #[serde(default)]
    pub min_onsets: Option<u32>,
    #[serde(default)]
    pub max_onsets: Option<u32>,
    #[serde(default)]
    pub min_width: Option<f64>,
    #[serde(default)]
    pub max_width: Option<f64>,
    #[serde(default)]
    pub min_mono_compat: Option<f64>,
    #[serde(default)]
    pub min_sample_rate: Option<u32>,
    #[serde(default)]
    pub min_channels: Option<u16>,
    #[serde(default)]
    pub max_channels: Option<u16>,
}

impl QueryFilters {
    pub fn has_ucs(&self) -> bool {
        self.cat_id.is_some() || self.category.is_some() || self.sub_category.is_some()
    }

    pub fn has_acoustic(&self) -> bool {
        self.min_duration_s.is_some()
            || self.max_duration_s.is_some()
            || self.min_lufs_i.is_some()
            || self.max_lufs_i.is_some()
            || self.min_rms_db.is_some()
            || self.max_rms_db.is_some()
            || self.min_energy_db.is_some()
            || self.max_energy_db.is_some()
            || self.min_true_peak_db.is_some()
            || self.max_true_peak_db.is_some()
            || self.min_centroid_hz.is_some()
            || self.max_centroid_hz.is_some()
            || self.min_loop_seam.is_some()
            || self.max_loop_seam.is_some()
            || self.min_attack_ms.is_some()
            || self.max_attack_ms.is_some()
            || self.min_decay_ms.is_some()
            || self.max_decay_ms.is_some()
            || self.min_onsets.is_some()
            || self.max_onsets.is_some()
            || self.min_width.is_some()
            || self.max_width.is_some()
            || self.min_mono_compat.is_some()
            || self.min_sample_rate.is_some()
            || self.min_channels.is_some()
            || self.max_channels.is_some()
    }

    pub fn has_any(&self) -> bool {
        self.has_ucs() || self.has_acoustic() || !self.kinds.is_empty()
    }
}

/// Optional acoustic preferences that participate in reciprocal rank fusion.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AcousticTarget {
    #[serde(default)]
    pub centroid_hz: Option<f64>,
    #[serde(default)]
    pub lufs_i: Option<f64>,
    #[serde(default)]
    pub attack_ms: Option<f64>,
    #[serde(default)]
    pub decay_ms: Option<f64>,
    #[serde(default)]
    pub loop_seam: Option<f64>,
    #[serde(default)]
    pub crest_db: Option<f64>,
    #[serde(default)]
    pub width: Option<f64>,
    #[serde(default)]
    pub prefer_steady: bool,
    #[serde(default)]
    pub prefer_transient: bool,
}

impl AcousticTarget {
    pub fn is_active(&self) -> bool {
        self.centroid_hz.is_some()
            || self.lufs_i.is_some()
            || self.attack_ms.is_some()
            || self.decay_ms.is_some()
            || self.loop_seam.is_some()
            || self.crest_db.is_some()
            || self.width.is_some()
            || self.prefer_steady
            || self.prefer_transient
    }
}

/// Full specification of a hybrid query.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueryRequest {
    /// Free-text query used for both FTS5 lexical search and semantic embedding.
    #[serde(default)]
    pub text: Option<String>,
    /// Match any lexical word instead of requiring all words first.
    #[serde(default)]
    pub match_any: bool,
    /// Phrases excluded in a separate pass (lexical removal + semantic penalty).
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Restrict search to one library id.
    #[serde(default)]
    pub library: Option<String>,
    /// Pre-ranking UCS, kind, and measured acoustic filters.
    #[serde(default)]
    pub filters: QueryFilters,
    /// Optional acoustic preferences to fuse into ranking.
    #[serde(default)]
    pub acoustic_target: Option<AcousticTarget>,
    /// Page size (default 10, clamped to 1..=100).
    #[serde(default = "default_limit")]
    pub limit: usize,
    /// Continuation cursor returned by a previous page.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Preserve multiple takes/variants from the same source family on one page.
    #[serde(default)]
    pub preserve_variants: bool,
    /// Maximum hits per source family per diversification round (default 1).
    #[serde(default)]
    pub max_per_family: Option<usize>,
    /// Start the embedding worker on demand if it is not running yet.
    #[serde(default)]
    pub start_worker: bool,
    /// Skip semantic search entirely (lexical + acoustic only).
    #[serde(default)]
    pub no_semantic: bool,
    /// Tuning overrides for the exclusion pass.
    #[serde(default)]
    pub exclusion_config: ExclusionConfig,
}

/// Full output of a hybrid query.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryResponse {
    pub results: Vec<RegionHit>,
    pub listed_only: Vec<ListedOnlyHit>,
    pub exclusions: ExclusionReport,
    pub paging: Paging,
    pub coverage: Coverage,
    pub degraded: Vec<Degraded>,
    pub timings_ms: BTreeMap<String, f64>,
    pub semantic: SemanticSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lexical_mode: Option<String>,
}

struct FusedCandidate {
    region: RegionRecord,
    file_id: i64,
    family: String,
    lexical_bm25: Option<f64>,
    lexical_rank: Option<usize>,
    lexical_match_kind: Option<&'static str>,
    semantic_cosine: Option<f64>,
    semantic_rank: Option<usize>,
    acoustic_sim: Option<f64>,
    acoustic_rank: Option<usize>,
    fused_score: f64,
    exclusion_penalty: Option<f64>,
    exclusion_note: Option<(String, f32)>,
    merged_overlaps: u32,
}

impl Excludable for FusedCandidate {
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

impl Rankable for FusedCandidate {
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

fn query_fingerprint(req: &QueryRequest) -> String {
    let key = serde_json::json!({
        "text": req.text.as_deref().map(str::trim),
        "match_any": req.match_any,
        "exclude": req.exclude,
        "library": req.library,
        "filters": req.filters,
        "acoustic_target": req.acoustic_target,
        "preserve_variants": req.preserve_variants,
        "max_per_family": req.max_per_family,
        "no_semantic": req.no_semantic,
    });
    fingerprint_str(&key.to_string())
}

/// Open the catalog using [`Catalog::open_settled`] (retrying via
/// [`Catalog::open_existing`] if a writer invalidated the settled read) and
/// run [`execute_query`].
pub fn execute_query_at(
    config: &Config,
    req: &QueryRequest,
    worker: Option<&WorkerLauncher>,
) -> Result<QueryResponse> {
    let open_t = Instant::now();
    let mut catalog_open_ms = 0.0;
    let mut resp = with_settled_catalog(&config.catalog_path(), |catalog| {
        catalog_open_ms = open_t.elapsed().as_secs_f64() * 1000.0;
        execute_query(catalog, config, req, worker)
    })?;
    resp.timings_ms
        .insert("catalog_open".into(), round3(catalog_open_ms));
    Ok(resp)
}

/// Run a hybrid query against an open [`Catalog`].
pub fn execute_query(
    catalog: &Catalog,
    config: &Config,
    req: &QueryRequest,
    worker: Option<&WorkerLauncher>,
) -> Result<QueryResponse> {
    let mut timings = Timings::new();
    let limit = if req.limit == 0 { 10 } else { req.limit.clamp(1, 100) };
    let fingerprint = query_fingerprint(req);
    let offset = match req.cursor.as_deref() {
        Some(c) => decode_cursor(c, &fingerprint)?,
        None => 0,
    };

    let text = req
        .text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let clean_excludes: Vec<String> = req
        .exclude
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    if text.is_none() && !req.filters.has_any() && req.acoustic_target.as_ref().is_none_or(|t| !t.is_active()) {
        return Err(QueryError::InvalidRequest(
            "provide query text, at least one filter, or an acoustic target".into(),
        ));
    }

    let mut degraded: Vec<Degraded> = Vec::new();
    let candidate_depth = ((offset + limit) * 6).clamp(300, 3000);

    // 1. Pre-select eligible pool when filters are active or when there is no text query.
    let has_filters = req.filters.has_any() || req.library.is_some();
    let mut region_pool: HashMap<String, RegionRecord> = HashMap::new();
    let eligible_keys: Option<HashSet<String>> = if has_filters || text.is_none() {
        let regions = timings.stage("filter", || {
            let cap = if text.is_none() { Some(candidate_depth.max(1000)) } else { None };
            load_eligible_regions(catalog, req.library.as_deref(), &req.filters, cap)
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

    // 2. Lexical stage (FTS5 over playable files AND listed-only entries).
    let mut lexical_file_scores: HashMap<i64, (f64, &'static str)> = HashMap::new();
    let mut lexical_file_order: Vec<i64> = Vec::new();
    let mut listed_only: Vec<ListedOnlyHit> = Vec::new();
    let mut lexical_mode: Option<String> = None;

    if let Some(qtext) = text {
        timings.stage("lexical", || -> Result<()> {
            let primary_mode = if req.match_any { MatchMode::Any } else { MatchMode::All };
            let primary_label = if primary_mode == MatchMode::All { "all_words" } else { "any_word" };
            let mut seen_listed: HashSet<i64> = HashSet::new();

            let primary_hits = catalog.search_text(qtext, primary_mode, candidate_depth, 0)?;
            for hit in primary_hits {
                if !file_matches_ucs(&hit.file, req.library.as_deref(), &req.filters) {
                    continue;
                }
                if hit.file.state == FileState::Listed {
                    if listed_only.len() < MAX_LISTED_ONLY_HITS && seen_listed.insert(hit.file.id) {
                        listed_only.push(ListedOnlyHit {
                            file_id: hit.file.id,
                            library: hit.file.library_id.clone(),
                            state: hit.file.state.as_str().to_string(),
                            playable: false,
                            listed_only: true,
                            score: round3(hit.score),
                            evidence: Evidence {
                                tag: true,
                                measurement: false,
                                embedding: false,
                                audition: AuditionStatus::None,
                            },
                            text_trust: "untrusted".into(),
                            text: FileTextMetadata::from_file(&hit.file),
                        });
                    }
                } else if hit.file.state.is_playable() {
                    if lexical_file_scores
                        .insert(hit.file.id, (hit.score, primary_label))
                        .is_none()
                    {
                        lexical_file_order.push(hit.file.id);
                    }
                }
            }

            // Fallback to MatchMode::Any when All yielded few playable hits (crucial for AE1
            // where the exact phrase may only exist on a listed-only spreadsheet row).
            if primary_mode == MatchMode::All && lexical_file_order.len() < limit.max(20) {
                let any_hits = catalog.search_text(qtext, MatchMode::Any, candidate_depth, 0)?;
                let mut added_any = false;
                for hit in any_hits {
                    if !file_matches_ucs(&hit.file, req.library.as_deref(), &req.filters) {
                        continue;
                    }
                    if hit.file.state == FileState::Listed {
                        if listed_only.len() < MAX_LISTED_ONLY_HITS && seen_listed.insert(hit.file.id) {
                            listed_only.push(ListedOnlyHit {
                                file_id: hit.file.id,
                                library: hit.file.library_id.clone(),
                                state: hit.file.state.as_str().to_string(),
                                playable: false,
                                listed_only: true,
                                score: round3(hit.score),
                                evidence: Evidence {
                                    tag: true,
                                    measurement: false,
                                    embedding: false,
                                    audition: AuditionStatus::None,
                                },
                                text_trust: "untrusted".into(),
                                text: FileTextMetadata::from_file(&hit.file),
                            });
                        }
                    } else if hit.file.state.is_playable()
                        && !lexical_file_scores.contains_key(&hit.file.id)
                    {
                        // Discount fallback Any-word BM25 slightly behind All-word hits.
                        lexical_file_scores.insert(hit.file.id, (hit.score * 0.65, "any_word"));
                        lexical_file_order.push(hit.file.id);
                        added_any = true;
                    }
                }
                lexical_mode = Some(if added_any && !lexical_file_order.is_empty() {
                    if lexical_file_scores.values().any(|(_, m)| *m == "all_words") {
                        "all_with_any_fallback".into()
                    } else {
                        "any_word".into()
                    }
                } else {
                    primary_label.into()
                });
            } else {
                lexical_mode = Some(primary_label.into());
            }
            Ok(())
        })?;

        // Attach regions for lexically matched files when we did not already load the whole filtered pool.
        if eligible_keys.is_none() && !lexical_file_order.is_empty() {
            let regions = timings.stage("lexical_regions", || {
                load_regions_for_files(
                    catalog,
                    &lexical_file_order,
                    req.library.as_deref(),
                    &req.filters,
                )
            })?;
            for r in regions {
                region_pool.insert(r.key.clone(), r);
            }
        }
    }

    // 3. Semantic stage (text embedding + shard vector search), with graceful degradation (AE6).
    let mut semantic_summary = if req.no_semantic {
        SemanticSummary::disabled()
    } else if text.is_none() {
        SemanticSummary::not_requested()
    } else {
        SemanticSummary::unavailable("not_configured")
    };
    let mut loaded_vectors: Option<LoadedVectors> = None;
    let mut semantic_hits: Vec<(String, f32)> = Vec::new();
    let mut exclude_vecs_owned: Vec<Vec<f32>> = Vec::new();

    if let Some(qtext) = text {
        if !req.no_semantic {
            let vectors = timings.stage("vector_load", || {
                LoadedVectors::load(config, req.library.as_deref())
            });
            degraded.extend(vectors.degraded.clone());

            if vectors.shards.is_empty() {
                semantic_summary = SemanticSummary::unavailable("no_vectors");
                degraded.push(Degraded {
                    component: "vectors".into(),
                    reason: "not_embedded".into(),
                    detail: Some("no published vector shards exist yet; run `sound-library embed`".into()),
                });
            } else if let Some(launcher) = worker {
                let connect_res = timings.stage("text_embed", || {
                    let mut client = if req.start_worker {
                        launcher.connect_or_start()?
                    } else {
                        launcher.connect()?
                    };
                    let mut texts: Vec<&str> = Vec::with_capacity(1 + clean_excludes.len());
                    texts.push(qtext);
                    for ex in &clean_excludes {
                        texts.push(ex.as_str());
                    }
                    client.embed_text(&texts)
                });
                match connect_res {
                    Ok(embeddings) => {
                        let query_vec = embeddings.row(0).to_vec();
                        for i in 1..embeddings.count {
                            exclude_vecs_owned.push(embeddings.row(i).to_vec());
                        }
                        let (hits, searched) = timings.stage("vector_search", || {
                            vectors.search_matching(
                                &query_vec,
                                Some(&embeddings.identity),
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
                            model: Some(embeddings.identity.model.clone()),
                            checkpoint_sha256: Some(embeddings.identity.checkpoint_sha256.clone()),
                            device: Some(embeddings.device.clone()),
                            vectors_searched: searched,
                        };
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
                    detail: Some("no embedding worker socket configured or running".into()),
                });
            }

            // Load any semantic hit regions that are not yet in `region_pool`.
            if !semantic_hits.is_empty() {
                let missing_keys: Vec<String> = semantic_hits
                    .iter()
                    .map(|(k, _)| k)
                    .filter(|k| !region_pool.contains_key(*k))
                    .cloned()
                    .collect();
                if !missing_keys.is_empty() {
                    let extra = timings.stage("semantic_regions", || {
                        load_regions_by_keys(
                            catalog,
                            &missing_keys,
                            req.library.as_deref(),
                            &req.filters,
                        )
                    })?;
                    for r in extra {
                        region_pool.insert(r.key.clone(), r);
                    }
                }
            }
            loaded_vectors = Some(vectors);
        }
    }

    // 4. Collect the candidate universe and load their FileRecords in one batch.
    let mut candidate_keys: Vec<String> = Vec::new();
    let mut seen_cands: HashSet<String> = HashSet::new();

    if text.is_some() {
        // Regions belonging to lexically matched files (and passing filters).
        for (k, r) in &region_pool {
            if lexical_file_scores.contains_key(&r.file_id) && seen_cands.insert(k.clone()) {
                candidate_keys.push(k.clone());
            }
        }
        // Regions returned by semantic vector search (and passing filters).
        for (k, _) in &semantic_hits {
            if region_pool.contains_key(k) && seen_cands.insert(k.clone()) {
                candidate_keys.push(k.clone());
            }
        }
    } else {
        // Filter-only or acoustic-target-only query: every eligible region is a candidate.
        for k in region_pool.keys() {
            if seen_cands.insert(k.clone()) {
                candidate_keys.push(k.clone());
            }
        }
    }

    let file_ids: HashSet<i64> = candidate_keys
        .iter()
        .filter_map(|k| region_pool.get(k).map(|r| r.file_id))
        .collect();
    let files = timings.stage("files", || load_files_by_ids(catalog, &file_ids))?;

    // 5. Build per-signal rank maps and fuse with Reciprocal Rank Fusion (KTD7).
    let semantic_rank_map: HashMap<String, (usize, f64)> = semantic_hits
        .iter()
        .filter(|(k, _)| region_pool.contains_key(k))
        .enumerate()
        .map(|(idx, (k, score))| (k.clone(), (idx + 1, *score as f64)))
        .collect();

    // Assign file-level lexical ranks: FTS5 matches at the file level, so every
    // region in the same file shares that file's lexical rank. That prevents a
    // long file's many windows from drowning out subsequent files or biasing
    // earlier windows over a late matching moment (AE2).
    let mut lex_files: Vec<(i64, f64, &'static str)> = lexical_file_scores
        .iter()
        .map(|(&fid, &(bm25, kind))| (fid, bm25, kind))
        .collect();
    lex_files.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let lexical_file_rank: HashMap<i64, (usize, f64, &'static str)> = lex_files
        .into_iter()
        .enumerate()
        .map(|(idx, (fid, bm25, kind))| (fid, (idx + 1, bm25, kind)))
        .collect();
    let lexical_rank_map: HashMap<String, (usize, f64, &'static str)> = candidate_keys
        .iter()
        .filter_map(|k| {
            let r = region_pool.get(k)?;
            let &entry = lexical_file_rank.get(&r.file_id)?;
            Some((k.clone(), entry))
        })
        .collect();

    // Acoustic ranking stage.
    let acoustic_target = req.acoustic_target.as_ref().filter(|t| t.is_active());
    let acoustic_rank_map: HashMap<String, (usize, f64)> = timings.stage("acoustic", || {
        let mut scored: Vec<(String, f64)> = Vec::new();
        if let Some(target) = acoustic_target {
            for k in &candidate_keys {
                if let Some(r) = region_pool.get(k) {
                    if let Some(s) = acoustic_target_score(&r.measurement, target) {
                        scored.push((k.clone(), s));
                    }
                }
            }
        } else if req.filters.min_loop_seam.is_some() {
            for k in &candidate_keys {
                if let Some(r) = region_pool.get(k) {
                    if let Some(seam) = r.measurement.loop_seam {
                        scored.push((k.clone(), seam));
                    }
                }
            }
        }
        scored.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        scored
            .into_iter()
            .enumerate()
            .map(|(idx, (k, s))| (k, (idx + 1, s)))
            .collect()
    });

    let mut fused: Vec<FusedCandidate> = timings.stage("fuse", || {
        let mut out = Vec::with_capacity(candidate_keys.len());
        for k in &candidate_keys {
            let Some(region) = region_pool.get(k) else { continue };
            let Some(file) = files.get(&region.file_id) else { continue };
            let lex = lexical_rank_map.get(k).copied();
            let sem = semantic_rank_map.get(k).copied();
            let aco = acoustic_rank_map.get(k).copied();

            let mut score = 0.0;
            if let Some((rank, _, _)) = lex {
                score += WEIGHT_LEXICAL / (RRF_K + rank as f64);
            }
            if let Some((rank, _)) = sem {
                score += WEIGHT_SEMANTIC / (RRF_K + rank as f64);
            }
            if let Some((rank, _)) = aco {
                score += WEIGHT_ACOUSTIC / (RRF_K + rank as f64);
            }
            // Filter-only query with no text and no acoustic target: assign a
            // stable baseline score derived from measured energy/seam so
            // ordering is deterministic and non-zero.
            if score == 0.0 {
                let energy_hint = region
                    .measurement
                    .rms_db
                    .map(|d| ((d + 60.0) / 60.0).clamp(0.0, 1.0))
                    .unwrap_or(0.5);
                score = 0.001 + 0.0005 * energy_hint;
            }

            out.push(FusedCandidate {
                region: region.clone(),
                file_id: region.file_id,
                family: source_family(file),
                lexical_bm25: lex.map(|(_, bm25, _)| bm25),
                lexical_rank: lex.map(|(r, _, _)| r),
                lexical_match_kind: lex.map(|(_, _, kind)| kind),
                semantic_cosine: sem.map(|(_, c)| c),
                semantic_rank: sem.map(|(r, _)| r),
                acoustic_sim: aco.map(|(_, s)| s),
                acoustic_rank: aco.map(|(r, _)| r),
                fused_score: score,
                exclusion_penalty: None,
                exclusion_note: None,
                merged_overlaps: 0,
            });
        }
        sort_candidates(&mut out);
        out
    });

    // 6. Separate exclusion pass (R7, KTD7, AE3).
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
                |key| {
                    loaded_vectors
                        .as_ref()
                        .and_then(|lv| lv.vector_for_key(key))
                        .map(|(_, v)| v)
                },
                req.exclusion_config,
            );
            sort_candidates(&mut surviving);
            Ok((surviving, report))
        })?;
        fused = surviving;
        report
    } else {
        ExclusionReport::default()
    };

    // 7. Merge overlapping hits within the same file, then diversify by source family (KTD7).
    let preserve = req.preserve_variants || query_requests_variants(text);
    let max_per_family = req.max_per_family.unwrap_or(1);
    let ranked = timings.stage("diversify", || {
        let merged = merge_same_file_overlaps(fused, OVERLAP_MERGE_FRACTION);
        diversify_by_family(merged, preserve, max_per_family)
    });

    // 8. Cursor pagination with no repeats.
    let total_candidates = ranked.len();
    let page_items: Vec<&FusedCandidate> = ranked.iter().skip(offset).take(limit).collect();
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
        let (evidence, reasons) = build_evidence_and_reasons(cand, &req.filters);
        let breakdown = ScoreBreakdown {
            fused: cand.fused_score,
            lexical_bm25: cand.lexical_bm25,
            lexical_rank: cand.lexical_rank,
            semantic_cosine: cand.semantic_cosine,
            semantic_rank: cand.semantic_rank,
            acoustic_similarity: cand.acoustic_sim,
            acoustic_rank: cand.acoustic_rank,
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

    // 9. Coverage and honest degradation causes (R2, R8, AE1).
    let coverage = timings.stage("coverage", || catalog.coverage())?;
    if coverage.playable > coverage.analyzed {
        degraded.push(Degraded {
            component: "catalog".into(),
            reason: "unfinished_index".into(),
            detail: Some(format!(
                "{} playable file(s) have not been analysed into regions yet",
                coverage.playable - coverage.analyzed
            )),
        });
    }
    if results.is_empty() {
        if !listed_only.is_empty() {
            degraded.push(Degraded {
                component: "results".into(),
                reason: "listed_only_match".into(),
                detail: Some(format!(
                    "no playable regions matched; {} listed-only catalog entries matched without files on disk ({} playable of {} listed)",
                    listed_only.len(),
                    coverage.playable,
                    coverage.listed
                )),
            });
        } else if exclusion_report.lexical_removed > 0 {
            degraded.push(Degraded {
                component: "results".into(),
                reason: "excluded_all".into(),
                detail: Some(format!(
                    "all {} matching candidate region(s) were removed by exclusions",
                    exclusion_report.lexical_removed
                )),
            });
        } else if req.filters.has_any() {
            degraded.push(Degraded {
                component: "results".into(),
                reason: "filtered_out".into(),
                detail: Some("no playable regions satisfied the requested filters".into()),
            });
        } else {
            degraded.push(Degraded {
                component: "results".into(),
                reason: "no_match".into(),
                detail: Some("no playable regions matched the query".into()),
            });
        }
    }

    Ok(QueryResponse {
        results,
        listed_only,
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
        lexical_mode,
    })
}

fn sort_candidates(list: &mut [FusedCandidate]) {
    list.sort_by(|a, b| {
        b.fused_score
            .total_cmp(&a.fused_score)
            .then_with(|| {
                b.semantic_cosine
                    .unwrap_or(f64::NEG_INFINITY)
                    .total_cmp(&a.semantic_cosine.unwrap_or(f64::NEG_INFINITY))
            })
            .then_with(|| {
                b.lexical_bm25
                    .unwrap_or(f64::NEG_INFINITY)
                    .total_cmp(&a.lexical_bm25.unwrap_or(f64::NEG_INFINITY))
            })
            .then_with(|| {
                b.acoustic_sim
                    .unwrap_or(f64::NEG_INFINITY)
                    .total_cmp(&a.acoustic_sim.unwrap_or(f64::NEG_INFINITY))
            })
            .then_with(|| a.region.key.cmp(&b.region.key))
    });
}

fn build_evidence_and_reasons(
    cand: &FusedCandidate,
    filters: &QueryFilters,
) -> (Evidence, Vec<MatchReason>) {
    let mut reasons = Vec::new();
    let mut tag = false;
    let mut measurement = false;
    let mut embedding = false;

    if let (Some(bm25), Some(kind)) = (cand.lexical_bm25, cand.lexical_match_kind) {
        tag = true;
        reasons.push(MatchReason {
            kind: EvidenceKind::Tag,
            signal: "fts_bm25".into(),
            detail: Some(kind.into()),
            score: Some(round3(bm25)),
        });
    }
    if filters.has_ucs() {
        tag = true;
        reasons.push(MatchReason {
            kind: EvidenceKind::Tag,
            signal: "ucs_filter".into(),
            detail: None,
            score: None,
        });
    }
    if let Some(cos) = cand.semantic_cosine {
        embedding = true;
        reasons.push(MatchReason {
            kind: EvidenceKind::Embedding,
            signal: "semantic_similarity".into(),
            detail: cand.semantic_rank.map(|r| format!("rank {r}")),
            score: Some(round3(cos)),
        });
    }
    if let Some(sim) = cand.acoustic_sim {
        measurement = true;
        reasons.push(MatchReason {
            kind: EvidenceKind::Measurement,
            signal: "acoustic_target".into(),
            detail: cand.acoustic_rank.map(|r| format!("rank {r}")),
            score: Some(round3(sim)),
        });
    }
    if filters.min_duration_s.is_some() || filters.max_duration_s.is_some() {
        measurement = true;
        reasons.push(MatchReason {
            kind: EvidenceKind::Measurement,
            signal: "duration_range".into(),
            detail: Some(format!("{} s", round2(cand.region.duration_s))),
            score: Some(round2(cand.region.duration_s)),
        });
    }
    if filters.min_lufs_i.is_some() || filters.max_lufs_i.is_some() {
        measurement = true;
        reasons.push(MatchReason {
            kind: EvidenceKind::Measurement,
            signal: "loudness_range".into(),
            detail: cand
                .region
                .measurement
                .lufs_i
                .map(|l| format!("{} LUFS", round1(l))),
            score: cand.region.measurement.lufs_i.map(round2),
        });
    }
    if filters.min_centroid_hz.is_some() || filters.max_centroid_hz.is_some() {
        measurement = true;
        reasons.push(MatchReason {
            kind: EvidenceKind::Measurement,
            signal: "centroid_range".into(),
            detail: cand
                .region
                .measurement
                .centroid_hz
                .map(|c| format!("{} Hz", round1(c))),
            score: cand.region.measurement.centroid_hz.map(round1),
        });
    }
    if filters.min_loop_seam.is_some() || filters.max_loop_seam.is_some() {
        measurement = true;
        reasons.push(MatchReason {
            kind: EvidenceKind::Measurement,
            signal: "loop_seam".into(),
            detail: cand
                .region
                .measurement
                .loop_seam
                .map(|s| format!("{}", round3(s))),
            score: cand.region.measurement.loop_seam.map(round3),
        });
    }
    if filters.has_acoustic() && !measurement {
        measurement = true;
        reasons.push(MatchReason {
            kind: EvidenceKind::Measurement,
            signal: "acoustic_filter".into(),
            detail: None,
            score: None,
        });
    }
    if let Some((phrase, cos)) = &cand.exclusion_note {
        reasons.push(MatchReason {
            kind: EvidenceKind::Embedding,
            signal: "exclusion_demotion".into(),
            detail: Some(format!("demoted for similarity to '{phrase}'")),
            score: Some(round3(*cos as f64)),
        });
    }

    (
        Evidence {
            tag,
            measurement,
            embedding,
            audition: AuditionStatus::None,
        },
        reasons,
    )
}
