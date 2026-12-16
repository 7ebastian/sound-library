//! `sound-library render <recipe_id>`: render deterministic 48 kHz lossless
//! stems, optional summed master and optional level-matched comparison preview
//! into the mix store (R14, R15, KTD8).

use crate::commands::recipe::mix_failure;
use crate::context::Context;
use sl_core::{Envelope, Timings};
use sl_mix::{render, stem_key, ConfiguredSources, RenderOptions, Sources, Store};
use std::path::PathBuf;

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Recipe id to render.
    #[arg(value_name = "RECIPE_ID")]
    pub recipe_id: String,

    /// Mix store directory.
    #[arg(long, value_name = "DIR")]
    pub store: PathBuf,

    /// Also write the summed 32-bit float master.
    #[arg(long)]
    pub master: bool,

    /// Also write a level-matched comparison preview copy of the sum.
    #[arg(long)]
    pub preview: bool,

    /// Re-render stems even if already printed (requires sources to be online).
    #[arg(long)]
    pub force: bool,
}

pub fn run(ctx: &Context, args: &Args) -> Envelope {
    let mut timings = Timings::new();
    if let Some(env) = crate::context::reject_if_inside_library(ctx, "render", "--store", &args.store, &timings) {
        return env;
    }
    let store = Store::new(&args.store);
    let recipe = match timings.stage("load_recipe", || store.load_recipe(&args.recipe_id)) {
        Ok(r) => r,
        Err(e) => return mix_failure("render", e, &timings),
    };
    let sources = ConfiguredSources::new(ctx.config_path.clone());

    if args.force {
        // Verify every source can be located before removing any retained stem.
        for layer in &recipe.layers {
            if let Err(e) = sources.locate(&layer.role, &layer.source) {
                return mix_failure("render", e, &timings);
            }
        }
        for layer in &recipe.layers {
            let key = stem_key(&recipe, layer);
            let wav = store.path(&format!("stems/{}.v{}.{key}.wav", layer.role, layer.variant));
            let json = wav.with_extension("json");
            let _ = std::fs::remove_file(&wav);
            let _ = std::fs::remove_file(&json);
        }
    }

    let opts = RenderOptions {
        master: args.master,
        preview_level_match: args.preview,
    };
    match timings.stage("render", || render(&store, &recipe, &sources, &opts)) {
        Ok(report) => {
            let mut env = Envelope::new("render");
            env.suggest(
                format!(
                    "sound-library export run {} --store {} --out <dir>",
                    recipe.id,
                    store.root().display()
                ),
                "encode derivatives and write a runtime manifest for the consumer project",
            );
            env.push_result(&report);
            env.set_timings(&timings);
            env
        }
        Err(e) => mix_failure("render", e, &timings),
    }
}
