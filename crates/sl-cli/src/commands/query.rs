//! `sound-library query`: hybrid search combining FTS5 lexical search, UCS
//! filters, measured acoustic filters, semantic vectors and separate exclusions.

use crate::context::{merge_timings, query_error_envelope, Context};
use clap::ValueEnum;
use serde_json::json;
use sl_core::{exit, Envelope, Timings};
use sl_dsp::RegionKind;
use sl_query::{execute_query_at, QueryFilters, QueryRequest};

#[derive(ValueEnum, Debug, Clone, Copy)]
pub enum KindArg {
    Window,
    Event,
    Gesture,
    Loop,
}

impl From<KindArg> for RegionKind {
    fn from(k: KindArg) -> Self {
        match k {
            KindArg::Window => RegionKind::Window,
            KindArg::Event => RegionKind::Event,
            KindArg::Gesture => RegionKind::Gesture,
            KindArg::Loop => RegionKind::Loop,
        }
    }
}

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Free-text query (alternative to --text).
    #[arg(value_name = "TEXT")]
    pub text_pos: Option<String>,

    /// Free-text query.
    #[arg(long = "text", value_name = "TEXT", conflicts_with = "text_pos")]
    pub text_flag: Option<String>,

    /// Restrict to one library id.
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

    /// Phrase to exclude in a separate lexical + semantic pass. Repeatable.
    #[arg(long, value_name = "PHRASE")]
    pub exclude: Vec<String>,

    /// Region kinds to include. Repeatable.
    #[arg(long, value_enum)]
    pub kind: Vec<KindArg>,

    /// Minimum region duration in seconds.
    #[arg(long, value_name = "SEC")]
    pub min_duration: Option<f64>,

    /// Maximum region duration in seconds.
    #[arg(long, value_name = "SEC")]
    pub max_duration: Option<f64>,

    /// Minimum integrated loudness in LUFS.
    #[arg(long, value_name = "LUFS", allow_hyphen_values = true)]
    pub min_lufs: Option<f64>,

    /// Maximum integrated loudness in LUFS.
    #[arg(long, value_name = "LUFS", allow_hyphen_values = true)]
    pub max_lufs: Option<f64>,

    /// Minimum spectral centroid in Hz.
    #[arg(long, value_name = "HZ")]
    pub min_centroid: Option<f64>,

    /// Maximum spectral centroid in Hz.
    #[arg(long, value_name = "HZ")]
    pub max_centroid: Option<f64>,

    /// Minimum loop seam score (0 to 1).
    #[arg(long, value_name = "SCORE")]
    pub min_loop_seam: Option<f64>,

    /// Minimum source sample rate in Hz (for example 96000 or 192000 for varispeed).
    #[arg(long, value_name = "HZ")]
    pub min_sample_rate: Option<u32>,

    /// Results per page (1..=100).
    #[arg(long, default_value_t = 10, value_name = "N")]
    pub limit: usize,

    /// Continuation cursor returned by a previous page.
    #[arg(long, value_name = "TOKEN")]
    pub cursor: Option<String>,

    /// Match any lexical word instead of requiring all words first.
    #[arg(long)]
    pub any: bool,

    /// Preserve multiple takes/variants from the same source family on one page.
    #[arg(long)]
    pub preserve_variants: bool,

    /// Skip semantic search (lexical + acoustic only).
    #[arg(long)]
    pub no_semantic: bool,

    /// Start the embedding worker on demand if it is not running yet.
    #[arg(long)]
    pub start_worker: bool,
}

pub fn run(ctx: &Context, args: &Args) -> Envelope {
    let mut timings = Timings::new();
    let config = match ctx.config("query", &timings) {
        Ok(c) => c,
        Err(env) => return *env,
    };
    if let Some(id) = &args.library {
        if config.library(id).is_none() {
            let mut env = Envelope::failure(
                "query",
                "unknown_library",
                "no library with that id is configured",
                exit::USAGE,
            );
            env.set_timings(&timings);
            return env;
        }
    }
    if let Err(env) = ctx.ensure_catalog_ready("query", &config, &timings) {
        return *env;
    }

    let text = args.text_pos.clone().or_else(|| args.text_flag.clone());
    let filters = QueryFilters {
        cat_id: args.cat_id.clone(),
        category: args.category.clone(),
        sub_category: args.subcategory.clone(),
        kinds: args.kind.iter().copied().map(RegionKind::from).collect(),
        min_duration_s: args.min_duration,
        max_duration_s: args.max_duration,
        min_lufs_i: args.min_lufs,
        max_lufs_i: args.max_lufs,
        min_centroid_hz: args.min_centroid,
        max_centroid_hz: args.max_centroid,
        min_loop_seam: args.min_loop_seam,
        min_sample_rate: args.min_sample_rate,
        ..QueryFilters::default()
    };
    let req = QueryRequest {
        text,
        match_any: args.any,
        exclude: args.exclude.clone(),
        library: args.library.clone(),
        filters,
        limit: args.limit,
        cursor: args.cursor.clone(),
        preserve_variants: args.preserve_variants,
        start_worker: args.start_worker,
        no_semantic: args.no_semantic,
        ..QueryRequest::default()
    };

    let launcher = ctx.worker_launcher(&config);
    match execute_query_at(&config, &req, Some(&launcher)) {
        Ok(resp) => {
            merge_timings(&mut timings, &resp.timings_ms);
            let mut env = Envelope::new("query");
            env.coverage = Some(resp.coverage);
            env.degraded.extend(resp.degraded);
            if let Some(top) = resp.results.first() {
                env.suggest(
                    format!("sound-library inspect {}", top.region_key),
                    "inspect bounded acoustic measurements for the top hit",
                );
            }
            if let Some(cursor) = &resp.paging.next_cursor {
                env.suggest(
                    format!("sound-library query --cursor {cursor}"),
                    format!(
                        "fetch next page ({} of {} candidates shown)",
                        resp.paging.offset + resp.paging.returned,
                        resp.paging.total_candidates
                    ),
                );
            }
            env.push_result(&json!({
                "hits": resp.results,
                "listed_only": resp.listed_only,
                "exclusions": resp.exclusions,
                "paging": resp.paging,
                "semantic": resp.semantic,
                "lexical_mode": resp.lexical_mode,
            }));
            env.set_timings(&timings);
            env
        }
        Err(e) => query_error_envelope("query", e, &timings),
    }
}
