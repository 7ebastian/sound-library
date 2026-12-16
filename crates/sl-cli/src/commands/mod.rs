//! One module per command. Each exposes `Args` (clap) and
//! `run(&Context, &Args) -> Envelope`.

pub mod analyze;
pub mod bench;
pub mod compare;
pub mod embed;
pub mod excerpt;
pub mod export;
pub mod inspect;
pub mod prune;
pub mod query;
pub mod recipe;
pub mod render;
pub mod scan;
pub mod search_text;
pub mod selfcheck;
pub mod similar;
pub mod status;
pub mod validate_export;
