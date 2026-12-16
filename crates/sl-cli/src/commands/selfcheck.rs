//! Hidden checks. `selfcheck journal` runs the interrupted-write check on the
//! data root and records which SQLite journal mode the catalog uses (KTD1).
//! `selfcheck journal-writer` is the child process that check kills.

use crate::context::Context;
use sl_catalog::{journal, JournalMode};
use sl_core::{exit, Envelope, StoreState, Timings};
use std::path::PathBuf;

#[derive(clap::Args, Debug)]
pub struct Args {
    #[command(subcommand)]
    pub check: Check,
}

#[derive(clap::Subcommand, Debug)]
pub enum Check {
    /// Kill a writer mid-commit several times and record the journal mode.
    Journal,
    /// Commit batches until killed. Started by `selfcheck journal`.
    JournalWriter {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        mode: String,
    },
}

pub fn run(ctx: &Context, args: &Args) -> Envelope {
    let mut timings = Timings::new();
    match &args.check {
        Check::JournalWriter { db, mode } => {
            let mode = if mode == "wal" { JournalMode::Wal } else { JournalMode::Rollback };
            // Runs until the parent kills it; only an error returns.
            let mut env = Envelope::new("selfcheck");
            if let Err(e) = journal::journal_writer(db, mode) {
                env.fail("writer_failed", e.to_string(), exit::ERROR);
            }
            env.set_timings(&timings);
            env
        }
        Check::Journal => {
            let config = match ctx.config("selfcheck", &timings) {
                Ok(c) => c,
                Err(env) => return *env,
            };
            let mut env = Envelope::new("selfcheck");
            if config.data_root_state() == StoreState::VolumeAbsent {
                env.fail("catalog_unavailable", "the data volume is not mounted", exit::UNAVAILABLE);
                env.degrade("catalog", "volume_absent", None);
                env.set_timings(&timings);
                return env;
            }
            if let Err(e) = config.ensure_data_root() {
                env.fail("catalog_unavailable", e, exit::UNAVAILABLE);
                env.set_timings(&timings);
                return env;
            }
            let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("sound-library"));
            match timings.stage("journal_check", || journal::run_journal_check(&config.catalog_dir(), &exe)) {
                Ok(report) => env.push_result(&report),
                Err(e) => env.fail("journal_check_failed", e.to_string(), exit::ERROR),
            }
            env.set_timings(&timings);
            env
        }
    }
}
