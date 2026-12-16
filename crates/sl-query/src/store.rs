//! Internal helpers shared across query, similarity, exclusion and inspection:
//! vector shard loading, SQLite region/file batch reads, acoustic similarity
//! scoring, overlap merging, family diversification and opaque cursors.

use crate::fuse::{AcousticTarget, QueryFilters};
use crate::similar::FocusWeights;
use crate::{library_shard_dir, spans_overlap, QueryError, Result};
use rusqlite::types::Value as SqlValue;
use rusqlite::Row;
use sl_catalog::{Catalog, FileRecord, FileState, RegionRecord};
use sl_core::{Config, Degraded};
use sl_dsp::{Measurement, RegionHints, RegionKind, N_BANDS};
use sl_vector::ann::index_path;
use sl_vector::{
    load as load_shard, AnnIndex, ExactIndex, Hit, ModelIdentity, RowSet, Snapshot, VectorError,
    VectorIndex,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

/// One library's loaded vector generation plus an O(1) key-to-row index.
pub(crate) struct LoadedShard {
    pub library_id: String,
    pub shard_dir: PathBuf,
    pub snapshot: Snapshot,
    pub key_to_row: HashMap<String, u32>,
}

impl LoadedShard {
    pub fn row_of(&self, key: &str) -> Option<u32> {
        self.key_to_row.get(key).copied()
    }

    pub fn vector_by_key(&self, key: &str) -> Option<&[f32]> {
        let row = self.row_of(key)?;
        Some(self.snapshot.vector(row))
    }

    /// Search this shard, using a saved USearch ANN index next to the
    /// generation when present and valid, otherwise exact scan.
    pub fn search(&self, query: &[f32], k: usize, eligible: Option<&RowSet>) -> Result<Vec<Hit>> {
        if k == 0 || self.snapshot.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(set) = eligible {
            if set.is_empty() {
                return Ok(Vec::new());
            }
        }
        let ann_file = index_path(&self.shard_dir, self.snapshot.generation);
        if ann_file.is_file() {
            if let Ok(ann) = AnnIndex::open(&ann_file, &self.snapshot) {
                return Ok(ann.search(query, k, eligible)?);
            }
        }
        let exact = ExactIndex::new(&self.snapshot);
        Ok(exact.search(query, k, eligible)?)
    }
}

/// Vector shards loaded across every library in scope.
#[derive(Default)]
pub(crate) struct LoadedVectors {
    pub shards: Vec<LoadedShard>,
    pub degraded: Vec<Degraded>,
}

impl LoadedVectors {
    /// Load published generations for the requested library, or every configured
    /// library plus any shard folder present under `<data_root>/vectors`.
    pub fn load(config: &Config, library: Option<&str>) -> Self {
        let mut ids: BTreeSet<String> = BTreeSet::new();
        if let Some(lib) = library {
            ids.insert(lib.to_string());
        } else {
            for lib in &config.libraries {
                ids.insert(lib.id.clone());
            }
            let root = config.store_dir("vectors");
            if let Ok(entries) = std::fs::read_dir(&root) {
                for entry in entries.flatten() {
                    if entry.path().is_dir() {
                        if let Some(name) = entry.file_name().to_str() {
                            if !name.starts_with('.') {
                                ids.insert(name.to_string());
                            }
                        }
                    }
                }
            }
        }

        let mut out = LoadedVectors::default();
        for lib_id in ids {
            let shard_dir = library_shard_dir(config, &lib_id);
            match load_shard(&shard_dir) {
                Ok(Some(snapshot)) => {
                    if !snapshot.rejected.is_empty() {
                        out.degraded.push(Degraded {
                            component: format!("vectors:{lib_id}"),
                            reason: "generation_fallback".into(),
                            detail: Some(format!(
                                "fell back to verified generation {} after {} newer generation(s) failed verification",
                                snapshot.generation,
                                snapshot.rejected.len()
                            )),
                        });
                    }
                    let mut key_to_row = HashMap::with_capacity(snapshot.len());
                    for (idx, k) in snapshot.keys.iter().enumerate() {
                        key_to_row.insert(k.clone(), idx as u32);
                    }
                    out.shards.push(LoadedShard {
                        library_id: lib_id,
                        shard_dir,
                        snapshot,
                        key_to_row,
                    });
                }
                Ok(None) => {}
                Err(VectorError::Corrupt(msg)) => {
                    out.degraded.push(Degraded {
                        component: format!("vectors:{lib_id}"),
                        reason: "corrupt".into(),
                        detail: Some(msg),
                    });
                }
                Err(e) => {
                    out.degraded.push(Degraded {
                        component: format!("vectors:{lib_id}"),
                        reason: "load_failed".into(),
                        detail: Some(e.to_string()),
                    });
                }
            }
        }
        out
    }

    pub fn vector_for_key(&self, key: &str) -> Option<(&LoadedShard, &[f32])> {
        for shard in &self.shards {
            if let Some(vec) = shard.vector_by_key(key) {
                return Some((shard, vec));
            }
        }
        None
    }

    /// Search every shard whose model identity matches `identity`.
    /// Shards from a different checkpoint are skipped and recorded in `degraded`.
    pub fn search_matching(
        &self,
        query: &[f32],
        identity: Option<&ModelIdentity>,
        k: usize,
        eligible_keys: Option<&HashSet<String>>,
        degraded: &mut Vec<Degraded>,
    ) -> Result<(Vec<(String, f32)>, usize)> {
        let mut all_hits: Vec<(String, f32)> = Vec::new();
        let mut searched = 0usize;

        for shard in &self.shards {
            if let Some(id) = identity {
                if let Err(e) = shard.snapshot.identity.ensure_matches(id) {
                    degraded.push(Degraded {
                        component: format!("vectors:{}", shard.library_id),
                        reason: "checkpoint_mismatch".into(),
                        detail: Some(e.to_string()),
                    });
                    continue;
                }
            } else if shard.snapshot.dim() != query.len() {
                degraded.push(Degraded {
                    component: format!("vectors:{}", shard.library_id),
                    reason: "dimension_mismatch".into(),
                    detail: Some(format!(
                        "shard dimension {} differs from reference dimension {}",
                        shard.snapshot.dim(),
                        query.len()
                    )),
                });
                continue;
            }

            let row_set = eligible_keys.map(|keys| {
                let mut set = RowSet::new(shard.snapshot.len());
                for key in keys {
                    if let Some(row) = shard.row_of(key) {
                        set.insert(row);
                    }
                }
                set
            });
            let shard_hits = shard.search(query, k, row_set.as_ref())?;
            searched += row_set.as_ref().map_or(shard.snapshot.len(), RowSet::len);
            for hit in shard_hits {
                if let Some(key) = shard.snapshot.keys.get(hit.row as usize) {
                    all_hits.push((key.clone(), hit.score));
                }
            }
        }

        all_hits.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        if all_hits.len() > k {
            all_hits.truncate(k);
        }
        Ok((all_hits, searched))
    }
}

// ---- SQLite batch readers ---------------------------------------------------

const REGION_SELECT: &str = "r.id, r.key, r.file_id, r.content_hash, r.kind, r.start_frame, \
    r.end_frame, r.sample_rate, r.channels, r.duration_s, r.stale, r.hints, r.lufs_i, \
    r.true_peak_db, r.sample_peak_db, r.rms_db, r.energy_db, r.crest_db, r.centroid_hz, \
    r.band_db, r.attack_ms, r.decay_ms, r.onset_count, r.onsets, r.loop_seam, r.channel_rms_db, \
    r.width, r.mono_compat";

const FILE_SELECT: &str = "f.id, f.library_id, f.filename, f.rel_path, f.state, f.content_hash, \
    f.previous_hash, f.changed_at, f.size_bytes, f.mtime_ns, f.format, f.sample_rate, f.channels, \
    f.bits_per_sample, f.frames, f.duration_s, f.cue_frames, f.cat_id, f.category, f.sub_category, \
    f.fx_name, f.keywords, f.description, f.failure, f.analysis_version";

fn region_from_row(row: &Row<'_>) -> rusqlite::Result<RegionRecord> {
    let kind: String = row.get(4)?;
    let start: i64 = row.get(5)?;
    let end: i64 = row.get(6)?;
    let hints: Option<String> = row.get(11)?;
    let band_db: Option<String> = row.get(19)?;
    let onsets: Option<String> = row.get(23)?;
    let channel_rms: Option<String> = row.get(25)?;
    let duration_s: f64 = row.get(9)?;
    Ok(RegionRecord {
        id: row.get(0)?,
        key: row.get(1)?,
        file_id: row.get(2)?,
        content_hash: row.get(3)?,
        kind: RegionKind::parse(&kind).unwrap_or(RegionKind::Window),
        start_frame: start as u64,
        end_frame: end as u64,
        sample_rate: row.get::<_, i64>(7)? as u32,
        channels: row.get::<_, i64>(8)? as u16,
        duration_s,
        stale: row.get::<_, i64>(10)? != 0,
        hints: hints
            .and_then(|h| serde_json::from_str::<RegionHints>(&h).ok())
            .unwrap_or_default(),
        measurement: Measurement {
            frames: (end - start).max(0) as u64,
            duration_s,
            lufs_i: row.get(12)?,
            true_peak_db: row.get(13)?,
            sample_peak_db: row.get(14)?,
            rms_db: row.get(15)?,
            energy_db: row.get(16)?,
            crest_db: row.get(17)?,
            centroid_hz: row.get(18)?,
            band_db: band_db.and_then(|b| serde_json::from_str(&b).ok()).unwrap_or_default(),
            attack_ms: row.get(20)?,
            decay_ms: row.get(21)?,
            onset_count: row.get::<_, i64>(22)? as u32,
            onsets: onsets.and_then(|b| serde_json::from_str(&b).ok()).unwrap_or_default(),
            loop_seam: row.get(24)?,
            channel_rms_db: channel_rms
                .and_then(|b| serde_json::from_str(&b).ok())
                .unwrap_or_default(),
            width: row.get(26)?,
            mono_compat: row.get(27)?,
        },
    })
}

fn file_from_row(row: &Row<'_>) -> rusqlite::Result<FileRecord> {
    let state: String = row.get(4)?;
    let cues: Option<String> = row.get(16)?;
    Ok(FileRecord {
        id: row.get(0)?,
        library_id: row.get(1)?,
        filename: row.get(2)?,
        rel_path: row.get(3)?,
        state: FileState::parse(&state),
        content_hash: row.get(5)?,
        previous_hash: row.get(6)?,
        changed_at: row.get(7)?,
        size_bytes: row.get::<_, Option<i64>>(8)?.map(|v| v as u64),
        mtime_ns: row.get(9)?,
        format: row.get(10)?,
        sample_rate: row.get::<_, Option<i64>>(11)?.map(|v| v as u32),
        channels: row.get::<_, Option<i64>>(12)?.map(|v| v as u16),
        bits_per_sample: row.get::<_, Option<i64>>(13)?.map(|v| v as u16),
        frames: row.get::<_, Option<i64>>(14)?.map(|v| v as u64),
        duration_s: row.get(15)?,
        cue_frames: cues.and_then(|c| serde_json::from_str(&c).ok()).unwrap_or_default(),
        cat_id: row.get(17)?,
        category: row.get(18)?,
        sub_category: row.get(19)?,
        fx_name: row.get(20)?,
        keywords: row.get(21)?,
        description: row.get(22)?,
        failure: row.get(23)?,
        analysis_version: row.get(24)?,
    })
}

fn append_filter_clauses(
    sql: &mut String,
    args: &mut Vec<SqlValue>,
    library: Option<&str>,
    f: &QueryFilters,
) {
    sql.push_str(" WHERE r.stale = 0 AND f.state IN ('hashed','analyzed','embedded')");
    if let Some(lib) = library {
        args.push(lib.to_string().into());
        sql.push_str(&format!(" AND f.library_id = ?{}", args.len()));
    }
    if let Some(cat_id) = &f.cat_id {
        let pat = format!("{}%", cat_id.trim().to_ascii_lowercase());
        args.push(pat.into());
        sql.push_str(&format!(" AND LOWER(COALESCE(f.cat_id, '')) LIKE ?{}", args.len()));
    }
    if let Some(category) = &f.category {
        let pat = format!("%{}%", category.trim().to_ascii_lowercase());
        args.push(pat.into());
        sql.push_str(&format!(" AND LOWER(COALESCE(f.category, '')) LIKE ?{}", args.len()));
    }
    if let Some(sub_category) = &f.sub_category {
        let pat = format!("%{}%", sub_category.trim().to_ascii_lowercase());
        args.push(pat.into());
        sql.push_str(&format!(" AND LOWER(COALESCE(f.sub_category, '')) LIKE ?{}", args.len()));
    }
    if !f.kinds.is_empty() {
        let list: Vec<String> = f.kinds.iter().map(|k| format!("'{}'", k.as_str())).collect();
        sql.push_str(&format!(" AND r.kind IN ({})", list.join(",")));
    }

    let push_min = |sql: &mut String, args: &mut Vec<SqlValue>, col: &str, v: Option<f64>| {
        if let Some(v) = v {
            args.push(v.into());
            sql.push_str(&format!(" AND {col} IS NOT NULL AND {col} >= ?{}", args.len()));
        }
    };
    let push_max = |sql: &mut String, args: &mut Vec<SqlValue>, col: &str, v: Option<f64>| {
        if let Some(v) = v {
            args.push(v.into());
            sql.push_str(&format!(" AND {col} IS NOT NULL AND {col} <= ?{}", args.len()));
        }
    };

    push_min(sql, args, "r.duration_s", f.min_duration_s);
    push_max(sql, args, "r.duration_s", f.max_duration_s);
    push_min(sql, args, "r.lufs_i", f.min_lufs_i);
    push_max(sql, args, "r.lufs_i", f.max_lufs_i);
    push_min(sql, args, "r.rms_db", f.min_rms_db);
    push_max(sql, args, "r.rms_db", f.max_rms_db);
    push_min(sql, args, "r.energy_db", f.min_energy_db);
    push_max(sql, args, "r.energy_db", f.max_energy_db);
    push_min(sql, args, "r.true_peak_db", f.min_true_peak_db);
    push_max(sql, args, "r.true_peak_db", f.max_true_peak_db);
    push_min(sql, args, "r.centroid_hz", f.min_centroid_hz);
    push_max(sql, args, "r.centroid_hz", f.max_centroid_hz);
    push_min(sql, args, "r.loop_seam", f.min_loop_seam);
    push_max(sql, args, "r.loop_seam", f.max_loop_seam);
    push_min(sql, args, "r.attack_ms", f.min_attack_ms);
    push_max(sql, args, "r.attack_ms", f.max_attack_ms);
    push_min(sql, args, "r.decay_ms", f.min_decay_ms);
    push_max(sql, args, "r.decay_ms", f.max_decay_ms);
    push_min(sql, args, "r.width", f.min_width);
    push_max(sql, args, "r.width", f.max_width);
    push_min(sql, args, "r.mono_compat", f.min_mono_compat);

    if let Some(v) = f.min_onsets {
        args.push((v as i64).into());
        sql.push_str(&format!(" AND r.onset_count >= ?{}", args.len()));
    }
    if let Some(v) = f.max_onsets {
        args.push((v as i64).into());
        sql.push_str(&format!(" AND r.onset_count <= ?{}", args.len()));
    }
    if let Some(v) = f.min_sample_rate {
        args.push((v as i64).into());
        sql.push_str(&format!(" AND r.sample_rate >= ?{}", args.len()));
    }
    if let Some(v) = f.min_channels {
        args.push((v as i64).into());
        sql.push_str(&format!(" AND r.channels >= ?{}", args.len()));
    }
    if let Some(v) = f.max_channels {
        args.push((v as i64).into());
        sql.push_str(&format!(" AND r.channels <= ?{}", args.len()));
    }
}

/// Fetch all eligible regions matching `library` + `filters` (bounded if `limit` is given).
pub(crate) fn load_eligible_regions(
    catalog: &Catalog,
    library: Option<&str>,
    filters: &QueryFilters,
    limit: Option<usize>,
) -> Result<Vec<RegionRecord>> {
    let mut sql = format!(
        "SELECT {REGION_SELECT} FROM regions r JOIN files f ON f.id = r.file_id"
    );
    let mut args = Vec::new();
    append_filter_clauses(&mut sql, &mut args, library, filters);
    sql.push_str(" ORDER BY r.id");
    if let Some(limit) = limit {
        sql.push_str(&format!(" LIMIT {limit}"));
    }
    let mut stmt = catalog.conn().prepare(&sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(args), region_from_row)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Batch-load non-stale regions for a set of file IDs, optionally applying `filters`.
pub(crate) fn load_regions_for_files(
    catalog: &Catalog,
    file_ids: &[i64],
    library: Option<&str>,
    filters: &QueryFilters,
) -> Result<Vec<RegionRecord>> {
    if file_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for chunk in file_ids.chunks(250) {
        let mut sql = format!(
            "SELECT {REGION_SELECT} FROM regions r JOIN files f ON f.id = r.file_id"
        );
        let mut args = Vec::new();
        append_filter_clauses(&mut sql, &mut args, library, filters);
        let placeholders: Vec<String> = chunk
            .iter()
            .map(|id| {
                args.push((*id).into());
                format!("?{}", args.len())
            })
            .collect();
        sql.push_str(&format!(" AND r.file_id IN ({})", placeholders.join(",")));
        sql.push_str(" ORDER BY r.file_id, r.start_frame, r.end_frame");
        let mut stmt = catalog.conn().prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), region_from_row)?;
        for r in rows {
            out.push(r?);
        }
    }
    Ok(out)
}

