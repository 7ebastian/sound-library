//! Resumable region embedding job (U4/U5): decode and resample unembedded
//! catalog regions to mono at the worker's sample rate (32 kHz for CLAP2-Small),
//! batch clips to [`sl_vector::WorkerClient`], append and publish f16 shards
//! with [`sl_vector::ShardWriter`], verify checkpoint identity on every batch,
//! and update file state in the catalog.

use crate::{library_shard_dir, round3, QueryError, Result};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use sl_catalog::{Catalog, Control, FileFilter, FileRecord, FileState, Progress, RegionRecord};
use sl_core::{now_unix, Config, StoreState};
use sl_dsp::decode::{decode_region_with, Decoder};
use sl_dsp::resample::{resample_mono, to_mono};
use sl_vector::worker::MAX_ITEMS_PER_REQUEST;
use sl_vector::{load as load_shard, ModelIdentity, ShardWriter, WorkerClient, WorkerLauncher};
use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::Instant;

const MAX_REPORTED_FAILURES: usize = 50;
/// Cap raw PCM bytes per `embed_audio` RPC to keep worker memory bounded.
const MAX_BATCH_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct EmbedOptions {
    /// Restrict embedding to one library id, or embed every library when `None`.
    pub library: Option<String>,
    /// Stop after processing this many files (resumable on the next run).
    pub limit: Option<usize>,
    /// Regions sent per worker `embed_audio` request.
    pub batch_size: usize,
    /// CPU worker threads for decoding and resampling ahead of model inference.
    pub threads: usize,
}

