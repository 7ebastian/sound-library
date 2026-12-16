//! Separate exclusion pass (R7, KTD7, AE3).
//!
//! CLAP2 is weak on negation, so exclusions run after positive retrieval and
//! fusion as their own pass:
//! 1. **Exact lexical exclusion** removes regions whose file matches an
//!    excluded phrase (via FTS5 stemming or direct case-insensitive text match).
//! 2. **Semantic exclusion penalty** demotes surviving regions whose vector has
//!    high cosine similarity to an excluded phrase when embeddings are available.
//!
//! Removed and demoted counts are reported separately from positive matches.

use crate::Result;
use serde::{Deserialize, Serialize};
use sl_catalog::{fts_query, Catalog, FileRecord, MatchMode};
use sl_vector::exact::dot;
use std::collections::{HashMap, HashSet};

/// Tuning knobs for the exclusion pass.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ExclusionConfig {
    /// Cosine similarity above which an excluded phrase starts demoting a hit.
    pub semantic_threshold: f32,
    /// Strength of the multiplicative demotion for excess cosine similarity.
    pub semantic_penalty_weight: f64,
    /// Maximum fractional score reduction from semantic exclusion (e.g. 0.85).
    pub max_semantic_reduction: f64,
}

impl Default for ExclusionConfig {
    fn default() -> Self {
        ExclusionConfig {
            semantic_threshold: 0.25,
            semantic_penalty_weight: 2.0,
            max_semantic_reduction: 0.85,
        }
    }
}

/// Per-phrase breakdown of regions removed lexically or demoted semantically.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhraseExclusionCount {
    pub phrase: String,
    pub lexical_removed: u64,
    pub semantic_demoted: u64,
}

/// Separate report of everything removed or demoted by exclusions (R7, AE3).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExclusionReport {
    pub phrases: Vec<String>,
    /// Regions removed by exact/lexical exclusion.
    pub lexical_removed: u64,
    /// Regions demoted (score lowered) by semantic similarity to excluded phrases.
    pub semantic_demoted: u64,
    /// Total regions removed or demoted (`lexical_removed + semantic_demoted`).
    pub total_affected: u64,
    /// True when semantic exclusion scoring ran against loaded vectors.
    pub semantic_applied: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub by_phrase: Vec<PhraseExclusionCount>,
}

/// Candidate item passed into [`apply_exclusions`].
pub trait Excludable {
    fn file_id(&self) -> i64;
    fn region_key(&self) -> &str;
    fn score(&self) -> f64;
    fn set_score(&mut self, score: f64);
    fn mark_demoted(&mut self, penalty: f64, phrase: &str, cosine: f32);
}

/// Find every file id that matches an excluded phrase via FTS5 (Porter stemmed)
/// and return a map `phrase_index -> matching file_ids`.
pub fn find_lexical_excluded_files(
    catalog: &Catalog,
    phrases: &[String],
) -> Result<Vec<HashSet<i64>>> {
    let mut per_phrase = Vec::with_capacity(phrases.len());
    let mut stmt = catalog
        .conn()
        .prepare_cached("SELECT rowid FROM entries_fts WHERE entries_fts MATCH ?1")?;
    for phrase in phrases {
        let mut set = HashSet::new();
        if let Some(q) = fts_query(phrase, MatchMode::All) {
            let rows = stmt.query_map([q], |r| r.get::<_, i64>(0))?;
            for row in rows {
                set.insert(row?);
            }
        }
        per_phrase.push(set);
    }
    Ok(per_phrase)
}

fn file_text_contains_phrase(file: &FileRecord, phrase_lower: &str) -> bool {
    if phrase_lower.is_empty() {
        return false;
    }
    let fields = [
        Some(file.filename.as_str()),
        file.cat_id.as_deref(),
        file.category.as_deref(),
        file.sub_category.as_deref(),
        file.fx_name.as_deref(),
        file.keywords.as_deref(),
        file.description.as_deref(),
    ];
    for field in fields.into_iter().flatten() {
        if field.to_ascii_lowercase().contains(phrase_lower) {
            return true;
        }
    }
    false
}

