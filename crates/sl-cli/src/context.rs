//! Shared plumbing for commands: configuration, catalog access, worker
//! launcher, error envelopes, specs and progress reporting.

use sl_catalog::{Catalog, CatalogError, Control, JournalMode, Progress};
use sl_core::{exit, Config, Envelope, StoreState, Timings};
use sl_query::QueryError;
use sl_vector::{WorkerError, WorkerLauncher};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub struct Context {
    pub config_path: Option<PathBuf>,
    pub pretty: bool,
    pub progress: bool,
}

/// A failed step, already expressed as the envelope to print.
pub type Step<T> = Result<T, Box<Envelope>>;

impl Context {
    /// Load the configuration or produce the failure envelope.
    pub fn config(&self, command: &str, timings: &Timings) -> Step<Config> {
        match Config::load(self.config_path.as_deref()) {
            Ok(c) => Ok(c),
            Err(e) => {
                let mut env = Envelope::failure(command, e.code(), e.to_string(), exit::ERROR);
                env.suggest(
                    "sound-library status",
                    "create ~/.config/sound-library/config.toml with data_root, ledger_path and [[libraries]] first",
                );
                env.set_timings(timings);
                Err(Box::new(env))
            }
        }
    }

    /// Build a worker launcher from the effective configuration.
    pub fn worker_launcher(&self, config: &Config) -> WorkerLauncher {
        WorkerLauncher {
            socket: config.effective_worker_socket(),
            program: config.effective_worker_program(),
            start_timeout: Duration::from_secs(120),
        }
    }

    /// Verify that the catalog exists and its volume is mounted before calling
    /// a `sl-query` entrypoint that opens the catalog directly.
    pub fn ensure_catalog_ready(&self, command: &str, config: &Config, timings: &Timings) -> Step<()> {
        let (reason, detail) = match config.data_root_state() {
            StoreState::VolumeAbsent => {
                ("volume_absent", "the data volume is not mounted".to_string())
            }
            StoreState::Absent => ("uninitialized", "nothing has been scanned yet".to_string()),
            StoreState::Available => {
                if config.catalog_path().is_file() {
                    return Ok(());
                }
                ("uninitialized", "nothing has been scanned yet".to_string())
            }
        };
        let mut env = Envelope::failure(command, "catalog_unavailable", detail.clone(), exit::UNAVAILABLE);
        env.degrade("catalog", reason, Some(detail));
        if reason == "uninitialized" {
            env.suggest("sound-library scan", "nothing is catalogued yet");
        }
        env.set_timings(timings);
        Err(Box::new(env))
    }

    /// Open the catalog for writing. The data root is created only when its
    /// volume is mounted, and the journal mode comes from the recorded check.
    pub fn catalog_rw(&self, command: &str, config: &Config, timings: &mut Timings) -> Step<(Catalog, JournalMode)> {
        let unavailable = |reason: &str, message: String, timings: &Timings| {
            let mut env = Envelope::failure(command, "catalog_unavailable", message, exit::UNAVAILABLE);
            env.degrade("catalog", reason, None);
            env.set_timings(timings);
            Box::new(env)
        };
        if config.data_root_state() == StoreState::VolumeAbsent {
            return Err(unavailable(
                "volume_absent",
                "the data volume is not mounted, so the catalog cannot be opened".into(),
                timings,
            ));
        }
        if let Err(e) = config.ensure_data_root() {
            return Err(unavailable("data_root_unwritable", e, timings));
        }
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("sound-library"));
        let dir = config.catalog_dir();
        let mode = match timings.stage("journal_check", || {
            sl_catalog::choose_journal_mode(config.journal_mode, &dir, &exe)
        }) {
            Ok(m) => m,
            Err(e) => return Err(unavailable("journal_check_failed", e.to_string(), timings)),
        };
        match timings.stage("catalog_open", || Catalog::open(&config.catalog_path(), mode)) {
            Ok(c) => Ok((c, mode)),
            Err(e) => Err(unavailable("open_failed", e.to_string(), timings)),
        }
    }

    /// Open the catalog for reading, or say why it cannot be read.
    pub fn catalog_ro(&self, config: &Config) -> Result<Catalog, (&'static str, String)> {
        match config.data_root_state() {
            StoreState::VolumeAbsent => {
                return Err(("volume_absent", "the data volume is not mounted".into()))
            }
            StoreState::Absent => {
                return Err(("uninitialized", "nothing has been scanned yet".into()))
            }
            StoreState::Available => {}
        }
        match Catalog::open_existing(&config.catalog_path()) {
            Ok(c) => Ok(c),
            Err(CatalogError::Unavailable(m)) => Err(("uninitialized", m)),
            Err(e) => Err(("open_failed", e.to_string())),
        }
    }

    /// A progress callback that prints JSON lines on stderr at most four
    /// times a second when `--progress` is set.
    pub fn reporter(&self, stage: &str, library: Option<&str>) -> impl FnMut(&Progress) -> Control {
        let enabled = self.progress;
        let stage = stage.to_string();
        let library = library.map(str::to_string);
        let mut last = Instant::now();
        move |p: &Progress| {
            if enabled && (last.elapsed().as_millis() >= 250 || p.done == p.total) {
                last = Instant::now();
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "progress": { "stage": stage, "library": library, "done": p.done,
                                      "total": p.total, "failed": p.failed, "skipped": p.skipped }
                    })
                );
            }
            Control::Continue
        }
    }
}

