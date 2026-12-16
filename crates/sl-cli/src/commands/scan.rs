//! `sound-library scan [library]`: hash, read metadata, import the
//! spreadsheet. Safe to rerun: unchanged files are skipped by size and
//! modification time, so an interrupted scan resumes where it stopped.

use crate::context::Context;
use serde_json::json;
use sl_catalog::{scan_library, CatalogError, ScanOptions};
use sl_core::{exit, Envelope, Timings};
use std::time::Instant;

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Library id from the configuration. All libraries when omitted.
    pub library: Option<String>,

    /// Re-hash every file even when size and modification time are unchanged.
    #[arg(long)]
    pub verify: bool,

    /// Worker threads for hashing.
    #[arg(long, value_name = "N")]
    pub jobs: Option<usize>,
}

pub fn run(ctx: &Context, args: &Args) -> Envelope {
    let mut timings = Timings::new();
    let config = match ctx.config("scan", &timings) {
        Ok(c) => c,
        Err(env) => return *env,
    };
    let targets: Vec<_> = match &args.library {
        Some(id) => match config.library(id) {
            Some(lib) => vec![lib.clone()],
            None => {
                let mut env = Envelope::failure(
                    "scan",
                    "unknown_library",
                    "no library with that id is configured",
                    exit::USAGE,
                );
                for lib in &config.libraries {
                    env.suggest(format!("sound-library scan {}", lib.id), "a configured library");
                }
                env.set_timings(&timings);
                return env;
            }
        },
        None => config.libraries.clone(),
    };
    let (mut catalog, journal) = match ctx.catalog_rw("scan", &config, &mut timings) {
        Ok(c) => c,
        Err(env) => return *env,
    };

    let mut env = Envelope::new("scan");
    let mut opts = ScanOptions { verify: args.verify, ..ScanOptions::default() };
    if let Some(jobs) = args.jobs {
        opts.threads = jobs.max(1);
    }
    let mut scanned = 0usize;
    for lib in &targets {
        let started = Instant::now();
        let mut reporter = ctx.reporter("scan", Some(&lib.id));
        match scan_library(&mut catalog, lib, &config.libraries, &opts, &mut reporter) {
            Ok(report) => {
                let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                timings.add(&format!("scan:{}", lib.id), elapsed);
                if report.failed > 0 {
                    env.degrade(
                        format!("library:{}", lib.id),
                        "files_failed",
                        Some(format!("{} files failed validation; see results", report.failed)),
                    );
                }
                if let Some(err) = &report.sheet.error {
                    env.degrade(format!("library:{}", lib.id), "sheet_unreadable", Some(err.clone()));
                }
                if !report.unsupported.is_empty() {
                    let n: u64 = report.unsupported.values().sum();
                    env.degrade(
                        format!("library:{}", lib.id),
                        "unsupported_formats",
                        Some(format!("{n} audio files in formats that are not indexed yet")),
                    );
                }
                let mut v = serde_json::to_value(&report).unwrap_or_default();
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("elapsed_ms".into(), json!((elapsed * 1000.0).round() / 1000.0));
                    obj.insert("journal_mode".into(), json!(journal.as_str()));
                }
                env.results.push(v);
                scanned += 1;
            }
            Err(CatalogError::Unavailable(message)) => {
                env.degrade(format!("library:{}", lib.id), "offline", Some(message));
            }
            Err(CatalogError::Interrupted) => {
                env.degrade(format!("library:{}", lib.id), "scan_interrupted", None);
                env.suggest(format!("sound-library scan {}", lib.id), "rerun to resume the scan");
            }
            Err(e) => {
                env.fail("scan_failed", e.to_string(), exit::ERROR);
                break;
            }
        }
    }
    if env.ok && scanned == 0 {
        env.fail(
            if targets.is_empty() { "no_libraries" } else { "library_unavailable" },
            if targets.is_empty() {
                "no library is configured"
            } else {
                "no library could be scanned; see degraded"
            },
            exit::UNAVAILABLE,
        );
    }
    env.coverage = catalog.coverage().ok();
    if let Ok(pending) = catalog.pending_analysis(None) {
        if pending > 0 {
            env.suggest("sound-library analyze", format!("{pending} files wait for regions and measurements"));
        }
    }
    env.set_timings(&timings);
    env
}
