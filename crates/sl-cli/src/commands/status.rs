//! `sound-library status`: each store, the worker, every library, coverage
//! and recent jobs. Paths are never printed: libraries and stores are named
//! by id, so no absolute library path reaches result text.

use crate::context::{short_prefix, Context};
use serde_json::json;
use sl_core::{Envelope, StoreState, Timings};
use sl_ledger::{Ledger, ListFilter, State as ComparisonState};
use std::collections::HashMap;

#[derive(clap::Args, Debug)]
pub struct Args {}

pub fn run(ctx: &Context, _args: &Args) -> Envelope {
    let mut timings = Timings::new();
    let config = match ctx.config("status", &timings) {
        Ok(c) => c,
        Err(env) => return *env,
    };
    let mut env = Envelope::new("status");

    // 1. Catalog on the data root.
    let catalog = timings.stage("catalog_open", || ctx.catalog_ro(&config));
    let catalog = match catalog {
        Ok(c) => {
            let journal = c.journal_mode().unwrap_or_else(|_| "unknown".into());
            env.push_result(&json!({
                "kind": "store", "id": "catalog", "state": "available",
                "journal_mode": journal, "schema_version": sl_catalog::SCHEMA_VERSION,
                "analysis_version": sl_dsp::ANALYSIS_VERSION,
            }));
            Some(c)
        }
        Err(("uninitialized", detail)) => {
            env.push_result(&json!({
                "kind": "store", "id": "catalog", "state": "uninitialized", "reason": detail,
            }));
            env.suggest("sound-library scan", "nothing is catalogued yet");
            None
        }
        Err((reason, detail)) => {
            env.push_result(&json!({
                "kind": "store", "id": "catalog", "state": "unavailable", "reason": reason,
            }));
            env.degrade("catalog", reason, Some(detail));
            None
        }
    };

    // 2. Vector shards on the data root, inspected per library.
    let mut lib_vector_counts: HashMap<String, u64> = HashMap::new();
    timings.stage("vectors_check", || {
        if config.data_root_state() == StoreState::VolumeAbsent {
            env.push_result(&json!({
                "kind": "store", "id": "vectors", "state": "unavailable", "reason": "volume_absent",
            }));
            return;
        }
        let mut total_vectors: u64 = 0;
        let mut any_available = false;
        let mut any_corrupt = false;
        let mut shards_json = Vec::new();
        for lib in &config.libraries {
            let shard_dir = sl_query::library_shard_dir(&config, &lib.id);
            match sl_vector::load(&shard_dir) {
                Ok(Some(snap)) => {
                    any_available = true;
                    let count = snap.len() as u64;
                    total_vectors += count;
                    lib_vector_counts.insert(lib.id.clone(), count);
                    let ann_present =
                        sl_vector::ann::index_path(&shard_dir, snap.generation).is_file();
                    if !snap.rejected.is_empty() {
                        env.degrade(
                            format!("vectors:{}", lib.id),
                            "generation_fallback",
                            Some(format!(
                                "fell back to verified generation {} after {} newer generation(s) failed verification",
                                snap.generation,
                                snap.rejected.len()
                            )),
                        );
                    }
                    shards_json.push(json!({
                        "library": lib.id,
                        "state": "available",
                        "generation": snap.generation,
                        "vectors": count,
                        "model": snap.identity.model,
                        "dim": snap.identity.dim,
                        "checkpoint_prefix": short_prefix(&snap.identity.checkpoint_sha256),
                        "ann_index": ann_present,
                    }));
                }
                Ok(None) => {
                    lib_vector_counts.insert(lib.id.clone(), 0);
                    shards_json.push(json!({
                        "library": lib.id,
                        "state": "uninitialized",
                        "vectors": 0,
                    }));
                }
                Err(_) => {
                    any_corrupt = true;
                    lib_vector_counts.insert(lib.id.clone(), 0);
                    shards_json.push(json!({
                        "library": lib.id,
                        "state": "corrupt",
                        "vectors": 0,
                    }));
                    env.degrade(
                        format!("vectors:{}", lib.id),
                        "corrupt",
                        Some(format!("vector shard for {} failed checksum verification", lib.id)),
                    );
                }
            }
        }
        let state = if any_corrupt && !any_available {
            "corrupt"
        } else if any_available {
            "available"
        } else {
            "uninitialized"
        };
        env.push_result(&json!({
            "kind": "store",
            "id": "vectors",
            "state": state,
            "total_vectors": total_vectors,
            "shards": shards_json,
        }));
    });

    // 3. Durable project ledger (never created by status).
    timings.stage("ledger_check", || {
        if !config.ledger_path.is_file() {
            env.push_result(&json!({ "kind": "store", "id": "ledger", "state": "absent" }));
            return;
        }
        match Ledger::open(&config.ledger_path) {
            Ok(ledger) => {
                let open_count = ledger
                    .list(&ListFilter {
                        state: Some(ComparisonState::Open),
                        ..ListFilter::default()
                    })
                    .map(|v| v.len())
                    .unwrap_or(0);
                let total_count = ledger
                    .list(&ListFilter::default())
                    .map(|v| v.len())
                    .unwrap_or(open_count);
                env.push_result(&json!({
                    "kind": "store",
                    "id": "ledger",
                    "state": "available",
                    "schema_version": sl_ledger::SCHEMA_VERSION,
                    "open_comparisons": open_count,
                    "comparisons": total_count,
                }));
            }
            Err(e) => {
                env.push_result(&json!({
                    "kind": "store",
                    "id": "ledger",
                    "state": "unavailable",
                    "reason": e.code(),
                }));
                env.degrade("ledger", e.code(), None);
            }
        }
    });

    // 4. Local embedding worker (non-starting probe only).
    timings.stage("worker_check", || {
        let launcher = ctx.worker_launcher(&config);
        let launcher_configured = launcher.program.is_some();
        match launcher.connect().and_then(|mut client| client.info()) {
            Ok(info) => {
                env.push_result(&json!({
                    "kind": "worker",
                    "id": "embedding",
                    "state": "available",
                    "model": info.identity.model,
                    "device": info.device,
                    "dim": info.identity.dim,
                    "sample_rate": info.sample_rate,
                    "checkpoint_prefix": short_prefix(&info.identity.checkpoint_sha256),
                    "launcher_configured": launcher_configured,
                }));
            }
            Err(_) => {
                let (state, reason) = if launcher_configured {
                    ("stopped", "not_running")
                } else {
                    ("unavailable", "not_configured")
                };
                env.push_result(&json!({
                    "kind": "worker",
                    "id": "embedding",
                    "state": state,
                    "reason": reason,
                    "launcher_configured": launcher_configured,
                }));
            }
        }
    });

    // 5. Libraries, coverage, pending analysis and pending embedding.
    let coverage = catalog.as_ref().and_then(|c| timings.stage("coverage", || c.coverage().ok()));
    for lib in &config.libraries {
        let state = lib.root_state();
        let cov = coverage
            .as_ref()
            .and_then(|c| c.libraries.iter().find(|l| l.library == lib.id).cloned());
        let pending_analysis = catalog
            .as_ref()
            .and_then(|c| c.pending_analysis(Some(&lib.id)).ok())
            .unwrap_or(0);
        let lib_vectors = lib_vector_counts.get(&lib.id).copied().unwrap_or(0);
        let pending_embedding = cov
            .as_ref()
            .map(|c| c.regions.saturating_sub(lib_vectors))
            .unwrap_or(0);
        env.push_result(&json!({
            "kind": "library",
            "id": lib.id,
            "name": lib.display_name(),
            "state": if state == StoreState::Available { "online" } else { "offline" },
            "sheet_configured": lib.sheet.is_some(),
            "scanned": cov.is_some(),
            "coverage": cov,
            "vectors": lib_vectors,
            "pending_analysis": pending_analysis,
            "pending_embedding": pending_embedding,
        }));
        if state != StoreState::Available {
            let reason = if state == StoreState::VolumeAbsent {
                "volume_absent"
            } else {
                "root_absent"
            };
            env.degrade(format!("library:{}", lib.id), reason, None);
        } else if cov.is_none() && catalog.is_some() {
            env.suggest(
                format!("sound-library scan {}", lib.id),
                "this library has not been scanned",
            );
        }
        if pending_analysis > 0 {
            env.suggest(
                "sound-library analyze",
                format!("{pending_analysis} files in {} wait for regions and measurements", lib.id),
            );
        }
        if pending_embedding > 0 {
            env.suggest(
                "sound-library embed",
                format!("{pending_embedding} analysed regions in {} lack vectors", lib.id),
            );
        }
        if let Some(c) = &cov {
            if c.failed > 0 {
                env.degrade(
                    format!("library:{}", lib.id),
                    "files_failed",
                    Some(format!("{} files failed validation or decoding", c.failed)),
                );
            }
        }
    }
    if config.libraries.is_empty() {
        env.suggest(
            "sound-library status",
            "add a [[libraries]] entry to the configuration first",
        );
    }

    if let Some(c) = &catalog {
        if let Ok(jobs) = c.jobs(5) {
            for job in jobs {
                if job.state == "running" || job.state == "interrupted" {
                    let command = match job.kind.as_str() {
                        "scan" => match &job.library_id {
                            Some(l) => format!("sound-library scan {l}"),
                            None => "sound-library scan".into(),
                        },
                        other => format!("sound-library {other}"),
                    };
                    env.suggest(
                        command,
                        format!("job {} did not finish; rerunning resumes it", job.id),
                    );
                }
                let mut v = serde_json::to_value(&job).unwrap_or_default();
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("kind".into(), json!("job"));
                    obj.insert("job".into(), json!(job.kind));
                }
                env.results.push(v);
            }
        }
    }

    env.coverage = coverage;
    env.set_timings(&timings);
    env
}