/// Merge inner stage timings into a CLI `Timings` recorder, skipping `"total"`.
pub fn merge_timings(timings: &mut Timings, map: &BTreeMap<String, f64>) {
    for (k, v) in map {
        if k != "total" {
            timings.add(k, *v);
        }
    }
}

/// Convert a [`QueryError`] into an appropriate KTD6 failure envelope.
pub fn query_error_envelope(command: &str, err: QueryError, timings: &Timings) -> Envelope {
    let mut env = match &err {
        QueryError::InvalidRequest(_) => {
            Envelope::failure(command, "invalid_request", err.to_string(), exit::USAGE)
        }
        QueryError::NotFound(_) => {
            Envelope::failure(command, "not_found", err.to_string(), exit::ERROR)
        }
        QueryError::Unavailable(_) => {
            let mut e = Envelope::failure(command, "unavailable", err.to_string(), exit::UNAVAILABLE);
            e.degrade("catalog", "unavailable", Some(err.to_string()));
            e
        }
        QueryError::Catalog(CatalogError::Unavailable(msg)) => {
            let mut e = Envelope::failure(command, "catalog_unavailable", msg.clone(), exit::UNAVAILABLE);
            e.degrade("catalog", "unavailable", Some(msg.clone()));
            e
        }
        QueryError::Worker(WorkerError::Unavailable { reason, detail }) => {
            let mut e = Envelope::failure(command, "worker_unavailable", detail.clone(), exit::UNAVAILABLE);
            e.degrade("worker", *reason, Some(detail.clone()));
            if *reason == "not_running" {
                e.suggest(
                    "SOUND_LIBRARY_WORKER=/path/to/worker/run-worker.sh sound-library status --pretty",
                    "set worker_program in ~/.config/sound-library/config.toml or SOUND_LIBRARY_WORKER",
                );
            }
            e
        }
        QueryError::Worker(_) => {
            let mut e = Envelope::failure(command, "worker_error", err.to_string(), exit::ERROR);
            e.degrade("worker", "error", Some(err.to_string()));
            e
        }
        QueryError::Vector(_) => {
            let mut e = Envelope::failure(command, "vector_error", err.to_string(), exit::ERROR);
            e.degrade("vectors", "error", Some(err.to_string()));
            e
        }
        QueryError::Interrupted => {
            let mut e = Envelope::new(command);
            e.degrade(command, "interrupted", None);
            e
        }
        _ => Envelope::failure(command, "query_failed", err.to_string(), exit::ERROR),
    };
    env.set_timings(timings);
    env
}

/// Read a JSON spec from a path or `"-"` (stdin), returning its text and an
/// absolute base directory used to resolve relative paths inside the spec.
pub fn read_spec(spec: &str) -> Result<(String, PathBuf), String> {
    if spec == "-" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("could not read spec from stdin: {e}"))?;
        let base = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Ok((buf, base))
    } else {
        let raw_path = PathBuf::from(spec);
        let abs_path = if raw_path.is_absolute() {
            raw_path
        } else {
            std::env::current_dir()
                .map_err(|e| format!("could not resolve working directory: {e}"))?
                .join(raw_path)
        };
        let text = std::fs::read_to_string(&abs_path)
            .map_err(|e| format!("could not read spec {spec}: {e}"))?;
        let base = abs_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        Ok((text, base))
    }
}

/// If a valid config is present and `path` sits inside any configured read-only
/// library root (resolving symlinks and case on macOS), return a refusal envelope.
pub fn reject_if_inside_library(
    ctx: &Context,
    command: &str,
    label: &str,
    path: &Path,
    timings: &Timings,
) -> Option<Envelope> {
    let Ok(config) = Config::load(ctx.config_path.as_deref()) else {
        return None;
    };
    let lib = config.library_containing(path)?;
    let mut env = Envelope::failure(
        command,
        "readonly_library",
        format!("{label} must not sit inside read-only library {:?}", lib.id),
        exit::USAGE,
    );
    env.set_timings(timings);
    Some(env)
}

/// Short non-sensitive prefix of a hex checkpoint digest for display.
pub fn short_prefix(hex: &str) -> &str {
    &hex[..hex.len().min(12)]
}
