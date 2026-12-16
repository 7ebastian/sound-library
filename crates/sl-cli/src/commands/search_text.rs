//! `sound-library search-text <text>`: BM25 over catalogued text. A debug aid
//! for the lexical index; ranked region search with reasons is `query`.
//!
//! Every text value in the results comes from recordings or the publisher
//! spreadsheet and is untrusted data, marked as such on each result.

use crate::context::Context;
use serde_json::json;
use sl_catalog::MatchMode;
use sl_core::{exit, Envelope, Timings};

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Words to look for.
    pub text: String,

    /// Results per page, at most 100.
    #[arg(long, default_value_t = 10, value_name = "N")]
    pub limit: usize,

    /// Results to skip.
    #[arg(long, default_value_t = 0, value_name = "N")]
    pub offset: usize,

    /// Match any word. By default every word must match, falling back to
    /// any word when nothing matches all of them.
    #[arg(long)]
    pub any: bool,
}

pub fn run(ctx: &Context, args: &Args) -> Envelope {
    let mut timings = Timings::new();
    let config = match ctx.config("search-text", &timings) {
        Ok(c) => c,
        Err(env) => return *env,
    };
    let catalog = match timings.stage("catalog_open", || ctx.catalog_ro(&config)) {
        Ok(c) => c,
        Err((reason, detail)) => {
            let mut env = Envelope::failure("search-text", "catalog_unavailable", detail.clone(), exit::UNAVAILABLE);
            env.degrade("catalog", reason, Some(detail));
            if reason == "uninitialized" {
                env.suggest("sound-library scan", "nothing is catalogued yet");
            }
            env.set_timings(&timings);
            return env;
        }
    };
    let mut env = Envelope::new("search-text");
    let limit = args.limit.clamp(1, 100);
    let mut mode = if args.any { MatchMode::Any } else { MatchMode::All };
    let search = |mode: MatchMode| catalog.search_text(&args.text, mode, limit, args.offset);
    let mut hits = timings.stage("lexical", || search(mode));
    if matches!(&hits, Ok(h) if h.is_empty()) && mode == MatchMode::All && args.offset == 0 {
        mode = MatchMode::Any;
        hits = timings.stage("lexical", || search(mode));
    }
    match hits {
        Ok(hits) => {
            let total = catalog.count_text(&args.text, mode).unwrap_or(hits.len() as u64);
            for hit in &hits {
                let f = &hit.file;
                env.push_result(&json!({
                    "file_id": f.id,
                    "library": f.library_id,
                    "rel_path": f.rel_path,
                    "state": f.state,
                    "playable": f.state.is_playable(),
                    "listed_only": f.rel_path.is_none(),
                    "score": (hit.score * 1000.0).round() / 1000.0,
                    "match": if mode == MatchMode::All { "all_words" } else { "any_word" },
                    "evidence": "tag_match",
                    "duration_s": f.duration_s,
                    "sample_rate": f.sample_rate,
                    "channels": f.channels,
                    "text_trust": "untrusted",
                    "text": {
                        "filename": f.filename,
                        "cat_id": f.cat_id,
                        "category": f.category,
                        "sub_category": f.sub_category,
                        "fx_name": f.fx_name,
                        "keywords": f.keywords,
                        "description": f.description,
                    },
                }));
            }
            if hits.is_empty() {
                env.degrade("results", "no_text_match", Some("no catalogued text matches these words".into()));
            } else if (args.offset + hits.len()) < total as usize {
                env.suggest(
                    format!("sound-library search-text --offset {} --limit {limit} <text>", args.offset + hits.len()),
                    format!("{} more matches", total as usize - args.offset - hits.len()),
                );
            }
        }
        Err(e) => env.fail("search_failed", e.to_string(), exit::ERROR),
    }
    env.coverage = timings.stage("coverage", || catalog.coverage().ok());
    env.set_timings(&timings);
    env
}
