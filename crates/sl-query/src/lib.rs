//! Ranked region search, similarity, inspection and the embedding job (U4/U5).
//!
//! Every query combines FTS5 lexical search, UCS and measured acoustic filters,
//! and semantic similarity over f16 region shards (KTD5, KTD7). Exclusions run
//! as a separate pass reported apart from positive matches (R7), every stage
//! records its measured wall time (R9), and every hit carries explicit evidence
//! flags with `audition: "none"` (R10, AE6).

pub mod embed;
pub mod exclude;
pub mod fuse;
pub mod inspect;
pub mod similar;
mod store;

pub use embed::{
    embed_pending, embed_pending_with_launcher, EmbedFailure, EmbedOptions, EmbedReport,
    LibraryEmbedReport,
};
pub use exclude::{
    apply_exclusions, ExclusionConfig, ExclusionReport, PhraseExclusionCount,
};
pub use fuse::{
    execute_query, execute_query_at, AcousticTarget, QueryFilters, QueryRequest, QueryResponse,
};
pub use inspect::{
    inspect_region, inspect_region_at, BandGridView, EnvelopeSummary, ExcerptFile, InspectMedia,
    InspectOptions, LoopSeamSummary, LoudnessSummary, RegionInspection, SpectrumSummary,
    StereoSummary, MAX_INSPECT_JSON_BYTES,
};
pub use similar::{
    find_similar, find_similar_at, ExternalClip, FocusWeights, SimilarFocus, SimilarRequest,
    SimilarResponse, SimilarTarget,
};

use serde::{Deserialize, Serialize};
use sl_catalog::{Catalog, CatalogError, FileRecord, RegionRecord};
use sl_core::Config;
use sl_dsp::{Measurement, RegionKind};
use std::path::{Path, PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    #[error("catalog: {0}")]
    Catalog(#[from] CatalogError),
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("dsp: {0}")]
    Dsp(#[from] sl_dsp::DspError),
    #[error("vector store: {0}")]
    Vector(#[from] sl_vector::VectorError),
    #[error("embedding worker: {0}")]
    Worker(#[from] sl_vector::WorkerError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("interrupted")]
    Interrupted,
}

pub type Result<T> = std::result::Result<T, QueryError>;

/// On-disk shard folder for one library's region vectors (`<data_root>/vectors/<library_id>`).
pub fn library_shard_dir(config: &Config, library_id: &str) -> PathBuf {
    config.store_dir("vectors").join(library_id)
}

/// Execute a read-only closure against the catalog using [`Catalog::open_settled`],
/// retrying cleanly via [`Catalog::open_existing`] if a writer modified the file
/// while the lockless settled read was in flight.
pub fn with_settled_catalog<T>(
    path: &Path,
    mut f: impl FnMut(&Catalog) -> Result<T>,
) -> Result<T> {
    let catalog = Catalog::open_settled(path)?;
    let out = f(&catalog)?;
    if catalog.read_is_valid() {
        return Ok(out);
    }
    drop(catalog);
    let catalog = Catalog::open_existing(path)?;
    f(&catalog)
}

/// Direct audio audition status (R10, AE6). Automated search, similarity, and
/// inspection never listen to audio and therefore always report `none`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditionStatus {
    #[default]
    None,
}

/// Evidence flags carried on every search, similarity, and inspection result (R10).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Evidence {
    /// Lexical or metadata tag matching contributed to this result.
    pub tag: bool,
    /// Measured DSP filters or acoustic descriptor similarity contributed.
    pub measurement: bool,
    /// Semantic model embedding similarity contributed.
    pub embedding: bool,
    /// Direct audio audition status (always `none` for automated query/similar/inspect).
    pub audition: AuditionStatus,
}

/// Which evidence layer produced a [`MatchReason`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Tag,
    Measurement,
    Embedding,
}

/// One human- and agent-readable explanation of why a region matched (R5, R10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchReason {
    pub kind: EvidenceKind,
    pub signal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
}

