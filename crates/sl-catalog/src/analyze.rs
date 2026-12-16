//! Analysis job (U3): cut regions and store measurements for every playable
//! file. Each file is committed on its own, so the job resumes after any
//! interruption and every failure is recorded against its file.

use crate::scan::{Control, Failure, Progress, MAX_REPORTED_FAILURES};
use crate::{region_key, Catalog, CatalogError, FileRecord, FileState, Result};
use rusqlite::{params, Connection};
use serde::Serialize;
use sl_core::{now_unix, Config};
use sl_dsp::{amp_to_db, analyze_file, FileAnalysis, ANALYSIS_VERSION, BAND_EDGES_HZ, N_BANDS};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;

#[derive(Debug, Clone)]
pub struct AnalyzeOptions {
    pub library: Option<String>,
    /// Redo files that are already analysed at the current version.
    pub force: bool,
    /// Also retry files whose earlier decode failed.
    pub retry_failed: bool,
    pub limit: Option<usize>,
    pub threads: usize,
    /// Ceiling for holding one decoded file in memory, in bytes.
    pub memory_budget: usize,
}

impl Default for AnalyzeOptions {
    fn default() -> Self {
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8);
        AnalyzeOptions {
            library: None,
            force: false,
            retry_failed: false,
            limit: None,
            threads,
            memory_budget: sl_dsp::DEFAULT_MEMORY_BUDGET,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct AnalyzeReport {
    pub job_id: i64,
    /// Files selected for this run.
    pub candidates: u64,
    pub analyzed: u64,
    pub failed: u64,
    /// Files whose library is offline or unconfigured.
    pub offline: u64,
    /// Files that changed on disk since the last scan and need a rescan first.
    pub needs_rescan: u64,
    /// Files still waiting after this run.
    pub remaining: u64,
    pub regions_written: u64,
    pub regions_by_kind: BTreeMap<String, u64>,
    pub audio_seconds: f64,
    pub failures: Vec<Failure>,
    pub failures_truncated: bool,
}

fn json<T: Serialize>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "null".into())
}

