//! `sound-library`: the single agent surface (KTD6).
//!
//! Every command prints exactly one JSON envelope on stdout and sets the exit
//! code from it. Progress, when asked for, goes to stderr as JSON lines.
//!
//! Adding a command: create `commands/<name>.rs` with an `Args` struct and a
//! `run(&Context, &Args) -> Envelope` function, list the module in
//! `commands/mod.rs`, then add one variant and one match arm below.

mod commands;
mod context;

use clap::{Parser, Subcommand};
use context::Context;
use sl_core::{exit, Envelope};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(
    name = "sound-library",
    version,
    about = "Index and search local sound libraries. Prints one JSON envelope per command.",
    disable_help_subcommand = true
)]
struct Cli {
    /// Configuration file. Defaults to $SOUND_LIBRARY_CONFIG, then
    /// ~/.config/sound-library/config.toml.
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    /// Indent the JSON output.
    #[arg(long, global = true)]
    pretty: bool,

    /// Report progress on stderr as JSON lines.
    #[arg(long, global = true)]
    progress: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Capabilities, libraries, coverage, jobs and worker state.
    Status(commands::status::Args),
    /// Hash files, read metadata and import the spreadsheet. Resumes.
    Scan(commands::scan::Args),
    /// Cut regions and store measurements for every playable file. Resumes.
    Analyze(commands::analyze::Args),
    /// Embed analysed regions into verified f16 shards via the local worker. Resumes.
    Embed(commands::embed::Args),
    /// Hybrid region search: text, UCS filters, measured acoustics, vectors and exclusions.
    Query(commands::query::Args),
    /// Find regions similar to a catalog region or local reference audio excerpt.
    Similar(commands::similar::Args),
    /// Bounded numeric evidence (< 16 KiB) and optional media for one region.
    Inspect(commands::inspect::Args),
    /// Cut a playable WAV excerpt from a catalogued region.
    Excerpt(commands::excerpt::Args),
    /// Create, inspect, decide and serve saved comparisons in the project ledger.
    Compare(commands::compare::Args),
    /// Create, revise, inspect and list immutable mix recipes.
    Recipe(commands::recipe::Args),
    /// Deterministically render lossless 48 kHz stems, master and previews.
    Render(commands::render::Args),
    /// Encode rendered stems and activate a consumer runtime manifest.
    Export(commands::export::Args),
    /// Run post-splice, post-gain Web Audio export QA on an exported folder.
    ValidateExport(commands::validate_export::Args),
    /// Remove catalog entries and vector shards for libraries removed from config.
    Prune(commands::prune::Args),
    /// Measure lexical, vector (exact vs USearch) and worker latency and Recall@10.
    Bench(commands::bench::Args),
    /// Lexical search over catalogued text.
    SearchText(commands::search_text::Args),
    /// Internal checks.
    #[command(hide = true)]
    Selfcheck(commands::selfcheck::Args),
}

impl Command {
    fn name(&self) -> &'static str {
        match self {
            Command::Status(_) => "status",
            Command::Scan(_) => "scan",
            Command::Analyze(_) => "analyze",
            Command::Embed(_) => "embed",
            Command::Query(_) => "query",
            Command::Similar(_) => "similar",
            Command::Inspect(_) => "inspect",
            Command::Excerpt(_) => "excerpt",
            Command::Compare(_) => "compare",
            Command::Recipe(_) => "recipe",
            Command::Render(_) => "render",
            Command::Export(_) => "export",
            Command::ValidateExport(_) => "validate-export",
            Command::Prune(_) => "prune",
            Command::Bench(_) => "bench",
            Command::SearchText(_) => "search-text",
            Command::Selfcheck(_) => "selfcheck",
        }
    }
}

fn main() {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            use clap::error::ErrorKind;
            if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) {
                let _ = e.print();
                std::process::exit(exit::OK);
            }
            let message = e.render().to_string();
            let first = message.lines().next().unwrap_or("invalid arguments").to_string();
            let mut env = Envelope::failure("usage", "usage", first, exit::USAGE);
            env.suggest("sound-library --help", "list commands and flags");
            env.set_timings(&sl_core::Timings::new());
            println!("{}", env.to_json(false));
            std::process::exit(exit::USAGE);
        }
    };

    let ctx = Context { config_path: cli.config.clone(), pretty: cli.pretty, progress: cli.progress };
    let name = cli.command.name();
    let envelope = match &cli.command {
        Command::Status(args) => commands::status::run(&ctx, args),
        Command::Scan(args) => commands::scan::run(&ctx, args),
        Command::Analyze(args) => commands::analyze::run(&ctx, args),
        Command::Embed(args) => commands::embed::run(&ctx, args),
        Command::Query(args) => commands::query::run(&ctx, args),
        Command::Similar(args) => commands::similar::run(&ctx, args),
        Command::Inspect(args) => commands::inspect::run(&ctx, args),
        Command::Excerpt(args) => commands::excerpt::run(&ctx, args),
        Command::Compare(args) => commands::compare::run(&ctx, args),
        Command::Recipe(args) => commands::recipe::run(&ctx, args),
        Command::Render(args) => commands::render::run(&ctx, args),
        Command::Export(args) => commands::export::run(&ctx, args),
        Command::ValidateExport(args) => commands::validate_export::run(&ctx, args),
        Command::Prune(args) => commands::prune::run(&ctx, args),
        Command::Bench(args) => commands::bench::run(&ctx, args),
        Command::SearchText(args) => commands::search_text::run(&ctx, args),
        Command::Selfcheck(args) => commands::selfcheck::run(&ctx, args),
    };
    debug_assert_eq!(envelope.command, name);
    println!("{}", envelope.to_json(ctx.pretty));
    std::process::exit(envelope.exit_code());
}
