//! `sound-library validate-export <DIR>`: run the Web Audio export validation
//! preset on an exported consumer folder (re-decoding every delivery file,
//! applying loop crossfade splice + manifest gain, and verifying peak ceiling,
//! loop legality, decoded PCM memory, and mono compatibility).

use crate::commands::recipe::mix_failure;
use crate::context::Context;
use sl_core::{exit, Envelope, Timings};
use sl_mix::{validate_export, validate_export_with_ffmpeg, DEFAULT_PEAK_CEILING_DBFS};
use std::path::PathBuf;

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Export directory containing `manifest.json` and encoded audio files.
    #[arg(value_name = "DIR")]
    pub dir: PathBuf,

    /// Hard peak ceiling in dBFS enforced on post-splice, post-gain audio.
    #[arg(
        long = "ceiling-db",
        value_name = "DB",
        default_value_t = DEFAULT_PEAK_CEILING_DBFS,
        allow_hyphen_values = true
    )]
    pub ceiling_db: f64,

    /// Custom ffmpeg binary path.
    #[arg(long, value_name = "PATH")]
    pub ffmpeg: Option<PathBuf>,
}

pub fn run(_ctx: &Context, args: &Args) -> Envelope {
    let mut timings = Timings::new();
    let res = timings.stage("validate_export", || match &args.ffmpeg {
        Some(ff) => validate_export_with_ffmpeg(&args.dir, args.ceiling_db, ff),
        None => validate_export(&args.dir, args.ceiling_db),
    });
    match res {
        Ok(report) => {
            let mut env = if report.passed {
                Envelope::new("validate-export")
            } else {
                let failed: Vec<&str> =
                    report.assets.iter().filter(|a| !a.passed).map(|a| a.file.as_str()).collect();
                Envelope::failure(
                    "validate-export",
                    "validation_failed",
                    format!(
                        "{} asset(s) failed export QA (ceiling {:.2} dBFS): {}",
                        failed.len(),
                        args.ceiling_db,
                        failed.join(", ")
                    ),
                    exit::ERROR,
                )
            };
            env.push_result(&report);
            env.set_timings(&timings);
            env
        }
        Err(e) => mix_failure("validate-export", e, &timings),
    }
}
