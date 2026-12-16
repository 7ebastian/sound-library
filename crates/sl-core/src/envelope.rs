//! The single JSON envelope every `sound-library` command prints (KTD6).
//!
//! Fields: `schema`, `command`, `ok`, `coverage`, `degraded`, `timings_ms`,
//! `results`, `next`, plus `error` when `ok` is false. `results` is always an
//! array so agents can page any command the same way.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Instant;

/// Version of the envelope contract. Bump on any breaking change.
pub const SCHEMA: &str = "sound-library/v1";

/// Process exit codes. A command that worked with reduced capability exits
/// with `DEGRADED` so callers can tell it apart from a clean run and a failure.
pub mod exit {
    pub const OK: i32 = 0;
    pub const ERROR: i32 = 1;
    pub const USAGE: i32 = 2;
    pub const DEGRADED: i32 = 3;
    pub const UNAVAILABLE: i32 = 4;
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LibraryCoverage {
    pub library: String,
    /// Entries with a decodable file on disk.
    pub playable: u64,
    /// Every catalogued entry: files on disk plus spreadsheet rows without a file.
    pub listed: u64,
    /// Spreadsheet rows that have no file.
    pub listed_only: u64,
    /// Files on disk that failed validation or decoding.
    pub failed: u64,
    /// Files that were catalogued and are no longer on disk.
    pub missing: u64,
    /// Playable files with regions and measurements.
    pub analyzed: u64,
    /// Playable files with vectors.
    pub embedded: u64,
    /// Non-stale regions.
    pub regions: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Coverage {
    pub playable: u64,
    pub listed: u64,
    pub listed_only: u64,
    pub failed: u64,
    pub missing: u64,
    pub analyzed: u64,
    pub embedded: u64,
    pub regions: u64,
    pub libraries: Vec<LibraryCoverage>,
}

impl Coverage {
    pub fn from_libraries(libraries: Vec<LibraryCoverage>) -> Self {
        let mut c = Coverage::default();
        for l in &libraries {
            c.playable += l.playable;
            c.listed += l.listed;
            c.listed_only += l.listed_only;
            c.failed += l.failed;
            c.missing += l.missing;
            c.analyzed += l.analyzed;
            c.embedded += l.embedded;
            c.regions += l.regions;
        }
        c.libraries = libraries;
        c
    }
}

/// One capability that is reduced or absent, with the cause (R8).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Degraded {
    /// Stable component name: `catalog`, `library:<id>`, `worker`, `vectors`, `ledger`.
    pub component: String,
    /// Stable machine-readable cause, e.g. `volume_absent`.
    pub reason: String,
    /// Short human-readable explanation. Never contains library text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NextStep {
    pub command: String,
    pub why: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorInfo {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Envelope {
    pub schema: String,
    pub command: String,
    pub ok: bool,
    /// `null` when the catalog cannot be read.
    pub coverage: Option<Coverage>,
    pub degraded: Vec<Degraded>,
    /// Measured tool time per stage, in milliseconds. `total` is always present.
    pub timings_ms: BTreeMap<String, f64>,
    pub results: Vec<Value>,
    pub next: Vec<NextStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorInfo>,
    /// Exit code override for failures; not part of the JSON.
    #[serde(skip)]
    exit_override: Option<i32>,
}

impl Envelope {
    pub fn new(command: impl Into<String>) -> Self {
        Envelope {
            schema: SCHEMA.to_string(),
            command: command.into(),
            ok: true,
            coverage: None,
            degraded: Vec::new(),
            timings_ms: BTreeMap::new(),
            results: Vec::new(),
            next: Vec::new(),
            error: None,
            exit_override: None,
        }
    }

    /// A failed envelope. `exit_code` is one of the [`exit`] constants.
    pub fn failure(
        command: impl Into<String>,
        code: impl Into<String>,
        message: impl Into<String>,
        exit_code: i32,
    ) -> Self {
        let mut e = Envelope::new(command);
        e.fail(code, message, exit_code);
        e
    }

    pub fn fail(&mut self, code: impl Into<String>, message: impl Into<String>, exit_code: i32) {
        self.ok = false;
        self.error = Some(ErrorInfo { code: code.into(), message: message.into() });
        self.exit_override = Some(exit_code);
    }

    pub fn degrade(
        &mut self,
        component: impl Into<String>,
        reason: impl Into<String>,
        detail: Option<String>,
    ) {
        self.degraded.push(Degraded {
            component: component.into(),
            reason: reason.into(),
            detail,
        });
    }

    pub fn push_result<T: Serialize>(&mut self, item: &T) {
        self.results
            .push(serde_json::to_value(item).unwrap_or(Value::Null));
    }

    pub fn suggest(&mut self, command: impl Into<String>, why: impl Into<String>) {
        self.next.push(NextStep { command: command.into(), why: why.into() });
    }

    pub fn set_timings(&mut self, timings: &Timings) {
        self.timings_ms = timings.finish();
    }

    /// `ERROR`-class code when not ok, `DEGRADED` when ok with reduced
    /// capability, otherwise `OK`.
    pub fn exit_code(&self) -> i32 {
        if !self.ok {
            return self.exit_override.unwrap_or(exit::ERROR);
        }
        if !self.degraded.is_empty() {
            return exit::DEGRADED;
        }
        exit::OK
    }

    pub fn to_json(&self, pretty: bool) -> String {
        let r = if pretty {
            serde_json::to_string_pretty(self)
        } else {
            serde_json::to_string(self)
        };
        r.unwrap_or_else(|_| {
            format!(
                "{{\"schema\":\"{SCHEMA}\",\"ok\":false,\"error\":{{\"code\":\"serialize\",\"message\":\"envelope could not be serialised\"}}}}"
            )
        })
    }
}

/// Per-stage wall-clock timings (R9). `total` runs from construction.
#[derive(Debug)]
pub struct Timings {
    started: Instant,
    stages: BTreeMap<String, f64>,
}

impl Default for Timings {
    fn default() -> Self {
        Self::new()
    }
}

impl Timings {
    pub fn new() -> Self {
        Timings { started: Instant::now(), stages: BTreeMap::new() }
    }

    /// Run `f` and add its duration to stage `name`.
    pub fn stage<T>(&mut self, name: &str, f: impl FnOnce() -> T) -> T {
        let t = Instant::now();
        let out = f();
        self.add(name, t.elapsed().as_secs_f64() * 1000.0);
        out
    }

    pub fn add(&mut self, name: &str, ms: f64) {
        *self.stages.entry(name.to_string()).or_insert(0.0) += ms;
    }

    pub fn finish(&self) -> BTreeMap<String, f64> {
        let mut out: BTreeMap<String, f64> = self
            .stages
            .iter()
            .map(|(k, v)| (k.clone(), round3(*v)))
            .collect();
        out.insert(
            "total".to_string(),
            round3(self.started.elapsed().as_secs_f64() * 1000.0),
        );
        out
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_has_contract_fields() {
        let mut e = Envelope::new("status");
        e.set_timings(&Timings::new());
        let v: Value = serde_json::from_str(&e.to_json(false)).unwrap();
        for key in ["schema", "command", "ok", "coverage", "degraded", "timings_ms", "results", "next"] {
            assert!(v.get(key).is_some(), "missing {key}");
        }
        assert_eq!(v["schema"], SCHEMA);
        assert!(v["timings_ms"]["total"].is_number());
        assert!(v.get("error").is_none());
        assert_eq!(e.exit_code(), exit::OK);
    }

    #[test]
    fn exit_codes_distinguish_degraded_and_failed() {
        let mut e = Envelope::new("status");
        e.degrade("catalog", "volume_absent", None);
        assert_eq!(e.exit_code(), exit::DEGRADED);
        let f = Envelope::failure("scan", "catalog_unavailable", "x", exit::UNAVAILABLE);
        assert_eq!(f.exit_code(), exit::UNAVAILABLE);
        assert!(!f.ok);
    }
}
