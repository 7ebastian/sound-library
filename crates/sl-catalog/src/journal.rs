//! Journal mode check for the data volume (KTD1).
//!
//! WAL needs working file locks and a shared-memory file, which removable
//! and non-native filesystems do not always provide. Before the first import
//! the CLI runs this check in the catalog folder: a child process commits
//! batches in a loop and is killed mid-write several times, while the parent
//! reads and contends for the write lock. WAL is used only when every round
//! recovers with whole batches and a clean integrity check. Otherwise the
//! same check runs for the rollback journal and that mode is recorded.

use crate::{CatalogError, JournalMode, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Rows per committed batch written by the child.
pub const BATCH_ROWS: i64 = 200;
const ROUNDS: usize = 5;
pub const MARKER_FILE: &str = "journal-mode.json";
const PROBE_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS probe (batch INTEGER NOT NULL, n INTEGER NOT NULL, payload TEXT NOT NULL); \
     CREATE INDEX IF NOT EXISTS probe_batch ON probe(batch);";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModeResult {
    pub mode: JournalMode,
    pub passed: bool,
    pub kill_rounds: usize,
    /// Batches the child reported as committed across all rounds.
    pub acknowledged_batches: i64,
    /// Batches found after the last kill.
    pub recovered_batches: i64,
    /// Reads taken while the child was writing.
    pub concurrent_reads: u64,
    /// Second-writer attempts refused with a busy error, as locking requires.
    pub busy_refusals: u64,
    pub failure: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalCheckReport {
    pub chosen: JournalMode,
    pub checked_at: i64,
    pub results: Vec<ModeResult>,
}

fn open(db: &Path, mode: JournalMode) -> rusqlite::Result<Connection> {
    let conn = Connection::open(db)?;
    conn.busy_timeout(Duration::from_secs(10))?;
    let _: String = conn.query_row(&format!("PRAGMA journal_mode = {}", mode.pragma()), [], |r| r.get(0))?;
    let sync = if mode == JournalMode::Wal { "NORMAL" } else { "FULL" };
    conn.execute_batch(&format!("PRAGMA synchronous = {sync};"))?;
    Ok(conn)
}

/// Body of the child process: commit batches forever, printing each batch
/// number after its commit returns. The parent kills it.
pub fn journal_writer(db: &Path, mode: JournalMode) -> Result<()> {
    let mut conn = open(db, mode)?;
    conn.execute_batch(
        PROBE_SCHEMA,
    )?;
    let mut batch: i64 =
        conn.query_row("SELECT COALESCE(MAX(batch), 0) FROM probe", [], |r| r.get(0))?;
    let payload = "x".repeat(512);
    let stdout = std::io::stdout();
    loop {
        batch += 1;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare_cached("INSERT INTO probe(batch, n, payload) VALUES (?1, ?2, ?3)")?;
            for n in 0..BATCH_ROWS {
                stmt.execute(rusqlite::params![batch, n, payload])?;
            }
        }
        tx.commit()?;
        let mut out = stdout.lock();
        if writeln!(out, "{batch}").is_err() || out.flush().is_err() {
            return Ok(());
        }
    }
}