/// Batch-load non-stale playable regions by their stable `key`, optionally
/// verifying `library` and `filters`.
pub(crate) fn load_regions_by_keys(
    catalog: &Catalog,
    keys: &[String],
    library: Option<&str>,
    filters: &QueryFilters,
) -> Result<Vec<RegionRecord>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for chunk in keys.chunks(250) {
        let mut sql = format!(
            "SELECT {REGION_SELECT} FROM regions r JOIN files f ON f.id = r.file_id"
        );
        let mut args = Vec::new();
        append_filter_clauses(&mut sql, &mut args, library, filters);
        let placeholders: Vec<String> = chunk
            .iter()
            .map(|k| {
                args.push(k.clone().into());
                format!("?{}", args.len())
            })
            .collect();
        sql.push_str(&format!(" AND r.key IN ({})", placeholders.join(",")));
        let mut stmt = catalog.conn().prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), region_from_row)?;
        for r in rows {
            out.push(r?);
        }
    }
    Ok(out)
}

/// Batch-load file records by ID into a map.
pub(crate) fn load_files_by_ids(
    catalog: &Catalog,
    ids: &HashSet<i64>,
) -> Result<HashMap<i64, FileRecord>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let id_vec: Vec<i64> = ids.iter().copied().collect();
    let mut out = HashMap::with_capacity(id_vec.len());
    for chunk in id_vec.chunks(250) {
        let mut args: Vec<SqlValue> = Vec::with_capacity(chunk.len());
        let placeholders: Vec<String> = chunk
            .iter()
            .map(|id| {
                args.push((*id).into());
                format!("?{}", args.len())
            })
            .collect();
        let sql = format!(
            "SELECT {FILE_SELECT} FROM files f WHERE f.id IN ({})",
            placeholders.join(",")
        );
        let mut stmt = catalog.conn().prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), file_from_row)?;
        for row in rows {
            let file = row?;
            out.insert(file.id, file);
        }
    }
    Ok(out)
}