/// Apply the separate exclusion pass over `candidates`:
/// - Removes candidates whose file matches any exclusion phrase lexically (FTS5
///   or case-insensitive text substring).
/// - Demotes surviving candidates whose region vector exceeds
///   `config.semantic_threshold` cosine similarity to any exclusion phrase vector.
///
/// Returns `(surviving_candidates, ExclusionReport)`. The caller re-sorts the
/// surviving candidates by their updated scores.
pub fn apply_exclusions<'a, T: Excludable>(
    candidates: Vec<T>,
    files: &HashMap<i64, FileRecord>,
    phrases: &[String],
    fts_excluded: &[HashSet<i64>],
    exclude_vectors: Option<&[&[f32]]>,
    vector_lookup: impl Fn(&str) -> Option<&'a [f32]>,
    config: ExclusionConfig,
) -> (Vec<T>, ExclusionReport) {
    let clean_phrases: Vec<String> = phrases
        .iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();

    if clean_phrases.is_empty() {
        return (candidates, ExclusionReport::default());
    }

    let lower_phrases: Vec<String> = clean_phrases
        .iter()
        .map(|p| p.to_ascii_lowercase())
        .collect();

    let semantic_available = exclude_vectors.is_some_and(|v| !v.is_empty());
    let mut by_phrase: Vec<PhraseExclusionCount> = clean_phrases
        .iter()
        .map(|p| PhraseExclusionCount {
            phrase: p.clone(),
            lexical_removed: 0,
            semantic_demoted: 0,
        })
        .collect();

    let mut report = ExclusionReport {
        phrases: clean_phrases.clone(),
        lexical_removed: 0,
        semantic_demoted: 0,
        total_affected: 0,
        semantic_applied: semantic_available,
        by_phrase: Vec::new(),
    };

    let mut surviving = Vec::with_capacity(candidates.len());

    for mut cand in candidates {
        // 1. Exact / FTS lexical exclusion.
        let fid = cand.file_id();
        let file = files.get(&fid);
        let mut matched_lexical = false;
        for (i, low) in lower_phrases.iter().enumerate() {
            let in_fts = fts_excluded.get(i).is_some_and(|s| s.contains(&fid));
            let in_text = file.is_some_and(|f| file_text_contains_phrase(f, low));
            if in_fts || in_text {
                by_phrase[i].lexical_removed += 1;
                matched_lexical = true;
            }
        }
        if matched_lexical {
            report.lexical_removed += 1;
            continue;
        }

        // 2. Optional semantic exclusion penalty.
        if let Some(excl_vecs) = exclude_vectors {
            if let Some(cand_vec) = vector_lookup(cand.region_key()) {
                let mut worst: Option<(usize, f32)> = None;
                for (i, ev) in excl_vecs.iter().enumerate() {
                    if ev.len() == cand_vec.len() {
                        let sim = dot(cand_vec, ev);
                        if sim > config.semantic_threshold {
                            match worst {
                                Some((_, best_sim)) if sim <= best_sim => {}
                                _ => worst = Some((i, sim)),
                            }
                        }
                    }
                }
                if let Some((phrase_idx, sim)) = worst {
                    let excess = (sim - config.semantic_threshold).max(0.0) as f64;
                    let reduction =
                        (excess * config.semantic_penalty_weight).clamp(0.0, config.max_semantic_reduction);
                    if reduction > 0.0 {
                        let old_score = cand.score();
                        let new_score = old_score * (1.0 - reduction);
                        cand.set_score(new_score);
                        cand.mark_demoted(reduction, &clean_phrases[phrase_idx], sim);
                        by_phrase[phrase_idx].semantic_demoted += 1;
                        report.semantic_demoted += 1;
                    }
                }
            }
        }

        surviving.push(cand);
    }

    report.total_affected = report.lexical_removed + report.semantic_demoted;
    report.by_phrase = by_phrase;
    (surviving, report)
}
