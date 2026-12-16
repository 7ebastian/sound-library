//! `sound-library compare`: create, inspect, decide and serve saved
//! comparisons in the durable project ledger (R12, R13, KTD9).

use crate::context::{read_spec, Context};
use clap::ValueEnum;
use serde_json::{json, Value};
use sl_core::{exit, Envelope, Timings};
use sl_ledger::{
    Actor, Audio, Comparison, Ledger, LedgerError, ListFilter, State, Via, Write,
};
use sl_review::spec::{prepare, ComparisonSpec};
use sl_review::{ReviewError, ReviewServer, ServerConfig};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static READY_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(ValueEnum, Debug, Clone, Copy)]
pub enum StateArg {
    Open,
    Chosen,
    None,
}

impl From<StateArg> for State {
    fn from(s: StateArg) -> Self {
        match s {
            StateArg::Open => State::Open,
            StateArg::Chosen => State::Chosen,
            StateArg::None => State::None,
        }
    }
}

#[derive(ValueEnum, Debug, Clone, Copy)]
pub enum ActorArg {
    Human,
    Agent,
}

impl From<ActorArg> for Actor {
    fn from(a: ActorArg) -> Self {
        match a {
            ActorArg::Human => Actor::Human,
            ActorArg::Agent => Actor::Agent,
        }
    }
}

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Durable ledger SQLite path. Defaults to `ledger_path` from config.toml.
    #[arg(long, global = true, value_name = "PATH")]
    pub ledger: Option<PathBuf>,

    #[command(subcommand)]
    pub action: CompareAction,
}

#[derive(clap::Subcommand, Debug)]
pub enum CompareAction {
    /// Save a new labelled comparison from a JSON spec file (or `-` for stdin).
    Create {
        /// Path to comparison spec JSON, or `-` to read from stdin.
        #[arg(long, value_name = "PATH|-")]
        spec: String,
    },
    /// List comparisons in the ledger, newest first.
    List {
        #[arg(long, value_name = "ID")]
        project: Option<String>,
        #[arg(long, value_name = "ID")]
        brief: Option<String>,
        #[arg(long, value_enum)]
        state: Option<StateArg>,
        #[arg(long, default_value_t = 50, value_name = "N")]
        limit: usize,
    },
    /// Show one comparison, its candidates and decision history.
    Show {
        #[arg(value_name = "ID")]
        id: String,
    },
    /// Record a candidate choice against the current revision.
    Choose {
        #[arg(value_name = "ID")]
        id: String,
        #[arg(value_name = "LABEL")]
        label: String,
        #[arg(long, value_name = "N")]
        revision: i64,
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
        #[arg(long, value_enum, default_value_t = ActorArg::Agent)]
        actor: ActorArg,
    },
    /// Record that none of the candidates fit, against the current revision.
    RejectAll {
        #[arg(value_name = "ID")]
        id: String,
        #[arg(long, value_name = "N")]
        revision: i64,
        #[arg(long, value_name = "TEXT")]
        note: Option<String>,
        #[arg(long, value_enum, default_value_t = ActorArg::Agent)]
        actor: ActorArg,
    },
    /// Replace the comparison note without changing the decision state.
    Note {
        #[arg(value_name = "ID")]
        id: String,
        #[arg(long, value_name = "N")]
        revision: i64,
        #[arg(value_name = "TEXT")]
        text: String,
        #[arg(long, value_enum, default_value_t = ActorArg::Agent)]
        actor: ActorArg,
    },
    /// Restore the state before the latest write as a new revision.
    Undo {
        #[arg(value_name = "ID")]
        id: String,
        #[arg(long, value_name = "N")]
        revision: i64,
        #[arg(long, value_enum, default_value_t = ActorArg::Agent)]
        actor: ActorArg,
    },
    /// Start the loopback review page for a comparison and return its URL.
    Open {
        #[arg(value_name = "ID")]
        id: String,
        /// Loopback port (0 picks a free port).
        #[arg(long, default_value_t = 0, value_name = "PORT")]
        port: u16,
        /// Auto-stop after this many idle seconds (0 disables idle timeout).
        #[arg(long, default_value_t = 900, value_name = "SEC")]
        idle_seconds: u64,
        /// Run in the foreground until idle instead of detaching.
        #[arg(long)]
        foreground: bool,
    },
    /// Detached loopback server child spawned by `compare open`.
    #[command(hide = true)]
    Serve {
        #[arg(value_name = "ID")]
        id: String,
        #[arg(long, default_value_t = 0)]
        port: u16,
        #[arg(long, default_value_t = 900)]
        idle_seconds: u64,
        #[arg(long)]
        ready_file: Option<PathBuf>,
    },
}