/// Check whether a file record passes library and UCS metadata filters.
pub(crate) fn file_matches_ucs(
    file: &FileRecord,
    library: Option<&str>,
    filters: &QueryFilters,
) -> bool {
    if let Some(lib) = library {
        if file.library_id != lib {
            return false;
        }
    }
    if let Some(cat_id) = &filters.cat_id {
        let needle = cat_id.trim().to_ascii_lowercase();
        let hay = file.cat_id.as_deref().unwrap_or("").to_ascii_lowercase();
        if !hay.starts_with(&needle) {
            return false;
        }
    }
    if let Some(cat) = &filters.category {
        let needle = cat.trim().to_ascii_lowercase();
        let hay = file.category.as_deref().unwrap_or("").to_ascii_lowercase();
        if !hay.contains(&needle) {
            return false;
        }
    }
    if let Some(sub) = &filters.sub_category {
        let needle = sub.trim().to_ascii_lowercase();
        let hay = file.sub_category.as_deref().unwrap_or("").to_ascii_lowercase();
        if !hay.contains(&needle) {
            return false;
        }
    }
    true
}

// ---- Acoustic similarity and target scoring ---------------------------------

/// Score how well a region's measurements satisfy an [`AcousticTarget`], in `[0, 1]`.
pub(crate) fn acoustic_target_score(m: &Measurement, target: &AcousticTarget) -> Option<f64> {
    let mut sum = 0.0f64;
    let mut count = 0.0f64;

    if let (Some(want), Some(got)) = (target.centroid_hz, m.centroid_hz) {
        if want > 0.0 && got > 0.0 {
            let octaves = (got.log2() - want.log2()).abs();
            sum += (-octaves / 1.5).exp();
            count += 1.0;
        }
    }
    if let (Some(want), Some(got)) = (target.lufs_i, m.lufs_i) {
        sum += (-(got - want).abs() / 10.0).exp();
        count += 1.0;
    }
    if let (Some(want), Some(got)) = (target.attack_ms, m.attack_ms) {
        let diff = ((got + 1.0).ln() - (want + 1.0).ln()).abs();
        sum += (-diff / 1.2).exp();
        count += 1.0;
    }
    if let (Some(want), Some(got)) = (target.decay_ms, m.decay_ms) {
        let diff = ((got + 1.0).ln() - (want + 1.0).ln()).abs();
        sum += (-diff / 1.2).exp();
        count += 1.0;
    }
    if let (Some(want), Some(got)) = (target.loop_seam, m.loop_seam) {
        sum += (1.0 - (got - want).abs()).clamp(0.0, 1.0);
        count += 1.0;
    }
    if let (Some(want), Some(got)) = (target.crest_db, m.crest_db) {
        sum += (-(got - want).abs() / 8.0).exp();
        count += 1.0;
    }
    if let (Some(want), Some(got)) = (target.width, m.width) {
        sum += (1.0 - (got - want).abs()).clamp(0.0, 1.0);
        count += 1.0;
    }
    if target.prefer_steady {
        let seam = m.loop_seam.unwrap_or(0.3);
        let rate = m.onset_count as f64 / m.duration_s.max(0.25);
        let calm = (-rate / 2.0).exp();
        sum += 0.65 * seam + 0.35 * calm;
        count += 1.0;
    }
    if target.prefer_transient {
        let crest = m.crest_db.map(|c| ((c - 6.0) / 18.0).clamp(0.0, 1.0)).unwrap_or(0.3);
        let fast_attack = m
            .attack_ms
            .map(|a| (-a / 60.0).exp())
            .unwrap_or(0.4);
        let rate = m.onset_count as f64 / m.duration_s.max(0.25);
        let active = (1.0 - (-rate / 1.5).exp()).clamp(0.0, 1.0);
        sum += 0.4 * crest + 0.4 * fast_attack + 0.2 * active;
        count += 1.0;
    }

    if count > 0.0 {
        Some((sum / count).clamp(0.0, 1.0))
    } else {
        None
    }
}

