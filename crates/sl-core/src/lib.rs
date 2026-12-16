//! Shared contracts for the sound-library workspace: the JSON envelope every
//! command emits (KTD6), the configuration file, exit codes, the size-limited
//! file cache and text hygiene for untrusted library metadata.

pub mod cache;
pub mod config;
pub mod envelope;
pub mod text;

pub use config::{Config, ConfigError, JournalPref, LibraryConfig, StoreState};
pub use envelope::{
    exit, Coverage, Degraded, Envelope, ErrorInfo, LibraryCoverage, NextStep, Timings, SCHEMA,
};

/// Seconds since the Unix epoch, used for every timestamp the stores keep.
pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