impl Default for EmbedOptions {
    fn default() -> Self {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(8);
        EmbedOptions {
            library: None,
            limit: None,
            batch_size: 16,
            threads,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbedFailure {
    pub library: String,
    pub rel_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region_key: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LibraryEmbedReport {
    pub library: String,
    pub published: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    pub shard_vectors: usize,
    pub added_vectors: usize,
    pub files_embedded: u64,
    pub files_skipped: u64,
    pub files_failed: u64,
    pub checkpoint_reset: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EmbedReport {
    pub job_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<ModelIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    pub libraries: Vec<LibraryEmbedReport>,
    pub files_candidate: u64,
    pub files_embedded: u64,
    pub files_skipped: u64,
    pub files_failed: u64,
    pub files_offline: u64,
    pub regions_embedded: u64,
    pub regions_skipped: u64,
    pub regions_failed: u64,
    pub audio_seconds: f64,
    pub decode_resample_ms: f64,
    pub worker_infer_ms: f64,
    pub shard_write_ms: f64,
    pub remaining_files: u64,
    pub failures: Vec<EmbedFailure>,
    pub failures_truncated: bool,
}

fn checkpoint_meta_key(library_id: &str) -> String {
    format!("vector_checkpoint:{library_id}")
}

struct FileWork {
    file: FileRecord,
    path: PathBuf,
    regions: Vec<RegionRecord>,
}

struct DecodedRegion {
    key: String,
    samples: Vec<f32>,
    duration_s: f64,
}

struct DecodedFile {
    file_id: i64,
    rel_path: String,
    regions: Vec<DecodedRegion>,
    failures: Vec<(Option<String>, String)>,
    decode_ms: f64,
}

fn decode_file_regions(work: &FileWork, target_rate: u32, max_frames: usize) -> DecodedFile {
    let started = Instant::now();
    let rel_path = work.file.rel_path.clone().unwrap_or_default();
    let mut out = DecodedFile {
        file_id: work.file.id,
        rel_path,
        regions: Vec::with_capacity(work.regions.len()),
        failures: Vec::new(),
        decode_ms: 0.0,
    };

    let mut dec = match Decoder::open(&work.path) {
        Ok(d) => d,
        Err(e) => {
            out.failures.push((None, format!("decode open: {e}")));
            out.decode_ms = started.elapsed().as_secs_f64() * 1000.0;
            return out;
        }
    };

    for region in &work.regions {
        match decode_region_with(&mut dec, region.start_frame, region.end_frame) {
            Ok(buf) => {
                let mono = to_mono(&buf.samples, buf.channels);
                let mut resampled = resample_mono(&mono, buf.sample_rate, target_rate);
                if resampled.is_empty() {
                    out.failures.push((Some(region.key.clone()), "empty region after decode".into()));
                    continue;
                }
                if resampled.len() > max_frames {
                    resampled.truncate(max_frames);
                }
                if resampled.iter().any(|x| !x.is_finite()) {
                    for x in &mut resampled {
                        if !x.is_finite() {
                            *x = 0.0;
                        }
                    }
                }
                out.regions.push(DecodedRegion {
                    key: region.key.clone(),
                    samples: resampled,
                    duration_s: region.duration_s,
                });
            }
            Err(e) => {
                out.failures
                    .push((Some(region.key.clone()), format!("decode region: {e}")));
            }
        }
    }
    out.decode_ms = started.elapsed().as_secs_f64() * 1000.0;
    out
}

/// Convenience wrapper that connects to (or starts) the worker via `launcher`
/// before running [`embed_pending`].
pub fn embed_pending_with_launcher(
    catalog: &mut Catalog,
    config: &Config,
    launcher: &WorkerLauncher,
    start_worker: bool,
    opts: &EmbedOptions,
    progress: &mut dyn FnMut(&Progress) -> Control,
) -> Result<EmbedReport> {
    let mut client = if start_worker {
        launcher.connect_or_start()?
    } else {
        launcher.connect()?
    };
    embed_pending(catalog, config, &mut client, opts, progress)
}

/// Embed all unembedded catalog regions, appending to per-library f16 shards
/// and publishing verified generations. Stopping early via `progress` leaves
/// completed batches in the shard's pending log so rerunning resumes with zero
/// duplicate keys.
pub fn embed_pending(
    catalog: &mut Catalog,
    config: &Config,
    worker: &mut WorkerClient,
    opts: &EmbedOptions,
    progress: &mut dyn FnMut(&Progress) -> Control,
) -> Result<EmbedReport> {
    if config.data_root_state() == StoreState::VolumeAbsent {
        return Err(QueryError::Unavailable("the data volume is not mounted".into()));
    }
    let info = worker.info()?;
    let identity = info.identity.clone();
    let target_rate = info.sample_rate;
    let max_frames = info.max_frames;
    let batch_limit = opts.batch_size.clamp(1, MAX_ITEMS_PER_REQUEST);

    // Determine libraries to process.
    let mut lib_ids: BTreeSet<String> = BTreeSet::new();
    if let Some(lib) = &opts.library {
        lib_ids.insert(lib.clone());
    } else {
        let mut stmt = catalog
            .conn()
            .prepare("SELECT DISTINCT library_id FROM files WHERE state IN ('analyzed','embedded') ORDER BY library_id")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for r in rows {
            lib_ids.insert(r?);
        }
    }

    struct LibPlan {
        library_id: String,
        writer: ShardWriter,
        prev_published_len: Option<usize>,
        prev_published_matches: bool,
        checkpoint_reset: bool,
        work: Vec<FileWork>,
        already_in_shard: Vec<i64>,
        skipped_files: u64,
    }

    let mut plans: Vec<LibPlan> = Vec::new();
    let mut report = EmbedReport {
        identity: Some(identity.clone()),
        device: Some(info.device.clone()),
        ..EmbedReport::default()
    };
    let mut remaining_limit = opts.limit;

    for lib_id in lib_ids {
        // Detect encoder/checkpoint change and demote files back to `analyzed`
        // so every region gets re-embedded under the new checkpoint.
        let stored_identity: Option<ModelIdentity> = catalog
            .meta_get(&checkpoint_meta_key(&lib_id))?
            .and_then(|raw| serde_json::from_str(&raw).ok());
        let checkpoint_reset = stored_identity
            .as_ref()
            .is_some_and(|prev| prev != &identity);
        if checkpoint_reset {
            catalog.conn().execute(
                "UPDATE files SET state = 'analyzed', updated_at = ?2 \
                 WHERE library_id = ?1 AND state = 'embedded'",
                params![lib_id, now_unix()],
            )?;
        }

        let shard_dir = library_shard_dir(config, &lib_id);
        let prev_published = match load_shard(&shard_dir) {
            Ok(snap) => snap,
            Err(_) => None,
        };
        let prev_published_len = prev_published.as_ref().map(|s| s.len());
        let prev_published_matches = prev_published
            .as_ref()
            .is_some_and(|s| s.identity == identity);

        let writer = ShardWriter::open(&shard_dir, &identity)?;
        let filter = FileFilter {
            library: Some(lib_id.clone()),
            states: vec![FileState::Analyzed, FileState::Embedded],
            ..FileFilter::default()
        };
        let files = catalog.files(&filter)?;

        let online = config
            .library(&lib_id)
            .is_some_and(|l| l.root_state() == StoreState::Available);

        let mut work = Vec::new();
        let mut already_in_shard = Vec::new();
        let mut skipped_files = 0u64;
        let mut skipped_regions = 0u64;

        for file in files {
            let regions = catalog.regions_for_file(file.id)?;
            if regions.is_empty() {
                skipped_files += 1;
                continue;
            }
            let mut missing = Vec::new();
            for r in regions {
                if writer.contains(&r.key) {
                    skipped_regions += 1;
                } else {
                    missing.push(r);
                }
            }
            if missing.is_empty() {
                skipped_files += 1;
                if file.state == FileState::Analyzed {
                    already_in_shard.push(file.id);
                }
                continue;
            }
            if let Some(0) = remaining_limit {
                continue;
            }
            match catalog.resolve_path(config, &file) {
                Some(path) if online && path.is_file() => {
                    work.push(FileWork { file, path, regions: missing });
                    if let Some(lim) = remaining_limit.as_mut() {
                        *lim -= 1;
                    }
                }
                _ => {
                    report.files_offline += 1;
                }
            }
        }

        report.files_candidate += work.len() as u64;
        report.files_skipped += skipped_files;
        report.regions_skipped += skipped_regions;

        plans.push(LibPlan {
            library_id: lib_id,
            writer,
            prev_published_len,
            prev_published_matches,
            checkpoint_reset,
            work,
            already_in_shard,
            skipped_files,
        });
    }

    let job_id = catalog.job_start("embed", opts.library.as_deref(), report.files_candidate)?;
    report.job_id = job_id;
    let mut progress_state = Progress {
        total: report.files_candidate,
        done: 0,
        failed: 0,
        skipped: report.files_skipped,
    };

    let mut interrupted = false;
    let mut decode_ms_total = 0.0f64;
    let mut infer_ms_total = 0.0f64;
    let mut shard_ms_total = 0.0f64;

    for plan in plans {
        let mut lib_report = LibraryEmbedReport {
            library: plan.library_id.clone(),
            files_skipped: plan.skipped_files,
            checkpoint_reset: plan.checkpoint_reset,
            ..LibraryEmbedReport::default()
        };
        let mut writer = plan.writer;
        let mut ready_files: Vec<i64> = plan.already_in_shard;
        let mut appended_in_lib = 0usize;

        if !plan.work.is_empty() {
            let work_ref = &plan.work;
            let threads = opts.threads.clamp(1, 16).min(work_ref.len().max(1));
            let next_slot = AtomicUsize::new(0);
            let stop_decode = AtomicBool::new(false);

            let run_result: Result<()> = std::thread::scope(|scope| {
                let (tx, rx) = mpsc::sync_channel::<DecodedFile>(threads * 2);
                for _ in 0..threads {
                    let tx = tx.clone();
                    let next_slot = &next_slot;
                    let stop_decode = &stop_decode;
                    scope.spawn(move || loop {
                        if stop_decode.load(Ordering::Relaxed) {
                            break;
                        }
                        let slot = next_slot.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = work_ref.get(slot) else { break };
                        let decoded = decode_file_regions(item, target_rate, max_frames);
                        if tx.send(decoded).is_err() {
                            break;
                        }
                    });
                }
                drop(tx);

                let mut batch_keys: Vec<String> = Vec::with_capacity(batch_limit);
                let mut batch_clips: Vec<Vec<f32>> = Vec::with_capacity(batch_limit);
                let mut batch_bytes: usize = 0;
                let mut batch_ready_files: Vec<i64> = Vec::new();
                let mut seen_batch_keys: HashSet<String> = HashSet::new();

                let flush_batch = |worker: &mut WorkerClient,
                                   writer: &mut ShardWriter,
                                   batch_keys: &mut Vec<String>,
                                   batch_clips: &mut Vec<Vec<f32>>,
                                   batch_bytes: &mut usize,
                                   seen_batch_keys: &mut HashSet<String>,
                                   batch_ready_files: &mut Vec<i64>,
                                   ready_files: &mut Vec<i64>,
                                   appended_in_lib: &mut usize,
                                   report: &mut EmbedReport,
                                   infer_ms_total: &mut f64,
                                   shard_ms_total: &mut f64|
                 -> Result<()> {
                    if batch_keys.is_empty() {
                        ready_files.append(batch_ready_files);
                        return Ok(());
                    }
                    let slices: Vec<&[f32]> = batch_clips.iter().map(|c| c.as_slice()).collect();
                    let t_inf = Instant::now();
                    let embeddings = worker.embed_audio(target_rate, &slices)?;
                    *infer_ms_total += t_inf.elapsed().as_secs_f64() * 1000.0;

                    // Verify checkpoint identity on every response so mixed
                    // checkpoints can never land in one shard.
                    embeddings.identity.ensure_matches(&identity)?;
                    report.device = Some(embeddings.device.clone());

                    let t_sh = Instant::now();
                    let added = writer.append(batch_keys, &embeddings.vectors)?;
                    *shard_ms_total += t_sh.elapsed().as_secs_f64() * 1000.0;

                    *appended_in_lib += added;
                    report.regions_embedded += added as u64;
                    ready_files.append(batch_ready_files);
                    batch_keys.clear();
                    batch_clips.clear();
                    *batch_bytes = 0;
                    seen_batch_keys.clear();
                    Ok(())
                };

                for decoded in rx {
                    decode_ms_total += decoded.decode_ms;
                    let had_failures = !decoded.failures.is_empty();
                    for (rkey, reason) in decoded.failures {
                        report.regions_failed += 1;
                        if report.failures.len() < MAX_REPORTED_FAILURES {
                            report.failures.push(EmbedFailure {
                                library: plan.library_id.clone(),
                                rel_path: decoded.rel_path.clone(),
                                region_key: rkey,
                                reason,
                            });
                        } else {
                            report.failures_truncated = true;
                        }
                    }

                    for reg in decoded.regions {
                        if writer.contains(&reg.key) || !seen_batch_keys.insert(reg.key.clone()) {
                            continue;
                        }
                        let clip_bytes = reg.samples.len() * 4;
                        if !batch_keys.is_empty()
                            && (batch_keys.len() >= batch_limit
                                || batch_bytes + clip_bytes > MAX_BATCH_BYTES)
                        {
                            flush_batch(
                                worker,
                                &mut writer,
                                &mut batch_keys,
                                &mut batch_clips,
                                &mut batch_bytes,
                                &mut seen_batch_keys,
                                &mut batch_ready_files,
                                &mut ready_files,
                                &mut appended_in_lib,
                                &mut report,
                                &mut infer_ms_total,
                                &mut shard_ms_total,
                            )?;
                        }
                        report.audio_seconds += reg.duration_s;
                        batch_bytes += clip_bytes;
                        batch_keys.push(reg.key);
                        batch_clips.push(reg.samples);
                    }

                    if had_failures {
                        lib_report.files_failed += 1;
                        report.files_failed += 1;
                        progress_state.failed += 1;
                    } else {
                        batch_ready_files.push(decoded.file_id);
                    }

                    // Flush per file boundary when batch is full, or before stopping.
                    let should_stop = {
                        progress_state.done += 1;
                        let _ = catalog.job_progress(
                            job_id,
                            progress_state.total,
                            progress_state.done,
                            progress_state.failed,
                            progress_state.skipped,
                        );
                        progress(&progress_state) == Control::Stop
                    };
                    if should_stop {
                        // Persist the in-flight batch to pending files before stopping
                        // so completed work is kept and resumed cleanly.
                        flush_batch(
                            worker,
                            &mut writer,
                            &mut batch_keys,
                            &mut batch_clips,
                            &mut batch_bytes,
                            &mut seen_batch_keys,
                            &mut batch_ready_files,
                            &mut ready_files,
                            &mut appended_in_lib,
                            &mut report,
                            &mut infer_ms_total,
                            &mut shard_ms_total,
                        )?;
                        stop_decode.store(true, Ordering::Relaxed);
                        interrupted = true;
                        break;
                    }
                }

                if !interrupted {
                    flush_batch(
                        worker,
                        &mut writer,
                        &mut batch_keys,
                        &mut batch_clips,
                        &mut batch_bytes,
                        &mut seen_batch_keys,
                        &mut batch_ready_files,
                        &mut ready_files,
                        &mut appended_in_lib,
                        &mut report,
                        &mut infer_ms_total,
                        &mut shard_ms_total,
                    )?;
                }
                Ok(())
            });
            run_result?;
        }

        if interrupted {
            // Pending rows are safely flushed on disk; leave them unpublished so
            // readers see the last complete generation and the next run resumes.
            break;
        }

        let has_unpublished_rows = appended_in_lib > 0
            || (!writer.is_empty()
                && (!plan.prev_published_matches
                    || plan.prev_published_len != Some(writer.len())));

        if has_unpublished_rows {
            let t_pub = Instant::now();
            let pub_report = writer.publish()?;
            shard_ms_total += t_pub.elapsed().as_secs_f64() * 1000.0;
            lib_report.published = true;
            lib_report.generation = Some(pub_report.generation);
            lib_report.shard_vectors = pub_report.count;
            lib_report.added_vectors = pub_report.added;
            catalog.meta_set(
                &checkpoint_meta_key(&plan.library_id),
                &serde_json::to_string(&identity).unwrap_or_default(),
            )?;
        } else {
            lib_report.shard_vectors = plan.prev_published_len.unwrap_or(0);
        }

        for fid in ready_files {
            if catalog.mark_embedded(fid)? {
                lib_report.files_embedded += 1;
                report.files_embedded += 1;
            }
        }
        report.libraries.push(lib_report);
    }

    report.decode_resample_ms = round3(decode_ms_total);
    report.worker_infer_ms = round3(infer_ms_total);
    report.shard_write_ms = round3(shard_ms_total);
    report.audio_seconds = round3(report.audio_seconds);

    report.remaining_files = count_remaining_analyzed(catalog, opts.library.as_deref())?;

    if interrupted {
        return Err(QueryError::Interrupted);
    }
    catalog.job_finish(job_id, "completed", None)?;
    Ok(report)
}

fn count_remaining_analyzed(catalog: &Catalog, library: Option<&str>) -> Result<u64> {
    let n: i64 = catalog.conn().query_row(
        "SELECT COUNT(*) FROM files WHERE (?1 IS NULL OR library_id = ?1) AND state = 'analyzed'",
        params![library],
        |r| r.get(0),
    )?;
    Ok(n as u64)
}