fn check_mode(dir: &Path, exe: &Path, mode: JournalMode) -> ModeResult {
    let mut result = ModeResult {
        mode,
        passed: false,
        kill_rounds: 0,
        acknowledged_batches: 0,
        recovered_batches: 0,
        concurrent_reads: 0,
        busy_refusals: 0,
        failure: None,
    };
    let db = dir.join(format!("probe-{}.sqlite", mode.as_str()));
    let outcome = (|| -> std::result::Result<(), String> {
        {
            let conn = open(&db, mode).map_err(|e| format!("open: {e}"))?;
            let got: String = conn
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .map_err(|e| format!("journal_mode: {e}"))?;
            if !got.eq_ignore_ascii_case(mode.pragma()) {
                return Err(format!("sqlite chose {got} in place of {}", mode.pragma()));
            }
            conn.execute_batch(
                PROBE_SCHEMA,
            )
            .map_err(|e| format!("create: {e}"))?;
        }
        let mut last_ack = 0i64;
        for round in 0..ROUNDS {
            let mut child = Command::new(exe)
                .args(["selfcheck", "journal-writer", "--mode", mode.as_str(), "--db"])
                .arg(&db)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("spawn writer: {e}"))?;
            let stdout = child.stdout.take().ok_or("writer has no stdout")?;
            let mut lines = BufReader::new(stdout).lines();
            let reader = open(&db, mode).map_err(|e| format!("reader open: {e}"))?;
            let second = Connection::open(&db).map_err(|e| format!("second writer open: {e}"))?;
            second.busy_timeout(Duration::from_millis(0)).map_err(|e| e.to_string())?;

            // Let it commit a varying number of batches, reading and contending meanwhile.
            let target = 6 + round as i64 * 5;
            let started = Instant::now();
            let mut acked_this_round = 0i64;
            while acked_this_round < target {
                if started.elapsed() > Duration::from_secs(60) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("writer made no progress within 60 s".into());
                }
                match lines.next() {
                    Some(Ok(line)) => {
                        if let Ok(b) = line.trim().parse::<i64>() {
                            last_ack = last_ack.max(b);
                            acked_this_round += 1;
                        }
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err("writer exited before it was killed".into());
                    }
                }
                // A reader must always see whole batches: its newest batch is
                // complete and no earlier one is missing.
                let (newest, rows, batches): (i64, i64, i64) = reader
                    .query_row(
                        "SELECT m, (SELECT COUNT(*) FROM probe WHERE batch = m), \
                                (SELECT COUNT(*) FROM probe) / ?1 \
                         FROM (SELECT COALESCE(MAX(batch), 0) AS m FROM probe)",
                        [BATCH_ROWS],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .map_err(|e| format!("concurrent read: {e}"))?;
                if newest > 0 && (rows != BATCH_ROWS || batches != newest) {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "reader saw a partial batch: batch {newest} has {rows} rows, {batches} whole batches"
                    ));
                }
                result.concurrent_reads += 1;
                // A second writer is either admitted between batches or refused as busy.
                match second.execute_batch("BEGIN IMMEDIATE; ROLLBACK;") {
                    Ok(()) => {}
                    Err(rusqlite::Error::SqliteFailure(e, _))
                        if e.code == rusqlite::ErrorCode::DatabaseBusy
                            || e.code == rusqlite::ErrorCode::DatabaseLocked =>
                    {
                        result.busy_refusals += 1;
                    }
                    Err(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(format!("second writer: {e}"));
                    }
                }
            }
            // Kill without warning, at a different point of the write each round.
            std::thread::sleep(Duration::from_micros(300 + 1700 * round as u64));
            child.kill().map_err(|e| format!("kill: {e}"))?;
            let _ = child.wait();
            // Every acknowledgement the writer printed before it died counts,
            // including those still waiting in the pipe.
            for line in lines.by_ref().map_while(|l| l.ok()) {
                if let Ok(b) = line.trim().parse::<i64>() {
                    last_ack = last_ack.max(b);
                }
            }
            drop(reader);
            drop(second);
            result.kill_rounds += 1;

            // Recovery: open, check integrity, and require whole batches only.
            let conn = open(&db, mode).map_err(|e| format!("reopen after kill: {e}"))?;
            let check: String = conn
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .map_err(|e| format!("integrity_check: {e}"))?;
            if check != "ok" {
                return Err(format!("integrity_check after kill: {check}"));
            }
            let partial: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM (SELECT batch FROM probe GROUP BY batch HAVING COUNT(*) != ?1)",
                    [BATCH_ROWS],
                    |r| r.get(0),
                )
                .map_err(|e| format!("partial batch query: {e}"))?;
            if partial != 0 {
                return Err(format!("{partial} partial batches survived a kill"));
            }
            let (max_batch, batches): (i64, i64) = conn
                .query_row("SELECT COALESCE(MAX(batch), 0), COUNT(DISTINCT batch) FROM probe", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .map_err(|e| format!("batch count: {e}"))?;
            if max_batch < last_ack {
                return Err(format!("acknowledged batch {last_ack} was lost, found up to {max_batch}"));
            }
            if batches != max_batch {
                return Err(format!("{batches} batches present but numbering reaches {max_batch}"));
            }
            result.recovered_batches = batches;
        }
        result.acknowledged_batches = last_ack;
        Ok(())
    })();
    match outcome {
        Ok(()) => result.passed = true,
        Err(e) => result.failure = Some(e),
    }
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut name = db.clone().into_os_string();
        name.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(name));
    }
    result
}

/// Run the kill-mid-write check inside `catalog_dir` and write the marker.
/// `exe` is the `sound-library` binary, re-invoked as the writer.
pub fn run_journal_check(catalog_dir: &Path, exe: &Path) -> Result<JournalCheckReport> {
    std::fs::create_dir_all(catalog_dir)?;
    let work = catalog_dir.join(format!("journal-check-{}", std::process::id()));
    std::fs::create_dir_all(&work)?;
    let mut results = vec![check_mode(&work, exe, JournalMode::Wal)];
    let chosen = if results[0].passed {
        JournalMode::Wal
    } else {
        results.push(check_mode(&work, exe, JournalMode::Rollback));
        JournalMode::Rollback
    };
    let _ = std::fs::remove_dir_all(&work);
    if !results.last().map(|r| r.passed).unwrap_or(false) {
        return Err(CatalogError::Unavailable(format!(
            "neither journal mode survived the interrupted-write check: {}",
            results
                .iter()
                .map(|r| format!("{}: {}", r.mode.as_str(), r.failure.clone().unwrap_or_default()))
                .collect::<Vec<_>>()
                .join("; ")
        )));
    }
    let report = JournalCheckReport { chosen, checked_at: sl_core::now_unix(), results };
    let marker = catalog_dir.join(MARKER_FILE);
    let tmp = catalog_dir.join(format!(".{MARKER_FILE}.tmp-{}", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec_pretty(&report).unwrap_or_default())?;
    std::fs::rename(&tmp, &marker)?;
    Ok(report)
}

/// The recorded result of an earlier check, if any.
pub fn read_marker(catalog_dir: &Path) -> Option<JournalCheckReport> {
    let bytes = std::fs::read(catalog_dir.join(MARKER_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Journal mode for the catalog in `catalog_dir`: the configured mode, else
/// the recorded check, else a fresh check run now with `exe`.
pub fn choose_journal_mode(
    pref: sl_core::JournalPref,
    catalog_dir: &Path,
    exe: &Path,
) -> Result<JournalMode> {
    match pref {
        sl_core::JournalPref::Wal => Ok(JournalMode::Wal),
        sl_core::JournalPref::Rollback => Ok(JournalMode::Rollback),
        sl_core::JournalPref::Auto => match read_marker(catalog_dir) {
            Some(report) => Ok(report.chosen),
            None => Ok(run_journal_check(catalog_dir, exe)?.chosen),
        },
    }
}