/// Breakdown of acoustic similarity between a reference and candidate measurement.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct AcousticSimBreakdown {
    pub combined: f64,
    pub rhythm: f64,
    pub texture: f64,
    pub spectral_balance: f64,
}

/// Compare normalised spectral-band, envelope/texture, and onset/rhythm
/// descriptors between two measurements (R6).
pub(crate) fn acoustic_similarity(
    a: &Measurement,
    b: &Measurement,
    weights: FocusWeights,
) -> AcousticSimBreakdown {
    let spectral_balance = spectral_similarity(a, b);
    let rhythm = rhythm_similarity(a, b);
    let texture = texture_similarity(a, b);
    let w_sum = (weights.rhythm + weights.texture + weights.spectral_balance).max(1e-6);
    let combined = (weights.rhythm * rhythm
        + weights.texture * texture
        + weights.spectral_balance * spectral_balance)
        / w_sum;
    AcousticSimBreakdown {
        combined: combined.clamp(0.0, 1.0),
        rhythm,
        texture,
        spectral_balance,
    }
}

fn spectral_similarity(a: &Measurement, b: &Measurement) -> f64 {
    let mut sum = 0.0;
    let mut weight = 0.0;

    // Level-normalised 8-band spectral shape comparison.
    let norm_bands = |bands: &[Option<f64>]| -> Option<[f64; N_BANDS]> {
        if bands.len() < N_BANDS {
            return None;
        }
        let vals: Vec<f64> = bands[..N_BANDS].iter().filter_map(|v| *v).collect();
        if vals.is_empty() {
            return None;
        }
        let mean = vals.iter().sum::<f64>() / vals.len() as f64;
        let mut out = [-40.0; N_BANDS];
        for i in 0..N_BANDS {
            out[i] = bands[i].map(|v| (v - mean).clamp(-40.0, 40.0)).unwrap_or(-40.0);
        }
        Some(out)
    };
    if let (Some(ba), Some(bb)) = (norm_bands(&a.band_db), norm_bands(&b.band_db)) {
        let mae = (0..N_BANDS).map(|i| (ba[i] - bb[i]).abs()).sum::<f64>() / N_BANDS as f64;
        sum += 0.65 * (-mae / 12.0).exp();
        weight += 0.65;
    }

    if let (Some(ca), Some(cb)) = (a.centroid_hz, b.centroid_hz) {
        if ca > 0.0 && cb > 0.0 {
            let octaves = (ca.log2() - cb.log2()).abs();
            sum += 0.35 * (-octaves / 1.5).exp();
            weight += 0.35;
        }
    }

    if weight > 0.0 {
        (sum / weight).clamp(0.0, 1.0)
    } else {
        0.5
    }
}