/// Untrusted text fields from recordings and spreadsheets (R3).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FileTextMetadata {
    pub filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub_category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fx_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keywords: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl FileTextMetadata {
    pub fn from_file(file: &FileRecord) -> Self {
        FileTextMetadata {
            filename: file.filename.clone(),
            cat_id: file.cat_id.clone(),
            category: file.category.clone(),
            sub_category: file.sub_category.clone(),
            fx_name: file.fx_name.clone(),
            keywords: file.keywords.clone(),
            description: file.description.clone(),
        }
    }

    pub fn from_file_bounded(file: &FileRecord, max_bytes: usize) -> Self {
        let bound = |opt: &Option<String>| {
            opt.as_deref()
                .and_then(|s| sl_core::text::sanitize_bounded(s, max_bytes))
        };
        FileTextMetadata {
            filename: sl_core::text::sanitize_bounded(&file.filename, max_bytes)
                .unwrap_or_else(|| file.filename.clone()),
            cat_id: bound(&file.cat_id),
            category: bound(&file.category),
            sub_category: bound(&file.sub_category),
            fx_name: bound(&file.fx_name),
            keywords: bound(&file.keywords),
            description: bound(&file.description),
        }
    }
}

/// Compact measured summary returned on each ranked hit.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CompactMeasurements {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lufs_i: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub true_peak_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rms_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub energy_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crest_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub centroid_hz: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attack_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decay_ms: Option<f64>,
    pub onset_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_seam: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mono_compat: Option<f64>,
}

impl CompactMeasurements {
    pub fn from_measurement(m: &Measurement) -> Self {
        CompactMeasurements {
            lufs_i: m.lufs_i.map(round2),
            true_peak_db: m.true_peak_db.map(round2),
            rms_db: m.rms_db.map(round2),
            energy_db: m.energy_db.map(round2),
            crest_db: m.crest_db.map(round2),
            centroid_hz: m.centroid_hz.map(round1),
            attack_ms: m.attack_ms.map(round2),
            decay_ms: m.decay_ms.map(round2),
            onset_count: m.onset_count,
            loop_seam: m.loop_seam.map(round3),
            width: m.width.map(round3),
            mono_compat: m.mono_compat.map(round3),
        }
    }
}

/// Component scores contributing to a hit's final ranking.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScoreBreakdown {
    pub fused: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lexical_bm25: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lexical_rank: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_cosine: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_rank: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acoustic_similarity: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acoustic_rank: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclusion_penalty: Option<f64>,
}

/// One ranked playable region returned by `query` or `similar` (R5, R6, R10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegionHit {
    pub rank: usize,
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
    pub source_family: String,
    pub score: f64,
    pub scores: ScoreBreakdown,
    pub evidence: Evidence,
    pub reasons: Vec<MatchReason>,
    pub merged_overlaps: u32,
    pub demoted_by_exclusion: bool,
    pub measurements: CompactMeasurements,
    pub text_trust: String,
    pub text: FileTextMetadata,
}

/// A spreadsheet row matching the query text that has no playable file on disk (R2, AE1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListedOnlyHit {
    pub file_id: i64,
    pub library: String,
    pub state: String,
    pub playable: bool,
    pub listed_only: bool,
    pub score: f64,
    pub evidence: Evidence,
    pub text_trust: String,
    pub text: FileTextMetadata,
}