pub fn run(ctx: &Context, args: &Args) -> Envelope {
    let mut timings = Timings::new();
    let ledger_path = match &args.ledger {
        Some(p) => {
            if let Some(env) = crate::context::reject_if_inside_library(ctx, "compare", "--ledger", p, &timings) {
                return env;
            }
            p.clone()
        }
        None => match ctx.config("compare", &timings) {
            Ok(c) => c.ledger_path,
            Err(env) => return *env,
        },
    };

    match &args.action {
        CompareAction::Create { spec } => run_create(&ledger_path, spec, &mut timings),
        CompareAction::List { project, brief, state, limit } => {
            run_list(&ledger_path, project.clone(), brief.clone(), *state, *limit, &mut timings)
        }
        CompareAction::Show { id } => run_show(&ledger_path, id, &mut timings),
        CompareAction::Choose { id, label, revision, note, actor } => {
            let write = Write { revision: *revision, actor: (*actor).into(), via: Via::Cli };
            run_write(&ledger_path, id, &mut timings, |l| l.choose(id, label, note.as_deref(), &write))
        }
        CompareAction::RejectAll { id, revision, note, actor } => {
            let write = Write { revision: *revision, actor: (*actor).into(), via: Via::Cli };
            run_write(&ledger_path, id, &mut timings, |l| l.reject_all(id, note.as_deref(), &write))
        }
        CompareAction::Note { id, revision, text, actor } => {
            let write = Write { revision: *revision, actor: (*actor).into(), via: Via::Cli };
            run_write(&ledger_path, id, &mut timings, |l| l.note(id, text, &write))
        }
        CompareAction::Undo { id, revision, actor } => {
            let write = Write { revision: *revision, actor: (*actor).into(), via: Via::Cli };
            run_write(&ledger_path, id, &mut timings, |l| l.undo(id, &write))
        }
        CompareAction::Open { id, port, idle_seconds, foreground } => {
            if *foreground {
                run_serve(&ledger_path, id, *port, *idle_seconds, None, &mut timings)
            } else {
                run_open_detached(&ledger_path, id, *port, *idle_seconds, &mut timings)
            }
        }
        CompareAction::Serve { id, port, idle_seconds, ready_file } => {
            run_serve(&ledger_path, id, *port, *idle_seconds, ready_file.as_deref(), &mut timings)
        }
    }
}

