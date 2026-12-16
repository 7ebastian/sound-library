//! `sound-library prune`: remove catalog entries and vector shards for library
//! IDs that are no longer listed in `config.toml`.

use crate::context::Context;
use serde::Serialize;
use sl_catalog::PruneReport;
use sl_core::{exit, Envelope, Timings};
use std::collections::BTreeSet;

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Report what would be pruned without modifying the catalog or vector store.
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Serialize)]
struct PruneOutput {
    #[serde(flatten)]
    catalog: PruneReport,
    vector_shards_pruned: Vec<String>,
}

pub fn run(ctx: &Context, args: &Args) -> Envelope {
    let mut timings = Timings::new();
    let config = match ctx.config("prune", &timings) {
        Ok(c) => c,
        Err(env) => return *env,
    };
    let (mut catalog, _mode) = match ctx.catalog_rw("prune", &config, &mut timings) {
        Ok(pair) => pair,
        Err(env) => return *env,
    };

    let configured_ids: Vec<&str> = config.libraries.iter().map(|l| l.id.as_str()).collect();
    let configured_set: BTreeSet<&str> = configured_ids.iter().copied().collect();

    let report = match timings.stage("catalog_prune", || {
        catalog.prune_unconfigured_libraries(&configured_ids, args.dry_run)
    }) {
        Ok(r) => r,
        Err(e) => {
            let mut env = Envelope::failure("prune", "catalog_error", e.to_string(), exit::ERROR);
            env.set_timings(&timings);
            return env;
        }
    };

    let mut vector_shards_pruned = Vec::new();
    let vectors_dir = config.store_dir("vectors");
    if vectors_dir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&vectors_dir) {
            let mut stale_dirs = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                if !configured_set.contains(name.as_str()) {
                    stale_dirs.push((name, path));
                }
            }
            stale_dirs.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, path) in stale_dirs {
                if !args.dry_run {
                    if let Err(e) = std::fs::remove_dir_all(&path) {
                        let mut env = Envelope::failure(
                            "prune",
                            "vector_prune_failed",
                            format!("failed to remove stale vector shard {name}: {e}"),
                            exit::ERROR,
                        );
                        env.set_timings(&timings);
                        return env;
                    }
                }
                vector_shards_pruned.push(name);
            }
        }
    }

    let mut env = Envelope::new("prune");
    env.coverage = timings.stage("coverage", || catalog.coverage()).ok();
    env.push_result(&PruneOutput { catalog: report, vector_shards_pruned });
    env.set_timings(&timings);
    env
}