fn rhythm_similarity(a: &Measurement, b: &Measurement) -> f64 {
    let mut sum = 0.0;
    let mut weight = 0.0;

    // Onset rate similarity (onsets per second, log-scaled).
    let rate_a = a.onset_count as f64 / a.duration_s.max(0.2);
    let rate_b = b.onset_count as f64 / b.duration_s.max(0.2);
    let rate_diff = ((1.0 + rate_a).ln() - (1.0 + rate_b).ln()).abs();
    sum += 0.45 * (-rate_diff / 0.9).exp();
    weight += 0.45;

    if let (Some(aa), Some(ab)) = (a.attack_ms, b.attack_ms) {
        let diff = ((aa + 1.0).ln() - (ab + 1.0).ln()).abs();
        sum += 0.25 * (-diff / 1.2).exp();
        weight += 0.25;
    }
    if let (Some(da), Some(db)) = (a.decay_ms, b.decay_ms) {
        let diff = ((da + 1.0).ln() - (db + 1.0).ln()).abs();
        sum += 0.15 * (-diff / 1.2).exp();
        weight += 0.15;
    }
    if let (Some(ca), Some(cb)) = (a.crest_db, b.crest_db) {
        sum += 0.15 * (-(ca - cb).abs() / 10.0).exp();
        weight += 0.15;
    }

    if weight > 0.0 {
        (sum / weight).clamp(0.0, 1.0)
    } else {
        0.5
    }
}

