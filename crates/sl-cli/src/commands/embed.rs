//! `sound-library embed`: decode and resample analysed regions to the worker's
//! rate, request embeddings from the local worker and publish verified f16
//! shards per library. Safe to rerun after interruption.

use crate::context::{query_error_envelope, Context};
use serde_json::json;
use sl_core::{exit, Envelope, Timings};
use sl_query::{embed_pending_with_launcher, EmbedOptions, QueryError};
use std::time::Instant;

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Only embed this library.
    #[arg(long, value_name = "ID")]
    pub library: Option<String>,

    /// Regions sent per worker batch.
    #[arg(long, value_name = "N")]
    pub batch_size: Option<usize>,

    /// CPU threads for decoding and resampling ahead of inference.
    #[arg(long, alias = "jobs", value_name = "N")]
    pub threads: Option<usize>,

    /// Stop after this many files (resumable on rerun).
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,

    /// Connect to a running worker only; do not start one automatically.
    #[arg(long)]
    pub no_start: bool,
}

pub fn run(ctx: &Context, args: &Args) -> Envelope {
    let mut timings = Timings::new();
    let config = match ctx.config("embed", &timings) {
        Ok(c) => c,
        Err(env) => return *env,
    };
    if let Some(id) = &args.library {
        if config.library(id).is_none() {
            let mut env = Envelope::failure(
                "embed",
                "unknown_library",
                "no library with that id is configured",
                exit::USAGE,
            );
            env.set_timings(&timings);
            return env;
        }
    }
    let (mut catalog, _) = match ctx.catalog_rw("embed", &config, &mut timings) {
        Ok(c) => c,
        Err(env) => return *env,
    };

    let mut opts = EmbedOptions {
        library: args.library.clone(),
        limit: args.limit,
        ..EmbedOptions::default()
    };
    if let Some(batch) = args.batch_size {
        opts.batch_size = batch.max(1);
    }
    if let Some(threads) = args.threads {
        opts.threads = threads.max(1);
    }

    let launcher = ctx.worker_launcher(&config);
    let started = Instant::now();
    let mut reporter = ctx.reporter("embed", args.library.as_deref());

    match embed_pending_with_launcher(
        &mut catalog,
        &config,
        &launcher,
        !args.no_start,
        &opts,
        &mut reporter,
    ) {
        Ok(report) => {
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            timings.add("decode_resample", report.decode_resample_ms);
            timings.add("worker_infer", report.worker_infer_ms);
            timings.add("shard_write", report.shard_write_ms);
            timings.add("embed", elapsed_ms);

            let mut env = Envelope::new("embed");
            if report.files_failed > 0 || report.regions_failed > 0 {
                env.degrade(
                    "embedding",
                    "regions_failed",
                    Some(format!(
                        "{} file(s) and {} region(s) failed embedding; see results",
                        report.files_failed, report.regions_failed
                    )),
                );
            }
            if report.files_offline > 0 {
                env.degrade(
                    "embedding",
                    "library_offline",
                    Some(format!("{} file(s) are in a library that is offline", report.files_offline)),
                );
            }
            if report.remaining_files > 0 {
                env.suggest(
                    "sound-library embed",
                    format!("{} file(s) still wait for region vectors", report.remaining_files),
                );
            }
            let realtime = if elapsed_ms > 0.0 {
                report.audio_seconds / (elapsed_ms / 1000.0)
            } else {
                0.0
            };
            let mut v = serde_json::to_value(&report).unwrap_or_default();
            if let Some(obj) = v.as_object_mut() {
                obj.insert("elapsed_ms".into(), json!((elapsed_ms * 1000.0).round() / 1000.0));
                obj.insert("times_realtime".into(), json!((realtime * 10.0).round() / 10.0));
                obj.insert("threads".into(), json!(opts.threads));
                obj.insert("batch_size".into(), json!(opts.batch_size));
            }
            env.results.push(v);
            env.coverage = catalog.coverage().ok();
            env.set_timings(&timings);
            env
        }
        Err(QueryError::Interrupted) => {
            let mut env = Envelope::new("embed");
            env.degrade("embedding", "interrupted", None);
            env.suggest("sound-library embed", "rerun to resume");
            env.coverage = catalog.coverage().ok();
            env.set_timings(&timings);
            env
        }
        Err(e) => {
            let mut env = query_error_envelope("embed", e, &timings);
            env.coverage = catalog.coverage().ok();
            env
        }
    }
}
