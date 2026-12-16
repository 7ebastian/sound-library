//! `sound-library similar`: find regions acoustically and semantically close
//! to a catalog region or a local reference audio excerpt.

use crate::context::{merge_timings, query_error_envelope, Context};
use clap::ValueEnum;
use serde_json::json;
use sl_core::{exit, Envelope, Timings};
use sl_query::{
    find_similar_at, ExternalClip, QueryFilters, SimilarFocus, SimilarRequest, SimilarTarget,
};
use std::path::PathBuf;

#[derive(ValueEnum, Debug, Clone, Copy)]
pub enum FocusArg {
    Balanced,
    Rhythm,
    Texture,
    #[value(name = "spectral-balance", alias = "spectral_balance")]
    SpectralBalance,
}

impl From<FocusArg> for SimilarFocus {
    fn from(f: FocusArg) -> Self {
        match f {
            FocusArg::Balanced => SimilarFocus::Balanced,
            FocusArg::Rhythm => SimilarFocus::Rhythm,
            FocusArg::Texture => SimilarFocus::Texture,
            FocusArg::SpectralBalance => SimilarFocus::SpectralBalance,
        }
    }
}

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Catalog region key (positional alternative to --region).
    #[arg(value_name = "REGION_KEY", conflicts_with_all = ["region", "file"])]
    pub region_pos: Option<String>,

    /// Catalog region key to match against.
    #[arg(long, value_name = "KEY", conflicts_with = "file")]
    pub region: Option<String>,

    /// Local audio file to analyse on the fly without importing.
    #[arg(long, value_name = "PATH")]
    pub file: Option<PathBuf>,

    /// Start frame inside --file (source sample frames).
    #[arg(long, value_name = "FRAME", requires = "file")]
    pub start_frame: Option<u64>,

    /// End frame inside --file (source sample frames).
    #[arg(long, value_name = "FRAME", requires = "file")]
    pub end_frame: Option<u64>,

    /// Start time inside --file in seconds.
    #[arg(long, value_name = "SEC", requires = "file")]
    pub start_s: Option<f64>,

    /// End time inside --file in seconds.
    #[arg(long, value_name = "SEC", requires = "file")]
    pub end_s: Option<f64>,

    /// Similarity emphasis preset.
    #[arg(long, value_enum, default_value_t = FocusArg::Balanced)]
    pub focus: FocusArg,

    /// Restrict matches to one library id.
    #[arg(long, value_name = "ID")]
    pub library: Option<String>,

    /// UCS Category substring filter (case-insensitive).
    #[arg(long, value_name = "CAT")]
    pub category: Option<String>,

    /// UCS SubCategory substring filter (case-insensitive).
    #[arg(long, value_name = "SUBCAT")]
    pub subcategory: Option<String>,

    /// UCS CatID prefix filter (case-insensitive).
    #[arg(long, value_name = "PREFIX")]
    pub cat_id: Option<String>,

    /// Minimum source sample rate in Hz (for example 96000 or 192000 for varispeed).
    #[arg(long, value_name = "HZ")]
    pub min_sample_rate: Option<u32>,

    /// Phrase to exclude in a separate pass. Repeatable.
    #[arg(long, value_name = "PHRASE")]
    pub exclude: Vec<String>,

    /// Results per page (1..=100).
    #[arg(long, default_value_t = 10, value_name = "N")]
    pub limit: usize,

    /// Continuation cursor returned by a previous page.
    #[arg(long, value_name = "TOKEN")]
    pub cursor: Option<String>,

    /// Allow overlapping windows from the same file as a catalog target.
    #[arg(long)]
    pub include_same_file_overlaps: bool,

    /// Skip semantic similarity (measured acoustics only).
    #[arg(long)]
    pub no_semantic: bool,

    /// Start the embedding worker on demand if it is not running yet.
    #[arg(long)]
    pub start_worker: bool,
}

pub fn run(ctx: &Context, args: &Args) -> Envelope {
    let mut timings = Timings::new();
    let config = match ctx.config("similar", &timings) {
        Ok(c) => c,
        Err(env) => return *env,
    };
    if let Some(id) = &args.library {
        if config.library(id).is_none() {
            let mut env = Envelope::failure(
                "similar",
                "unknown_library",
                "no library with that id is configured",
                exit::USAGE,
            );
            env.set_timings(&timings);
            return env;
        }
    }

    let target = if let Some(key) = args.region.as_ref().or(args.region_pos.as_ref()) {
        SimilarTarget::Region { key: key.clone() }
    } else if let Some(path) = &args.file {
        SimilarTarget::ExternalClip(ExternalClip {
            path: path.clone(),
            start_frame: args.start_frame,
            end_frame: args.end_frame,
            start_s: args.start_s,
            end_s: args.end_s,
        })
    } else {
        let mut env = Envelope::failure(
            "similar",
            "usage",
            "provide --region <key> (or positional <key>) or --file <path>",
            exit::USAGE,
        );
        env.set_timings(&timings);
        return env;
    };

    if let Err(env) = ctx.ensure_catalog_ready("similar", &config, &timings) {
        return *env;
    }

    let mut req = match target {
        SimilarTarget::Region { key } => SimilarRequest::for_region(key),
        SimilarTarget::ExternalClip(clip) => SimilarRequest::for_external_clip(clip),
    };
    req.focus = args.focus.into();
    req.library = args.library.clone();
    req.filters = QueryFilters {
        cat_id: args.cat_id.clone(),
        category: args.category.clone(),
        sub_category: args.subcategory.clone(),
        min_sample_rate: args.min_sample_rate,
        ..QueryFilters::default()
    };
    req.exclude = args.exclude.clone();
    req.limit = args.limit;
    req.cursor = args.cursor.clone();
    req.include_same_file_overlaps = args.include_same_file_overlaps;
    req.no_semantic = args.no_semantic;
    req.start_worker = args.start_worker;

    let launcher = ctx.worker_launcher(&config);
    match find_similar_at(&config, &req, Some(&launcher)) {
        Ok(resp) => {
            merge_timings(&mut timings, &resp.timings_ms);
            let mut env = Envelope::new("similar");
            env.coverage = Some(resp.coverage);
            env.degraded.extend(resp.degraded);
            if let Some(top) = resp.results.first() {
                env.suggest(
                    format!("sound-library inspect {}", top.region_key),
                    "inspect bounded acoustic measurements for the nearest match",
                );
            }
            if let Some(cursor) = &resp.paging.next_cursor {
                env.suggest(
                    format!("sound-library similar --cursor {cursor}"),
                    format!(
                        "fetch next page ({} of {} candidates shown)",
                        resp.paging.offset + resp.paging.returned,
                        resp.paging.total_candidates
                    ),
                );
            }
            env.push_result(&json!({
                "reference": resp.reference,
                "focus": resp.focus,
                "hits": resp.results,
                "same_file_overlaps_excluded": resp.same_file_overlaps_excluded,
                "exclusions": resp.exclusions,
                "paging": resp.paging,
                "semantic": resp.semantic,
            }));
            env.set_timings(&timings);
            env
        }
        Err(e) => query_error_envelope("similar", e, &timings),
    }
}