/// Store one file's analysis. Regions keep their row id when their key is
/// unchanged, and regions that are no longer produced are removed.
/// Region keys derive from content, so two files with identical bytes share
/// one set of regions, owned by the file analysed first.
pub fn store_analysis(conn: &Connection, file: &FileRecord, analysis: &FileAnalysis) -> Result<u64> {
    let hash = file
        .content_hash
        .as_deref()
        .ok_or_else(|| CatalogError::Other("file has no content hash".into()))?;
    let now = now_unix();
    let profile = &analysis.profile;

    let existing: HashMap<String, i64> = {
        let mut stmt = conn.prepare_cached("SELECT key, id FROM regions WHERE file_id = ?1 AND stale = 0")?;
        let rows = stmt.query_map([file.id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut kept: HashSet<i64> = HashSet::new();
    let mut insert = conn.prepare_cached(
        "INSERT INTO regions(key, file_id, content_hash, kind, start_frame, end_frame, sample_rate, \
           channels, duration_s, stale, hints, lufs_i, true_peak_db, sample_peak_db, rms_db, \
           energy_db, crest_db, centroid_hz, band_db, attack_ms, decay_ms, onset_count, onsets, \
           loop_seam, channel_rms_db, width, mono_compat) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, \
           ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26) \
         ON CONFLICT(key) DO UPDATE SET \
           file_id = CASE WHEN regions.stale = 1 THEN excluded.file_id ELSE regions.file_id END, \
           stale = 0, hints = excluded.hints, lufs_i = excluded.lufs_i, \
           true_peak_db = excluded.true_peak_db, sample_peak_db = excluded.sample_peak_db, \
           rms_db = excluded.rms_db, energy_db = excluded.energy_db, crest_db = excluded.crest_db, \
           centroid_hz = excluded.centroid_hz, band_db = excluded.band_db, \
           attack_ms = excluded.attack_ms, decay_ms = excluded.decay_ms, \
           onset_count = excluded.onset_count, onsets = excluded.onsets, \
           loop_seam = excluded.loop_seam, channel_rms_db = excluded.channel_rms_db, \
           width = excluded.width, mono_compat = excluded.mono_compat",
    )?;
    let mut written = 0u64;
    let mut seen_keys: HashSet<String> = HashSet::new();
    for (span, m) in &analysis.regions {
        let key = region_key(hash, span.kind, span.start_frame, span.end_frame);
        if !seen_keys.insert(key.clone()) {
            continue;
        }
        let hints = if span.hints.is_empty() { None } else { Some(json(&span.hints)) };
        insert.execute(params![
            key,
            file.id,
            hash,
            span.kind.as_str(),
            span.start_frame as i64,
            span.end_frame as i64,
            profile.sample_rate,
            profile.channels as i64,
            (span.end_frame - span.start_frame) as f64 / profile.sample_rate as f64,
            hints,
            m.lufs_i,
            m.true_peak_db,
            m.sample_peak_db,
            m.rms_db,
            m.energy_db,
            m.crest_db,
            m.centroid_hz,
            json(&m.band_db),
            m.attack_ms,
            m.decay_ms,
            m.onset_count,
            json(&m.onsets),
            m.loop_seam,
            json(&m.channel_rms_db),
            m.width,
            m.mono_compat,
        ])?;
        if let Some(id) = existing.get(&key) {
            kept.insert(*id);
        }
        written += 1;
    }
    drop(insert);
    for (_, id) in existing.iter().filter(|(_, id)| !kept.contains(id)) {
        conn.execute("DELETE FROM regions WHERE id = ?1", [id])?;
    }

    let peak = profile.peak() as f64;
    conn.execute(
        "INSERT INTO file_analysis(file_id, content_hash, analysis_version, analyzed_at, lufs_i, \
           true_peak_db, sample_peak_db, onset_count, grid_hop_frames, grid_bands, grid_band_edges, \
           grid_cells, grid) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) \
         ON CONFLICT(file_id) DO UPDATE SET content_hash = excluded.content_hash, \
           analysis_version = excluded.analysis_version, analyzed_at = excluded.analyzed_at, \
           lufs_i = excluded.lufs_i, true_peak_db = excluded.true_peak_db, \
           sample_peak_db = excluded.sample_peak_db, onset_count = excluded.onset_count, \
           grid_hop_frames = excluded.grid_hop_frames, grid_bands = excluded.grid_bands, \
           grid_band_edges = excluded.grid_band_edges, grid_cells = excluded.grid_cells, \
           grid = excluded.grid",
        params![
            file.id,
            hash,
            ANALYSIS_VERSION,
            now,
            profile.lufs_i,
            profile.true_peak.and_then(amp_to_db),
            amp_to_db(peak),
            profile.onsets.len() as i64,
            profile.grid.hop_frames,
            N_BANDS as i64,
            json(&BAND_EDGES_HZ.to_vec()),
            profile.grid.cells() as i64,
            profile.grid.to_bytes(),
        ],
    )?;
    conn.execute("DELETE FROM file_peaks WHERE file_id = ?1", [file.id])?;
    for (level, peaks) in profile.peaks.iter().enumerate() {
        conn.execute(
            "INSERT INTO file_peaks(file_id, level, frames_per_bin, channels, data) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![file.id, level as i64, peaks.frames_per_bin, peaks.channels, peaks.to_bytes()],
        )?;
    }
    conn.execute(
        "UPDATE files SET state = 'analyzed', analysis_version = ?2, failure = NULL, updated_at = ?3 WHERE id = ?1",
        params![file.id, ANALYSIS_VERSION, now],
    )?;
    Ok(written)
}

enum Outcome {
    Done(Box<FileAnalysis>),
    Failed(String),
    NeedsRescan,
}

struct Work {
    file: FileRecord,
    path: PathBuf,
}

fn stat_matches(work: &Work) -> bool {
    let Ok(meta) = std::fs::metadata(&work.path) else { return false };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64);
    Some(meta.len()) == work.file.size_bytes && mtime == work.file.mtime_ns
}

/// Analyse every file that is waiting. `progress` is called after each file
/// and may stop the run; completed files stay stored.
pub fn analyze_pending(
    catalog: &mut Catalog,
    config: &Config,
    opts: &AnalyzeOptions,
    progress: &mut dyn FnMut(&Progress) -> Control,
) -> Result<AnalyzeReport> {
    let conn = catalog.conn();
    let mut report = AnalyzeReport::default();

    // Select the work.
    let mut states = vec![FileState::Hashed, FileState::Analyzed, FileState::Embedded];
    if opts.retry_failed {
        states.push(FileState::Failed);
    }
    let filter = crate::FileFilter { library: opts.library.clone(), states, ..Default::default() };
    let mut work: Vec<Work> = Vec::new();
    catalog.for_each_file(&filter, |file| {
        let wanted = match file.state {
            FileState::Hashed => true,
            FileState::Failed => file.failure.as_deref().is_some_and(|f| f.starts_with("decode:")),
            _ => opts.force || file.analysis_version != Some(ANALYSIS_VERSION),
        };
        if !wanted {
            return Ok(());
        }
        let online = config
            .library(&file.library_id)
            .is_some_and(|l| l.root_state() == sl_core::StoreState::Available);
        match catalog.resolve_path(config, &file) {
            Some(path) if online => work.push(Work { file, path }),
            _ => report.offline += 1,
        }
        Ok(())
    })?;
    if let Some(limit) = opts.limit {
        work.truncate(limit);
    }
    report.candidates = work.len() as u64;
    let job_id = catalog.job_start("analyze", opts.library.as_deref(), report.candidates)?;
    report.job_id = job_id;

    let total = work.len() as u64;
    let mut state = Progress { total, done: 0, failed: 0, skipped: 0 };
    let threads = opts.threads.clamp(1, 32).min(work.len().max(1));
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let work_ref = &work;
    let budget = opts.memory_budget;
    let mut interrupted = false;

    let outcome: Result<()> = std::thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel::<(usize, Outcome)>(2);
        for _ in 0..threads {
            let tx = tx.clone();
            let (next, stop) = (&next, &stop);
            scope.spawn(move || loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let slot = next.fetch_add(1, Ordering::Relaxed);
                let Some(item) = work_ref.get(slot) else { break };
                let out = if !stat_matches(item) {
                    Outcome::NeedsRescan
                } else {
                    match analyze_file(&item.path, &item.file.cue_frames, budget) {
                        Ok(a) => Outcome::Done(Box::new(a)),
                        Err(e) => Outcome::Failed(format!("decode: {e}")),
                    }
                };
                if tx.send((slot, out)).is_err() {
                    break;
                }
            });
        }
        drop(tx);

        let run = || -> Result<()> {
            for (slot, out) in rx {
                let item = &work_ref[slot];
                match out {
                    Outcome::Done(analysis) => {
                        conn.execute_batch("BEGIN IMMEDIATE")?;
                        match store_analysis(conn, &item.file, &analysis) {
                            Ok(n) => {
                                conn.execute_batch("COMMIT")?;
                                report.analyzed += 1;
                                report.regions_written += n;
                                report.audio_seconds += analysis.profile.duration_s();
                                for (span, _) in &analysis.regions {
                                    *report.regions_by_kind.entry(span.kind.as_str().to_string()).or_insert(0) += 1;
                                }
                            }
                            Err(e) => {
                                let _ = conn.execute_batch("ROLLBACK");
                                return Err(e);
                            }
                        }
                    }
                    Outcome::Failed(reason) => {
                        conn.execute(
                            "UPDATE files SET state = 'failed', failure = ?2, updated_at = ?3 WHERE id = ?1",
                            params![item.file.id, reason, now_unix()],
                        )?;
                        conn.execute(
                            "INSERT INTO file_events(file_id, kind, detail, at) VALUES (?1, 'failed', ?2, ?3)",
                            params![item.file.id, serde_json::json!({ "reason": reason }).to_string(), now_unix()],
                        )?;
                        report.failed += 1;
                        state.failed += 1;
                        if report.failures.len() < MAX_REPORTED_FAILURES {
                            report.failures.push(Failure {
                                rel_path: item.file.rel_path.clone().unwrap_or_default(),
                                reason,
                            });
                        } else {
                            report.failures_truncated = true;
                        }
                    }
                    Outcome::NeedsRescan => {
                        report.needs_rescan += 1;
                        state.skipped += 1;
                    }
                }
                state.done += 1;
                conn.execute(
                    "UPDATE jobs SET done = ?2, failed = ?3, skipped = ?4, updated_at = ?5 WHERE id = ?1",
                    params![job_id, state.done as i64, state.failed as i64, state.skipped as i64, now_unix()],
                )?;
                if progress(&state) == Control::Stop {
                    interrupted = true;
                    return Ok(());
                }
            }
            Ok(())
        };
        let result = run();
        stop.store(true, Ordering::Relaxed);
        result
    });
    outcome?;
    report.remaining = catalog.pending_analysis(opts.library.as_deref())?;
    if interrupted {
        return Err(CatalogError::Interrupted);
    }
    catalog.job_finish(job_id, "completed", None)?;
    Ok(report)
}