fn texture_similarity(a: &Measurement, b: &Measurement) -> f64 {
    let mut sum = 0.0;
    let mut weight = 0.0;

    if let (Some(sa), Some(sb)) = (a.loop_seam, b.loop_seam) {
        sum += 0.35 * (1.0 - (sa - sb).abs()).clamp(0.0, 1.0);
        weight += 0.35;
    }
    if let (Some(ca), Some(cb)) = (a.crest_db, b.crest_db) {
        sum += 0.25 * (-(ca - cb).abs() / 10.0).exp();
        weight += 0.25;
    }
    if let (Some(wa), Some(wb)) = (a.width, b.width) {
        sum += 0.20 * (1.0 - (wa - wb).abs()).clamp(0.0, 1.0);
        weight += 0.20;
    }
    if let (Some(ma), Some(mb)) = (a.mono_compat, b.mono_compat) {
        sum += 0.20 * (1.0 - ((ma - mb).abs() / 2.0)).clamp(0.0, 1.0);
        weight += 0.20;
    }

    if weight > 0.0 {
        (sum / weight).clamp(0.0, 1.0)
    } else {
        0.5
    }
}

// ---- Overlap merging and source-family diversification ----------------------

pub(crate) trait Rankable {
    fn file_id(&self) -> i64;
    fn span(&self) -> (u64, u64);
    fn family(&self) -> &str;
    fn add_merged_overlap(&mut self);
}