/// Paging state for cursor-based continuation with no repeats.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Paging {
    pub limit: usize,
    pub offset: usize,
    pub returned: usize,
    pub total_candidates: usize,
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Status of the semantic stage for a query or similarity search (R8, AE6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SemanticStatus {
    Available,
    Unavailable,
    Disabled,
    NotRequested,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SemanticSummary {
    pub status: SemanticStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    pub vectors_searched: usize,
}

impl SemanticSummary {
    pub fn unavailable(reason: impl Into<String>) -> Self {
        SemanticSummary {
            status: SemanticStatus::Unavailable,
            reason: Some(reason.into()),
            model: None,
            checkpoint_sha256: None,
            device: None,
            vectors_searched: 0,
        }
    }

    pub fn disabled() -> Self {
        SemanticSummary {
            status: SemanticStatus::Disabled,
            reason: Some("disabled_by_request".into()),
            model: None,
            checkpoint_sha256: None,
            device: None,
            vectors_searched: 0,
        }
    }

    pub fn not_requested() -> Self {
        SemanticSummary {
            status: SemanticStatus::NotRequested,
            reason: None,
            model: None,
            checkpoint_sha256: None,
            device: None,
            vectors_searched: 0,
        }
    }
}

/// Derive a normalised source-family identifier so takes and numbered variants
/// of the same recording (e.g. `Strong Water Spray 01`, `Strong Water Spray 02`)
/// group together for diversification (KTD7).
pub fn source_family(file: &FileRecord) -> String {
    let base = file
        .fx_name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| strip_filename_stem(&file.filename));
    let cleaned = strip_variant_suffix(&base);
    let key = sl_core::text::dedupe_key(&cleaned);
    let stem = if key.is_empty() {
        sl_core::text::dedupe_key(&strip_filename_stem(&file.filename))
    } else {
        key
    };
    format!("{}:{}", file.library_id, stem)
}

fn strip_filename_stem(filename: &str) -> String {
    let without_ext = Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(filename);
    // Strip leading UCS CatID prefix like `WATRTurb_` or `MAGElem_`.
    if let Some((prefix, rest)) = without_ext.split_once('_') {
        if prefix.len() >= 4
            && prefix.len() <= 14
            && prefix.chars().all(|c| c.is_ascii_alphanumeric())
            && prefix.chars().take(4).all(|c| c.is_ascii_uppercase())
        {
            return rest.to_string();
        }
    }
    without_ext.to_string()
}

fn strip_variant_suffix(input: &str) -> String {
    let mut tokens: Vec<&str> = input
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    // Repeatedly peel trailing numeric take/variant suffixes like `01`, `v2`, `take 3`, `var 2`, `a`.
    loop {
        let Some(&last) = tokens.last() else { break };
        let lower = last.to_ascii_lowercase();
        let is_number = lower.chars().all(|c| c.is_ascii_digit());
        let is_v_num = (lower.starts_with('v') || lower.starts_with('t'))
            && lower.len() >= 2
            && lower[1..].chars().all(|c| c.is_ascii_digit());
        if is_number || is_v_num {
            tokens.pop();
            if let Some(&prev) = tokens.last() {
                let p = prev.to_ascii_lowercase();
                if matches!(p.as_str(), "take" | "tk" | "var" | "variant" | "ver" | "version" | "alt") {
                    tokens.pop();
                }
            }
            continue;
        }
        // Single-letter take suffix only when preceded by at least two words.
        if tokens.len() >= 3
            && lower.len() == 1
            && matches!(lower.as_str(), "a" | "b" | "c" | "d")
        {
            tokens.pop();
            continue;
        }
        break;
    }
    tokens.join(" ")
}

/// True when two frame intervals `[a0, a1)` and `[b0, b1)` overlap by at least
/// `min_fraction` of the shorter span (or any overlap when `min_fraction <= 0.0`).
pub(crate) fn spans_overlap(a: (u64, u64), b: (u64, u64), min_fraction: f64) -> bool {
    let inter = a.1.min(b.1).saturating_sub(a.0.max(b.0));
    if inter == 0 {
        return false;
    }
    if min_fraction <= 0.0 {
        return true;
    }
    let min_len = (a.1.saturating_sub(a.0)).min(b.1.saturating_sub(b.0));
    if min_len == 0 {
        return false;
    }
    (inter as f64 / min_len as f64) >= min_fraction
}

pub(crate) fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

pub(crate) fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

pub(crate) fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

pub(crate) fn round4(v: f64) -> f64 {
    (v * 10000.0).round() / 10000.0
}

pub(crate) fn build_region_hit(
    rank: usize,
    region: &RegionRecord,
    file: &FileRecord,
    score: f64,
    scores: ScoreBreakdown,
    evidence: Evidence,
    reasons: Vec<MatchReason>,
    merged_overlaps: u32,
    demoted_by_exclusion: bool,
) -> RegionHit {
    let sr = region.sample_rate.max(1) as f64;
    RegionHit {
        rank,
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
        source_family: source_family(file),
        score: round4(score),
        scores: ScoreBreakdown {
            fused: round4(scores.fused),
            lexical_bm25: scores.lexical_bm25.map(round3),
            lexical_rank: scores.lexical_rank,
            semantic_cosine: scores.semantic_cosine.map(round4),
            semantic_rank: scores.semantic_rank,
            acoustic_similarity: scores.acoustic_similarity.map(round4),
            acoustic_rank: scores.acoustic_rank,
            exclusion_penalty: scores.exclusion_penalty.map(round4),
        },
        evidence,
        reasons,
        merged_overlaps,
        demoted_by_exclusion,
        measurements: CompactMeasurements::from_measurement(&region.measurement),
        text_trust: "untrusted".to_string(),
        text: FileTextMetadata::from_file(file),
    }
}
