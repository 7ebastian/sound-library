//! `sound-library recipe`: create, revise, show and list immutable mix recipes
//! in a consumer project's working store (R14, R15).

use crate::context::{read_spec, Context};
use sl_core::{exit, Envelope, Timings};
use sl_mix::{
    ConfiguredSources, LayerChange, LayerRef, MixError, Recipe, RecipeSpec, RevisionSpec, Store,
};
use std::path::PathBuf;

#[derive(clap::Args, Debug)]
pub struct Args {
    #[command(subcommand)]
    pub action: RecipeAction,
}

#[derive(clap::Subcommand, Debug)]
pub enum RecipeAction {
    /// Create and store a new root recipe from a JSON spec (or `-` for stdin).
    Create {
        /// Mix store directory (recipes, stems, masters, exports).
        #[arg(long, value_name = "DIR")]
        store: PathBuf,
        /// Path to recipe spec JSON, or `-` to read from stdin.
        #[arg(long, value_name = "PATH|-")]
        spec: String,
    },
    /// Create a child revision changing only named layers from a parent recipe.
    Revise {
        /// Parent recipe id.
        #[arg(value_name = "PARENT_ID")]
        parent_id: String,
        /// Mix store directory.
        #[arg(long, value_name = "DIR")]
        store: PathBuf,
        /// Path to revision spec JSON, or `-` to read from stdin.
        #[arg(long, value_name = "PATH|-")]
        spec: String,
    },
    /// Show a stored recipe after verifying its content digest.
    Show {
        #[arg(value_name = "ID")]
        id: String,
        #[arg(long, value_name = "DIR")]
        store: PathBuf,
    },
    /// List every stored recipe in the store.
    List {
        #[arg(long, value_name = "DIR")]
        store: PathBuf,
    },
}

pub fn run(ctx: &Context, args: &Args) -> Envelope {
    let mut timings = Timings::new();
    match &args.action {
        RecipeAction::Create { store, spec } => {
            let (raw, _) = match timings.stage("read_spec", || read_spec(spec)) {
                Ok(v) => v,
                Err(msg) => {
                    let mut env = Envelope::failure("recipe", "spec_unreadable", msg, exit::ERROR);
                    env.set_timings(&timings);
                    return env;
                }
            };
            let parsed: RecipeSpec = match serde_json::from_str(&raw) {
                Ok(s) => s,
                Err(e) => {
                    let mut env = Envelope::failure(
                        "recipe",
                        "invalid_spec",
                        format!("recipe spec JSON is invalid: {e}"),
                        exit::USAGE,
                    );
                    env.set_timings(&timings);
                    return env;
                }
            };
            let sources = ConfiguredSources::new(ctx.config_path.clone());
            let recipe = match timings.stage("resolve", || Recipe::from_spec(parsed, &sources)) {
                Ok(r) => r,
                Err(e) => return mix_failure("recipe", e, &timings),
            };
            if let Some(env) = crate::context::reject_if_inside_library(ctx, "recipe", "--store", store, &timings) {
                return env;
            }
            let store = Store::new(store);
            if let Err(e) = timings.stage("save", || store.save_recipe(&recipe)) {
                return mix_failure("recipe", e, &timings);
            }
            let mut env = Envelope::new("recipe");
            env.suggest(
                format!("sound-library render {} --store {}", recipe.id, store.root().display()),
                "render lossless 48 kHz stems for this recipe",
            );
            env.push_result(&recipe);
            env.set_timings(&timings);
            env
        }
        RecipeAction::Revise { parent_id, store, spec } => {
            if let Some(env) = crate::context::reject_if_inside_library(ctx, "recipe", "--store", store, &timings) {
                return env;
            }
            let store = Store::new(store);
            let parent = match timings.stage("load_parent", || store.load_recipe(parent_id)) {
                Ok(r) => r,
                Err(e) => return mix_failure("recipe", e, &timings),
            };
            let (raw, _) = match timings.stage("read_spec", || read_spec(spec)) {
                Ok(v) => v,
                Err(msg) => {
                    let mut env = Envelope::failure("recipe", "spec_unreadable", msg, exit::ERROR);
                    env.set_timings(&timings);
                    return env;
                }
            };
            let rev: RevisionSpec = match serde_json::from_str(&raw) {
                Ok(s) => s,
                Err(e) => {
                    let mut env = Envelope::failure(
                        "recipe",
                        "invalid_spec",
                        format!("revision spec JSON is invalid: {e}"),
                        exit::USAGE,
                    );
                    env.set_timings(&timings);
                    return env;
                }
            };
            let sources = ConfiguredSources::new(ctx.config_path.clone());
            let mut changes = Vec::with_capacity(rev.layers.len() + rev.remove.len());
            for layer_spec in rev.layers {
                match timings.stage("resolve", || layer_spec.resolve(&sources)) {
                    Ok(layer) => changes.push(LayerChange::Set(layer)),
                    Err(e) => return mix_failure("recipe", e, &timings),
                }
            }
            for rem in &rev.remove {
                let lref = match LayerRef::parse(rem) {
                    Ok(r) => r,
                    Err(e) => return mix_failure("recipe", e, &timings),
                };
                let variant = match lref.variant {
                    Some(v) => v,
                    None => match parent.select_one(&lref) {
                        Ok(layer) => layer.variant,
                        Err(e) => return mix_failure("recipe", e, &timings),
                    },
                };
                changes.push(LayerChange::Remove { role: lref.role, variant });
            }
            let child = match timings.stage("revise", || parent.revise(&changes)) {
                Ok(r) => r,
                Err(e) => return mix_failure("recipe", e, &timings),
            };
            if let Err(e) = timings.stage("save", || store.save_recipe(&child)) {
                return mix_failure("recipe", e, &timings);
            }
            let mut env = Envelope::new("recipe");
            env.suggest(
                format!("sound-library render {} --store {}", child.id, store.root().display()),
                "render changed stems while reusing unchanged parent stems",
            );
            env.push_result(&child);
            env.set_timings(&timings);
            env
        }
        RecipeAction::Show { id, store } => {
            let store = Store::new(store);
            match timings.stage("load", || store.load_recipe(id)) {
                Ok(recipe) => {
                    let mut env = Envelope::new("recipe");
                    env.push_result(&recipe);
                    env.set_timings(&timings);
                    env
                }
                Err(e) => mix_failure("recipe", e, &timings),
            }
        }
        RecipeAction::List { store } => {
            let store = Store::new(store);
            match timings.stage("list", || store.list_recipes()) {
                Ok(recipes) => {
                    let mut env = Envelope::new("recipe");
                    for r in &recipes {
                        env.push_result(r);
                    }
                    env.set_timings(&timings);
                    env
                }
                Err(e) => mix_failure("recipe", e, &timings),
            }
        }
    }
}

pub fn mix_failure(command: &str, err: MixError, timings: &Timings) -> Envelope {
    let code = err.code();
    let exit_code = match &err {
        MixError::SourcesUnavailable(_) | MixError::SourceMissing { .. } => exit::UNAVAILABLE,
        MixError::Invalid(_) => exit::USAGE,
        _ => exit::ERROR,
    };
    let mut env = Envelope::failure(command, code, err.to_string(), exit_code);
    if matches!(err, MixError::SourcesUnavailable(_) | MixError::SourceMissing { .. }) {
        env.degrade("sources", code, Some(err.to_string()));
    }
    env.set_timings(timings);
    env
}