fn run_create(ledger_path: &Path, spec_arg: &str, timings: &mut Timings) -> Envelope {
    let (raw, base_dir) = match timings.stage("read_spec", || read_spec(spec_arg)) {
        Ok(v) => v,
        Err(msg) => {
            let mut env = Envelope::failure("compare", "spec_unreadable", msg, exit::ERROR);
            env.set_timings(timings);
            return env;
        }
    };
    let spec: ComparisonSpec = match serde_json::from_str(&raw) {
        Ok(s) => s,
        Err(e) => {
            let mut env = Envelope::failure(
                "compare",
                "invalid_spec",
                format!("comparison spec JSON is invalid: {e}"),
                exit::USAGE,
            );
            env.set_timings(timings);
            return env;
        }
    };
    let prepared = match timings.stage("prepare_audio", || prepare(&spec, &base_dir)) {
        Ok(p) => p,
        Err(e) => {
            let mut env = Envelope::failure("compare", "media_error", e.to_string(), exit::ERROR);
            env.set_timings(timings);
            return env;
        }
    };
    let mut ledger = match timings.stage("ledger_open", || Ledger::open_or_create(ledger_path)) {
        Ok(l) => l,
        Err(e) => return ledger_failure(e, timings),
    };
    match timings.stage("ledger_write", || ledger.create_comparison(&prepared)) {
        Ok(saved) => {
            let mut env = Envelope::new("compare");
            env.suggest(
                format!("sound-library compare open {}", saved.id),
                "open the loopback review page for listening",
            );
            env.suggest(
                format!("sound-library compare show {}", saved.id),
                "check current revision and choice state",
            );
            env.results.push(comparison_json(&saved));
            env.set_timings(timings);
            env
        }
        Err(e) => ledger_failure(e, timings),
    }
}

fn run_list(
    ledger_path: &Path,
    project_id: Option<String>,
    brief_id: Option<String>,
    state: Option<StateArg>,
    limit: usize,
    timings: &mut Timings,
) -> Envelope {
    let ledger = match timings.stage("ledger_open", || Ledger::open(ledger_path)) {
        Ok(l) => l,
        Err(LedgerError::Absent(_)) => {
            let mut env = Envelope::new("compare");
            env.degrade("ledger", "ledger_absent", Some("no comparisons have been saved yet".into()));
            env.suggest("sound-library compare create --spec <file>", "create the first comparison");
            env.set_timings(timings);
            return env;
        }
        Err(e) => return ledger_failure(e, timings),
    };
    let filter = ListFilter {
        project_id,
        brief_id,
        state: state.map(State::from),
        limit,
    };
    match timings.stage("ledger_list", || ledger.list(&filter)) {
        Ok(list) => {
            let mut env = Envelope::new("compare");
            for item in &list {
                env.push_result(item);
            }
            env.set_timings(timings);
            env
        }
        Err(e) => ledger_failure(e, timings),
    }
}

fn run_show(ledger_path: &Path, id: &str, timings: &mut Timings) -> Envelope {
    let ledger = match timings.stage("ledger_open", || Ledger::open(ledger_path)) {
        Ok(l) => l,
        Err(e) => return ledger_failure(e, timings),
    };
    let comp = match timings.stage("ledger_read", || ledger.comparison(id)) {
        Ok(c) => c,
        Err(e) => return ledger_failure(e, timings),
    };
    let history = ledger.history(id).unwrap_or_default();
    let mut env = Envelope::new("compare");
    let mut obj = comparison_json(&comp);
    if let Some(map) = obj.as_object_mut() {
        map.insert("history".into(), serde_json::to_value(&history).unwrap_or(Value::Null));
    }
    env.results.push(obj);
    env.set_timings(timings);
    env
}

fn run_write(
    ledger_path: &Path,
    id: &str,
    timings: &mut Timings,
    op: impl FnOnce(&mut Ledger) -> sl_ledger::Result<Comparison>,
) -> Envelope {
    let mut ledger = match timings.stage("ledger_open", || Ledger::open(ledger_path)) {
        Ok(l) => l,
        Err(e) => return ledger_failure(e, timings),
    };
    match timings.stage("ledger_write", || op(&mut ledger)) {
        Ok(updated) => {
            let mut env = Envelope::new("compare");
            env.results.push(comparison_json(&updated));
            env.set_timings(timings);
            env
        }
        Err(err @ LedgerError::StaleRevision { .. }) => {
            let mut env = Envelope::failure("compare", err.code(), err.to_string(), exit::ERROR);
            if let Ok(current) = ledger.comparison(id) {
                env.results.push(comparison_json(&current));
            }
            env.set_timings(timings);
            env
        }
        Err(e) => ledger_failure(e, timings),
    }
}

