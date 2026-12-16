//! The durable ledger: comparisons, their candidates, the agent's
//! recommendation, every decision with its revision, notes and the candidates
//! a brief has rejected.
//!
//! It is one SQLite file inside the consumer project and outlives the
//! rebuildable catalog. Every process (the review page server, the CLI) opens
//! its own connection; a write runs in one immediate transaction and must
//! present the current revision of the comparison it changes.

pub mod compare;

pub use compare::{
    is_asset_id, is_comparison_id, Action, Actor, Audio, Candidate, Comparison, DecisionRecord,
    ListFilter, Loudness, NewAudio, NewCandidate, NewComparison, Recommendation, Rejected, State,
    Summary, SwitchMode, Variant, Via, Write, WriteInfo, MAX_CANDIDATES,
};

use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Version of the ledger schema, stored in `PRAGMA user_version`.
pub const SCHEMA_VERSION: i64 = 1;
const SCHEMA_SQL: &str = include_str!("schema.sql");

#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("no ledger at {0}")]
    Absent(PathBuf),
    #[error("no comparison with id {0}")]
    NotFound(String),
    #[error("revision {presented} is stale: the comparison is at revision {current}")]
    StaleRevision { presented: i64, current: i64 },
    #[error("the comparison has no candidate labelled {0}")]
    UnknownCandidate(String),
    #[error("nothing to undo")]
    NothingToUndo,
    #[error("{0}")]
    Invalid(String),
    #[error("ledger schema version {found} is newer than this build supports ({supported})")]
    SchemaTooNew { found: i64, supported: i64 },
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl LedgerError {
    /// Stable machine-readable code for envelopes and HTTP bodies.
    pub fn code(&self) -> &'static str {
        match self {
            LedgerError::Absent(_) => "ledger_absent",
            LedgerError::NotFound(_) => "comparison_not_found",
            LedgerError::StaleRevision { .. } => "stale_revision",
            LedgerError::UnknownCandidate(_) => "unknown_candidate",
            LedgerError::NothingToUndo => "nothing_to_undo",
            LedgerError::Invalid(_) => "invalid",
            LedgerError::SchemaTooNew { .. } => "ledger_too_new",
            LedgerError::Sqlite(_) => "ledger_failed",
            LedgerError::Io(_) => "ledger_failed",
        }
    }
}

pub type Result<T> = std::result::Result<T, LedgerError>;

pub struct Ledger {
    conn: Connection,
}

impl Ledger {
    /// Open an existing ledger. A missing file is an error and nothing is created.
    pub fn open(path: &Path) -> Result<Ledger> {
        if !path.is_file() {
            return Err(LedgerError::Absent(path.to_path_buf()));
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Self::prepare(conn)
    }

    /// Open the ledger, creating the file, its folder and the schema when absent.
    pub fn open_or_create(path: &Path) -> Result<Ledger> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        Self::prepare(Connection::open(path)?)
    }

    fn prepare(mut conn: Connection) -> Result<Ledger> {
        conn.busy_timeout(Duration::from_secs(10))?;
        // A rollback journal with full sync: a committed write is on disk in
        // the one database file, whatever happens to the process afterwards.
        let _: String = conn.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))?;
        conn.execute_batch("PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON;")?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let found: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if found > SCHEMA_VERSION {
            return Err(LedgerError::SchemaTooNew { found, supported: SCHEMA_VERSION });
        }
        if found == 0 {
            tx.execute_batch(SCHEMA_SQL)?;
            tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
        }
        tx.commit()?;
        Ok(Ledger { conn })
    }
}