/// Merge overlapping regions within the same file, keeping the highest-ranked
/// representative and counting how many overlapping candidates merged into it (KTD7).
pub(crate) fn merge_same_file_overlaps<T: Rankable>(items: Vec<T>, min_overlap_frac: f64) -> Vec<T> {
    let mut kept: Vec<T> = Vec::with_capacity(items.len());
    let mut by_file: HashMap<i64, Vec<usize>> = HashMap::new();

    for item in items {
        let fid = item.file_id();
        let span = item.span();
        let mut merged_into = None;
        if let Some(indices) = by_file.get(&fid) {
            for &idx in indices {
                if spans_overlap(kept[idx].span(), span, min_overlap_frac) {
                    merged_into = Some(idx);
                    break;
                }
            }
        }
        if let Some(idx) = merged_into {
            kept[idx].add_merged_overlap();
        } else {
            let idx = kept.len();
            kept.push(item);
            by_file.entry(fid).or_default().push(idx);
        }
    }
    kept
}

/// Reorder candidates in deterministic rounds so at most `max_per_family` hits
/// from each source family appear before moving to other families, while
/// keeping all remaining takes reachable on later pages with zero repeats (KTD7).
pub(crate) fn diversify_by_family<T: Rankable>(
    items: Vec<T>,
    preserve_variants: bool,
    max_per_family: usize,
) -> Vec<T> {
    if preserve_variants || items.len() <= 1 {
        return items;
    }
    let cap = max_per_family.max(1);
    let mut buckets: Vec<(String, std::collections::VecDeque<T>)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for item in items {
        let fam = item.family().to_string();
        if let Some(&i) = index.get(&fam) {
            buckets[i].1.push_back(item);
        } else {
            let i = buckets.len();
            index.insert(fam.clone(), i);
            let mut q = std::collections::VecDeque::new();
            q.push_back(item);
            buckets.push((fam, q));
        }
    }

    let mut out = Vec::with_capacity(buckets.iter().map(|(_, q)| q.len()).sum());
    loop {
        let mut progressed = false;
        for (_, q) in &mut buckets {
            for _ in 0..cap {
                if let Some(item) = q.pop_front() {
                    out.push(item);
                    progressed = true;
                } else {
                    break;
                }
            }
        }
        if !progressed {
            break;
        }
    }
    out
}

