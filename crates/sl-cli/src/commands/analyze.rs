//! `sound-library analyze`: regions and measurements for every playable file.
//! Each file is committed on its own, so rerunning resumes after any stop.

use crate::context::Context;
use serde_json::json;
use sl_catalog::{analyze_pending, AnalyzeOptions, CatalogError};
use sl_core::{exit, Envelope, Timings};
use std::time::Instant;

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Only this library.
    #[arg(long, value_name = "ID")]
    pub library: Option<String>,

    /// Redo files that are already analysed.
    #[arg(long)]
    pub force: bool,

    /// Also retry files whose earlier decode failed.
    #[arg(long)]
    pub retry_failed: bool,

    /// Stop after this many files.
    #[arg(long, value_name = "N")]
    pub limit: Option<usize>,

    /// Worker threads.
    #[arg(long, value_name = "N")]
    pub jobs: Option<usize>,
}

pub fn run(ctx: &Context, args: &Args) -> Envelope {
    let mut timings = Timings::new();
    let config = match ctx.config("analyze", &timings) {
        Ok(c) => c,
        Err(env) => return *env,
    };
    if let Some(id) = &args.library {
        if config.library(id).is_none() {
            let mut env = Envelope::failure(
                "analyze",
                "unknown_library",
                "no library with that id is configured",
                exit::USAGE,
            );
            env.set_timings(&timings);
            return env;
        }
    }
    let (mut catalog, _) = match ctx.catalog_rw("analyze", &config, &mut timings) {
        Ok(c) => c,
        Err(env) => return *env,
    };

    let mut env = Envelope::new("analyze");
    let mut opts = AnalyzeOptions {
        library: args.library.clone(),
        force: args.force,
        retry_failed: args.retry_failed,
        limit: args.limit,
        ..AnalyzeOptions::default()
    };
    if let Some(jobs) = args.jobs {
        opts.threads = jobs.max(1);
    }
    let started = Instant::now();
    let mut reporter = ctx.reporter("analyze", args.library.as_deref());
    match analyze_pending(&mut catalog, &config, &opts, &mut reporter) {
        Ok(report) => {
            let elapsed = started.elapsed().as_secs_f64() * 1000.0;
            timings.add("analyze", elapsed);
            if report.failed > 0 {
                env.degrade("analysis", "files_failed", Some(format!("{} files failed to decode; see results", report.failed)));
            }
            if report.offline > 0 {
                env.degrade("analysis", "library_offline", Some(format!("{} files are in a library that is offline", report.offline)));
            }
            if report.needs_rescan > 0 {
                env.degrade("analysis", "needs_rescan", Some(format!("{} files changed on disk since the last scan", report.needs_rescan)));
                env.suggest("sound-library scan", "pick up files that changed on disk");
            }
            if report.remaining > 0 {
                env.suggest("sound-library analyze", format!("{} files still wait for analysis", report.remaining));
            }
            let realtime = if elapsed > 0.0 { report.audio_seconds / (elapsed / 1000.0) } else { 0.0 };
            let mut v = serde_json::to_value(&report).unwrap_or_default();
            if let Some(obj) = v.as_object_mut() {
                obj.insert("elapsed_ms".into(), json!((elapsed * 1000.0).round() / 1000.0));
                obj.insert("times_realtime".into(), json!((realtime * 10.0).round() / 10.0));
                obj.insert("threads".into(), json!(opts.threads));
                obj.insert("analysis_version".into(), json!(sl_dsp::ANALYSIS_VERSION));
            }
            env.results.push(v);
        }
        Err(CatalogError::Interrupted) => {
            env.degrade("analysis", "interrupted", None);
            env.suggest("sound-library analyze", "rerun to resume");
        }
        Err(e) => env.fail("analyze_failed", e.to_string(), exit::ERROR),
    }
    env.coverage = catalog.coverage().ok();
    env.set_timings(&timings);
    env
}
