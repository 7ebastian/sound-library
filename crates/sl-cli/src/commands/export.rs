//! `sound-library export`: encode rendered stems into a consumer folder with a
//! validated runtime manifest, or activate/revert to an earlier export snapshot
//! (R16, KTD8).

use crate::commands::recipe::mix_failure;
use crate::context::Context;
use clap::ValueEnum;
use sl_core::{exit, Envelope, Timings};
use sl_mix::{
    activate, export, ExportOptions, Format, LayerRef, Store, DEFAULT_PEAK_CEILING_DBFS,
};
use std::path::PathBuf;

#[derive(ValueEnum, Debug, Clone, Copy)]
pub enum FormatArg {
    M4a,
    Wav,
    #[value(name = "webm-opus", alias = "webm_opus", alias = "opus", alias = "webm")]
    WebmOpus,
}

impl From<FormatArg> for Format {
    fn from(f: FormatArg) -> Self {
        match f {
            FormatArg::M4a => Format::M4a,
            FormatArg::Wav => Format::Wav,
            FormatArg::WebmOpus => Format::WebmOpus,
        }
    }
}

#[derive(clap::Args, Debug)]
pub struct Args {
    #[command(subcommand)]
    pub action: ExportAction,
}

#[derive(clap::Subcommand, Debug)]
pub enum ExportAction {
    /// Encode selected layers of a rendered recipe and activate them in --out.
    Run {
        #[arg(value_name = "RECIPE_ID")]
        recipe_id: String,
        #[arg(long, value_name = "DIR")]
        store: PathBuf,
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
        #[arg(long, value_enum, default_value_t = FormatArg::M4a)]
        format: FormatArg,
        /// Fold crossfades into loop bodies and export loop bodies alone.
        #[arg(long)]
        bake_loops: bool,
        /// Select specific layers (`role` or `role:variant`). Repeatable.
        #[arg(long = "layer", value_name = "ROLE[:VARIANT]")]
        layers: Vec<String>,
        /// Override exported manifest gain_db (`role[:variant]=db`). Repeatable.
        #[arg(long = "gain-db", value_name = "ROLE[:VARIANT]=DB", allow_hyphen_values = true)]
        gain_db: Vec<String>,
        /// Hard peak ceiling in dBFS enforced on re-decoded, post-splice, post-gain audio.
        #[arg(
            long = "ceiling-db",
            value_name = "DB",
            default_value_t = DEFAULT_PEAK_CEILING_DBFS,
            allow_hyphen_values = true
        )]
        ceiling_db: f64,
        /// Allow exports that exceed --ceiling-db (still reported in QA).
        #[arg(long)]
        allow_clip: bool,
        /// Custom ffmpeg binary path.
        #[arg(long, value_name = "PATH")]
        ffmpeg: Option<PathBuf>,
        /// Custom ffprobe binary path.
        #[arg(long, value_name = "PATH")]
        ffprobe: Option<PathBuf>,
    },
    /// Activate or revert to an earlier staged export revision in --out.
    Activate {
        #[arg(value_name = "REVISION")]
        revision: String,
        #[arg(long, value_name = "DIR")]
        store: PathBuf,
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
    },
}

pub fn run(ctx: &Context, args: &Args) -> Envelope {
    let mut timings = Timings::new();
    match &args.action {
        ExportAction::Run {
            recipe_id,
            store,
            out,
            format,
            bake_loops,
            layers,
            gain_db,
            ceiling_db,
            allow_clip,
            ffmpeg,
            ffprobe,
        } => {
            if let Some(env) = crate::context::reject_if_inside_library(ctx, "export", "--out", out, &timings) {
                return env;
            }
            if let Some(env) = crate::context::reject_if_inside_library(ctx, "export", "--store", store, &timings) {
                return env;
            }
            let store = Store::new(store);
            let recipe = match timings.stage("load_recipe", || store.load_recipe(recipe_id)) {
                Ok(r) => r,
                Err(e) => return mix_failure("export", e, &timings),
            };
            let mut parsed_layers = Vec::with_capacity(layers.len());
            for item in layers {
                match LayerRef::parse(item) {
                    Ok(r) => parsed_layers.push(r),
                    Err(e) => return mix_failure("export", e, &timings),
                }
            }
            let mut parsed_gains = Vec::with_capacity(gain_db.len());
            for item in gain_db {
                match parse_gain_override(item) {
                    Ok(pair) => parsed_gains.push(pair),
                    Err(msg) => {
                        let mut env = Envelope::failure("export", "invalid_gain", msg, exit::USAGE);
                        env.set_timings(&timings);
                        return env;
                    }
                }
            }
            let mut opts = ExportOptions {
                format: (*format).into(),
                layers: parsed_layers,
                bake_loops: *bake_loops,
                gain_db: parsed_gains,
                peak_ceiling_dbfs: *ceiling_db,
                allow_clip: *allow_clip,
                ..ExportOptions::default()
            };
            if let Some(p) = ffmpeg {
                opts.ffmpeg = p.clone();
            }
            if let Some(p) = ffprobe {
                opts.ffprobe = p.clone();
            }
            match timings.stage("export", || export(&store, &recipe, out, &opts)) {
                Ok(report) => {
                    let mut env = Envelope::new("export");
                    env.push_result(&report);
                    env.set_timings(&timings);
                    env
                }
                Err(e) => mix_failure("export", e, &timings),
            }
        }
        ExportAction::Activate { revision, store, out } => {
            if let Some(env) = crate::context::reject_if_inside_library(ctx, "export", "--out", out, &timings) {
                return env;
            }
            if let Some(env) = crate::context::reject_if_inside_library(ctx, "export", "--store", store, &timings) {
                return env;
            }
            let store = Store::new(store);
            match timings.stage("activate", || activate(&store, revision, out)) {
                Ok(report) => {
                    let mut env = Envelope::new("export");
                    env.push_result(&report);
                    env.set_timings(&timings);
                    env
                }
                Err(e) => mix_failure("export", e, &timings),
            }
        }
    }
}

fn parse_gain_override(spec: &str) -> Result<(LayerRef, f64), String> {
    let (left, right) = spec
        .split_once('=')
        .ok_or_else(|| format!("--gain-db {spec:?} must have the form role[:variant]=db"))?;
    let lref = LayerRef::parse(left.trim()).map_err(|e| e.to_string())?;
    let db: f64 = right
        .trim()
        .parse()
        .map_err(|_| format!("--gain-db {spec:?}: gain must be a number in dB"))?;
    if !db.is_finite() {
        return Err(format!("--gain-db {spec:?}: gain must be finite"));
    }
    Ok((lref, db))
}