/// Detect when a query explicitly asks for a take/variant (e.g. "spray 02",
/// "take 3", "variant", "v2") so variant diversification is bypassed (KTD7).
pub(crate) fn query_requests_variants(text: Option<&str>) -> bool {
    let Some(text) = text else { return false };
    for tok in text.split(|c: char| !c.is_alphanumeric()).filter(|t| !t.is_empty()) {
        let low = tok.to_ascii_lowercase();
        if matches!(low.as_str(), "take" | "takes" | "variant" | "variants" | "variation" | "variations" | "alt" | "all") {
            return true;
        }
        if low.len() <= 3 && low.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
        if low.starts_with('v') && low.len() >= 2 && low[1..].chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    false
}

// ---- Opaque pagination cursors ----------------------------------------------

/// Deterministic FNV-1a fingerprint of query parameters for cursor validation.
pub(crate) fn fingerprint_str(input: &str) -> String {
    let mut h = 0xcbf29ce484222325u64;
    for b in input.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

/// Encode a continuation cursor `c1:<offset>:<fingerprint>`.
pub(crate) fn encode_cursor(offset: usize, fingerprint: &str) -> String {
    format!("c1:{offset}:{fingerprint}")
}

/// Decode and validate a continuation cursor.
pub(crate) fn decode_cursor(cursor: &str, expected_fingerprint: &str) -> Result<usize> {
    let parts: Vec<&str> = cursor.split(':').collect();
    if parts.len() != 3 || parts[0] != "c1" {
        return Err(QueryError::InvalidRequest("malformed continuation cursor".into()));
    }
    let offset: usize = parts[1]
        .parse()
        .map_err(|_| QueryError::InvalidRequest("invalid cursor offset".into()))?;
    if parts[2] != expected_fingerprint {
        return Err(QueryError::InvalidRequest(
            "cursor does not match this query; start a new page without --cursor".into(),
        ));
    }
    Ok(offset)
}