fn run_open_detached(
    ledger_path: &Path,
    id: &str,
    port: u16,
    idle_seconds: u64,
    timings: &mut Timings,
) -> Envelope {
    // Validate the ledger and comparison before spawning a background server.
    let ledger = match timings.stage("ledger_open", || Ledger::open(ledger_path)) {
        Ok(l) => l,
        Err(e) => return ledger_failure(e, timings),
    };
    if let Err(e) = ledger.comparison(id) {
        return ledger_failure(e, timings);
    }
    drop(ledger);

    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            let mut env = Envelope::failure(
                "compare",
                "spawn_failed",
                format!("could not resolve sound-library executable: {e}"),
                exit::ERROR,
            );
            env.set_timings(timings);
            return env;
        }
    };

    let seq = READY_SEQ.fetch_add(1, Ordering::Relaxed);
    let ready_path = std::env::temp_dir().join(format!(
        "sound-library-review-ready-{}-{seq}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&ready_path);

    let mut cmd = Command::new(&exe);
    cmd.arg("compare")
        .arg("--ledger")
        .arg(ledger_path)
        .arg("serve")
        .arg(id)
        .arg("--port")
        .arg(port.to_string())
        .arg("--idle-seconds")
        .arg(idle_seconds.to_string())
        .arg("--ready-file")
        .arg(&ready_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = match timings.stage("spawn", || cmd.spawn()) {
        Ok(c) => c,
        Err(e) => {
            let mut env = Envelope::failure(
                "compare",
                "spawn_failed",
                format!("could not launch background review server: {e}"),
                exit::ERROR,
            );
            env.set_timings(timings);
            return env;
        }
    };

    let deadline = Instant::now() + Duration::from_secs(5);
    let ready: Option<Value> = timings.stage("wait_ready", || {
        while Instant::now() < deadline {
            if let Ok(raw) = std::fs::read_to_string(&ready_path) {
                let _ = std::fs::remove_file(&ready_path);
                if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                    return Some(val);
                }
            }
            if let Ok(Some(_)) = child.try_wait() {
                if let Ok(raw) = std::fs::read_to_string(&ready_path) {
                    let _ = std::fs::remove_file(&ready_path);
                    if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                        return Some(val);
                    }
                }
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    });
    let _ = std::fs::remove_file(&ready_path);

    match ready {
        Some(val) if val.get("ok").and_then(Value::as_bool) == Some(true) => {
            let mut env = Envelope::new("compare");
            env.push_result(&json!({
                "url": val["url"],
                "port": val["port"],
                "pid": val["pid"],
                "comparison_id": val["comparison_id"],
                "revision": val["revision"],
                "idle_seconds": idle_seconds,
            }));
            env.suggest(
                format!("sound-library compare show {id}"),
                "check whether a choice has been recorded",
            );
            env.set_timings(timings);
            env
        }
        Some(val) => {
            let code = val.get("code").and_then(Value::as_str).unwrap_or("serve_failed");
            let msg = val
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("review server failed to start");
            let mut env = Envelope::failure("compare", code, msg, exit::ERROR);
            env.set_timings(timings);
            env
        }
        None => {
            let _ = child.kill();
            let _ = child.wait();
            let mut env = Envelope::failure(
                "compare",
                "start_timeout",
                "the review server did not report its loopback URL in time",
                exit::ERROR,
            );
            env.set_timings(timings);
            env
        }
    }
}

fn run_serve(
    ledger_path: &Path,
    id: &str,
    port: u16,
    idle_seconds: u64,
    ready_file: Option<&Path>,
    timings: &mut Timings,
) -> Envelope {
    let comp = match Ledger::open(ledger_path).and_then(|l| l.comparison(id)) {
        Ok(c) => c,
        Err(e) => {
            if let Some(rf) = ready_file {
                write_ready_atomic(
                    rf,
                    &json!({ "ok": false, "code": e.code(), "message": e.to_string() }),
                );
            }
            return ledger_failure(e, timings);
        }
    };

    let idle_timeout = if idle_seconds == 0 {
        None
    } else {
        Some(Duration::from_secs(idle_seconds))
    };
    let server = match ReviewServer::start(ServerConfig {
        ledger_path: ledger_path.to_path_buf(),
        comparison_id: id.to_string(),
        port,
        idle_timeout,
    }) {
        Ok(s) => s,
        Err(e) => {
            let code = match &e {
                ReviewError::Ledger(le) => le.code(),
                ReviewError::Bind { .. } => "bind_failed",
            };
            if let Some(rf) = ready_file {
                write_ready_atomic(
                    rf,
                    &json!({ "ok": false, "code": code, "message": e.to_string() }),
                );
            }
            let mut env = Envelope::failure("compare", code, e.to_string(), exit::ERROR);
            env.set_timings(timings);
            return env;
        }
    };

    let url = server.url();
    let bound_port = server.port();
    let pid = std::process::id();
    let info = json!({
        "ok": true,
        "url": url,
        "port": bound_port,
        "pid": pid,
        "comparison_id": comp.id,
        "revision": comp.revision,
    });
    if let Some(rf) = ready_file {
        write_ready_atomic(rf, &info);
    }

    server.run_until_idle();

    let mut env = Envelope::new("compare");
    env.push_result(&json!({
        "url": url,
        "port": bound_port,
        "pid": pid,
        "comparison_id": comp.id,
        "revision": comp.revision,
        "idle_seconds": idle_seconds,
        "stopped": true,
    }));
    env.set_timings(timings);
    env
}

fn write_ready_atomic(path: &Path, payload: &Value) {
    let tmp = path.with_extension("json.tmp");
    if let Ok(bytes) = serde_json::to_vec(payload) {
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }
}

fn ledger_failure(err: LedgerError, timings: &Timings) -> Envelope {
    let code = err.code();
    let exit_code = match &err {
        LedgerError::Absent(_) => exit::UNAVAILABLE,
        LedgerError::Invalid(_) | LedgerError::UnknownCandidate(_) => exit::USAGE,
        _ => exit::ERROR,
    };
    let mut env = Envelope::failure("compare", code, err.to_string(), exit_code);
    if matches!(err, LedgerError::Absent(_)) {
        env.degrade("ledger", "ledger_absent", None);
    }
    env.set_timings(timings);
    env
}

fn audio_json(a: &Option<Audio>) -> Value {
    match a {
        None => Value::Null,
        Some(a) => json!({
            "asset_id": a.asset_id,
            "duration_s": a.duration_s,
            "sample_rate": a.sample_rate,
            "channels": a.channels,
            "gain_db": a.gain_db,
            "loudness": a.loudness,
            "available": a.is_available(),
        }),
    }
}

fn comparison_json(c: &Comparison) -> Value {
    json!({
        "id": c.id,
        "project_id": c.project_id,
        "brief_id": c.brief_id,
        "brief_title": c.brief_title,
        "title": c.title,
        "round_label": c.round_label,
        "question": c.question,
        "switch_mode": c.switch_mode.as_str(),
        "state": c.state.as_str(),
        "revision": c.revision,
        "chosen": c.chosen,
        "note": c.note,
        "can_undo": c.can_undo,
        "last_write": c.last_write,
        "recommendation": c.recommendation,
        "created_at": c.created_at,
        "updated_at": c.updated_at,
        "candidates": c.candidates.iter().map(|k| json!({
            "id": k.id,
            "label": k.label,
            "title": k.title,
            "note": k.note,
            "region_key": k.region_key,
            "recipe_id": k.recipe_id,
            "solo": audio_json(&k.solo),
            "scene": audio_json(&k.scene),
        })).collect::<Vec<_>>(),
    })
}
