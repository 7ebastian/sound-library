//! The rebuildable catalog: files, text fields, spreadsheet rows, the FTS5
//! lexical index, regions and measurements (KTD1, KTD2, KTD3).
//!
//! One process writes at a time. Readers open with [`Catalog::open_existing`],
//! which never creates or alters the database, or with
//! [`Catalog::open_settled`] for a single short read.

pub mod analyze;
pub mod images;
pub mod journal;
pub mod riff;
pub mod scan;
pub mod sheet;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sl_core::{Config, Coverage, LibraryCoverage};
use sl_dsp::{Grid, Measurement, PeakLevel, RegionHints, RegionKind};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub use analyze::{analyze_pending, AnalyzeOptions, AnalyzeReport};
pub use journal::{choose_journal_mode, run_journal_check, JournalCheckReport};
pub use scan::{scan_library, Control, Progress, ScanOptions, ScanReport};

/// Version of the catalog schema, stored in `PRAGMA user_version`.
pub const SCHEMA_VERSION: i64 = 1;
const SCHEMA_SQL: &str = include_str!("schema.sql");

#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("interrupted")]
    Interrupted,
    #[error("catalog schema version {found} is newer than this build supports ({supported})")]
    SchemaTooNew { found: i64, supported: i64 },
    #[error("journal mode {wanted} is not available here (sqlite chose {got})")]
    JournalUnavailable { wanted: String, got: String },
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, CatalogError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JournalMode {
    Wal,
    /// SQLite's rollback journal (`DELETE` mode).
    Rollback,
}

impl JournalMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            JournalMode::Wal => "wal",
            JournalMode::Rollback => "rollback",
        }
    }
    fn pragma(&self) -> &'static str {
        match self {
            JournalMode::Wal => "wal",
            JournalMode::Rollback => "delete",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FileState {
    Listed,
    Present,
    Hashed,
    Analyzed,
    Embedded,
    Failed,
    Missing,
}

impl FileState {
    pub fn as_str(&self) -> &'static str {
        match self {
            FileState::Listed => "listed",
            FileState::Present => "present",
            FileState::Hashed => "hashed",
            FileState::Analyzed => "analyzed",
            FileState::Embedded => "embedded",
            FileState::Failed => "failed",
            FileState::Missing => "missing",
        }
    }

    pub fn parse(s: &str) -> FileState {
        match s {
            "present" => FileState::Present,
            "hashed" => FileState::Hashed,
            "analyzed" => FileState::Analyzed,
            "embedded" => FileState::Embedded,
            "failed" => FileState::Failed,
            "missing" => FileState::Missing,
            _ => FileState::Listed,
        }
    }

    /// A validated file is on disk.
    pub fn is_playable(&self) -> bool {
        matches!(self, FileState::Hashed | FileState::Analyzed | FileState::Embedded)
    }
}

/// One catalogued entry. Text fields come from recordings and spreadsheets
/// and are untrusted data.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FileRecord {
    pub id: i64,
    pub library_id: String,
    pub filename: String,
    /// Relative to the library root. `None` for a listed-only entry.
    pub rel_path: Option<String>,
    pub state: FileState,
    pub content_hash: Option<String>,
    pub previous_hash: Option<String>,
    pub changed_at: Option<i64>,
    pub size_bytes: Option<u64>,
    pub mtime_ns: Option<i64>,
    pub format: Option<String>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub bits_per_sample: Option<u16>,
    pub frames: Option<u64>,
    pub duration_s: Option<f64>,
    pub cue_frames: Vec<u64>,
    pub cat_id: Option<String>,
    pub category: Option<String>,
    pub sub_category: Option<String>,
    pub fx_name: Option<String>,
    pub keywords: Option<String>,
    pub description: Option<String>,
    pub failure: Option<String>,
    pub analysis_version: Option<i64>,
}

const FILE_COLS: &str = "id, library_id, filename, rel_path, state, content_hash, previous_hash, \
    changed_at, size_bytes, mtime_ns, format, sample_rate, channels, bits_per_sample, frames, \
    duration_s, cue_frames, cat_id, category, sub_category, fx_name, keywords, description, \
    failure, analysis_version";

fn file_from_row(row: &Row<'_>) -> rusqlite::Result<FileRecord> {
    let state: String = row.get(4)?;
    let cues: Option<String> = row.get(16)?;
    Ok(FileRecord {
        id: row.get(0)?,
        library_id: row.get(1)?,
        filename: row.get(2)?,
        rel_path: row.get(3)?,
        state: FileState::parse(&state),
        content_hash: row.get(5)?,
        previous_hash: row.get(6)?,
        changed_at: row.get(7)?,
        size_bytes: row.get::<_, Option<i64>>(8)?.map(|v| v as u64),
        mtime_ns: row.get(9)?,
        format: row.get(10)?,
        sample_rate: row.get::<_, Option<i64>>(11)?.map(|v| v as u32),
        channels: row.get::<_, Option<i64>>(12)?.map(|v| v as u16),
        bits_per_sample: row.get::<_, Option<i64>>(13)?.map(|v| v as u16),
        frames: row.get::<_, Option<i64>>(14)?.map(|v| v as u64),
        duration_s: row.get(15)?,
        cue_frames: cues.and_then(|c| serde_json::from_str(&c).ok()).unwrap_or_default(),
        cat_id: row.get(17)?,
        category: row.get(18)?,
        sub_category: row.get(19)?,
        fx_name: row.get(20)?,
        keywords: row.get(21)?,
        description: row.get(22)?,
        failure: row.get(23)?,
        analysis_version: row.get(24)?,
    })
}

/// One distinct value of a metadata field with every source that gave it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FieldValue {
    pub field: String,
    pub value: String,
    /// Sources in priority order, e.g. `ixml_user`, `bext`, `sheet`.
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RegionRecord {
    pub id: i64,
    /// Stable across catalog rebuilds: `<hash16>:<kind letter>:<start>-<end>`.
    pub key: String,
    pub file_id: i64,
    pub content_hash: String,
    pub kind: RegionKind,
    /// Source sample frames, half open.
    pub start_frame: u64,
    pub end_frame: u64,
    pub sample_rate: u32,
    pub channels: u16,
    pub duration_s: f64,
    /// True once the file bytes changed after this region was cut.
    pub stale: bool,
    pub hints: RegionHints,
    pub measurement: Measurement,
}

const REGION_COLS: &str = "r.id, r.key, r.file_id, r.content_hash, r.kind, r.start_frame, \
    r.end_frame, r.sample_rate, r.channels, r.duration_s, r.stale, r.hints, r.lufs_i, \
    r.true_peak_db, r.sample_peak_db, r.rms_db, r.energy_db, r.crest_db, r.centroid_hz, \
    r.band_db, r.attack_ms, r.decay_ms, r.onset_count, r.onsets, r.loop_seam, r.channel_rms_db, \
    r.width, r.mono_compat";

fn region_from_row(row: &Row<'_>) -> rusqlite::Result<RegionRecord> {
    let kind: String = row.get(4)?;
    let start: i64 = row.get(5)?;
    let end: i64 = row.get(6)?;
    let hints: Option<String> = row.get(11)?;
    let band_db: Option<String> = row.get(19)?;
    let onsets: Option<String> = row.get(23)?;
    let channel_rms: Option<String> = row.get(25)?;
    let duration_s: f64 = row.get(9)?;
    Ok(RegionRecord {
        id: row.get(0)?,
        key: row.get(1)?,
        file_id: row.get(2)?,
        content_hash: row.get(3)?,
        kind: RegionKind::parse(&kind).unwrap_or(RegionKind::Window),
        start_frame: start as u64,
        end_frame: end as u64,
        sample_rate: row.get::<_, i64>(7)? as u32,
        channels: row.get::<_, i64>(8)? as u16,
        duration_s,
        stale: row.get::<_, i64>(10)? != 0,
        hints: hints.and_then(|h| serde_json::from_str(&h).ok()).unwrap_or_default(),
        measurement: Measurement {
            frames: (end - start) as u64,
            duration_s,
            lufs_i: row.get(12)?,
            true_peak_db: row.get(13)?,
            sample_peak_db: row.get(14)?,
            rms_db: row.get(15)?,
            energy_db: row.get(16)?,
            crest_db: row.get(17)?,
            centroid_hz: row.get(18)?,
            band_db: band_db.and_then(|b| serde_json::from_str(&b).ok()).unwrap_or_default(),
            attack_ms: row.get(20)?,
            decay_ms: row.get(21)?,
            onset_count: row.get::<_, i64>(22)? as u32,
            onsets: onsets.and_then(|b| serde_json::from_str(&b).ok()).unwrap_or_default(),
            loop_seam: row.get(24)?,
            channel_rms_db: channel_rms.and_then(|b| serde_json::from_str(&b).ok()).unwrap_or_default(),
            width: row.get(26)?,
            mono_compat: row.get(27)?,
        },
    })
}

/// Stable key for a region, derived from content so it survives a rebuild.
pub fn region_key(content_hash: &str, kind: RegionKind, start_frame: u64, end_frame: u64) -> String {
    let short = &content_hash[..content_hash.len().min(16)];
    format!("{short}:{}:{start_frame}-{end_frame}", kind.letter())
}

#[derive(Debug, Clone, Default)]
pub struct FileFilter {
    pub library: Option<String>,
    /// Empty means every state.
    pub states: Vec<FileState>,
    /// Only rows with an id above this, for paging in id order.
    pub after_id: Option<i64>,
    pub limit: Option<usize>,
}

impl FileFilter {
    pub fn playable() -> Self {
        FileFilter {
            states: vec![FileState::Hashed, FileState::Analyzed, FileState::Embedded],
            ..FileFilter::default()
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RegionFilter {
    pub library: Option<String>,
    pub file_id: Option<i64>,
    /// Empty means every kind.
    pub kinds: Vec<RegionKind>,
    pub include_stale: bool,
    pub after_id: Option<i64>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchMode {
    /// Every term must match.
    All,
    /// Any term may match; more matches rank higher.
    Any,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TextHit {
    /// BM25 relevance, higher is better.
    pub score: f64,
    pub file: FileRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneReport {
    pub pruned_libraries: Vec<String>,
    pub files_removed: u64,
    pub regions_removed: u64,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JobRecord {
    pub id: i64,
    pub kind: String,
    pub library_id: Option<String>,
    pub state: String,
    pub total: u64,
    pub done: u64,
    pub failed: u64,
    pub skipped: u64,
    pub started_at: i64,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
}

/// Build an FTS5 query from free text. Terms are quoted, so nothing in the
/// text can act as query syntax. Returns `None` when no term is left.
pub fn fts_query(text: &str, mode: MatchMode) -> Option<String> {
    let terms: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .take(32)
        .map(|t| format!("\"{}\"", t.to_lowercase()))
        .collect();
    if terms.is_empty() {
        return None;
    }
    Some(terms.join(match mode {
        MatchMode::All => " ",
        MatchMode::Any => " OR ",
    }))
}

/// `meta` key of the coverage stored when a job finishes.
const COVERAGE_KEY: &str = "coverage";

/// Size and modification time of the catalog file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: std::time::SystemTime,
}

/// The stamp of a settled catalog: no write-ahead log holds rows and the
/// file last changed at least a second ago, so a writer that starts now
/// cannot change the file without changing the stamp.
fn settled_stamp(path: &Path) -> Option<FileStamp> {
    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    if std::fs::metadata(wal).map(|m| m.len() > 0).unwrap_or(false) {
        return None;
    }
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta.modified().ok()?;
    let age = std::time::SystemTime::now().duration_since(modified).ok()?;
    if age < std::time::Duration::from_secs(1) {
        return None;
    }
    Some(FileStamp { len: meta.len(), modified })
}

/// SQLite URI that opens `path` as an immutable file.
fn immutable_uri(path: &Path) -> Option<String> {
    let text = path.to_str()?;
    let mut uri = String::with_capacity(text.len() + 24);
    uri.push_str("file:");
    for ch in text.chars() {
        match ch {
            '%' => uri.push_str("%25"),
            '?' => uri.push_str("%3f"),
            '#' => uri.push_str("%23"),
            other => uri.push(other),
        }
    }
    uri.push_str("?immutable=1");
    Some(uri)
}

pub struct Catalog {
    conn: Connection,
    path: Option<PathBuf>,
    /// Stamp of the file when it was opened without locks.
    settled: Option<FileStamp>,
}

impl Catalog {
    /// Open for writing, creating the file and schema when needed.
    pub fn open(path: &Path, journal: JournalMode) -> Result<Catalog> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(15))?;
        let got: String =
            conn.query_row(&format!("PRAGMA journal_mode = {}", journal.pragma()), [], |r| r.get(0))?;
        if !got.eq_ignore_ascii_case(journal.pragma()) {
            return Err(CatalogError::JournalUnavailable {
                wanted: journal.pragma().to_string(),
                got,
            });
        }
        let sync = if journal == JournalMode::Wal { "NORMAL" } else { "FULL" };
        conn.execute_batch(&format!("PRAGMA synchronous = {sync}; PRAGMA foreign_keys = ON;"))?;
        let catalog = Catalog { conn, path: Some(path.to_path_buf()), settled: None };
        catalog.migrate()?;
        Ok(catalog)
    }

    /// Open an existing catalog for reading. Nothing is created or changed.
    pub fn open_existing(path: &Path) -> Result<Catalog> {
        if !path.is_file() {
            return Err(CatalogError::Unavailable("the catalog has not been created yet".into()));
        }
        // Read-write flags let SQLite attach to a WAL database; `query_only`
        // then guarantees this connection never writes.
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA query_only = ON; PRAGMA foreign_keys = ON;")?;
        Self::reader(conn, path, None)
    }

    /// Open an existing catalog for one short read, such as a single query.
    ///
    /// A catalog is settled when no write-ahead log holds rows and the
    /// database file has not changed for a second. A settled catalog is
    /// complete in its one file, so it is opened without locks and without
    /// the `-wal` and `-shm` files that a normal open creates and removes,
    /// which on the removable data volume costs several milliseconds and
    /// sometimes tens. A catalog that is not settled is opened like
    /// [`Catalog::open_existing`].
    ///
    /// The caller finishes its read and then asks [`Catalog::read_is_valid`].
    /// Do not keep this connection for longer than one read: it never sees
    /// later writes.
    pub fn open_settled(path: &Path) -> Result<Catalog> {
        if let (Some(stamp), Some(uri)) = (settled_stamp(path), immutable_uri(path)) {
            let conn = Connection::open_with_flags(
                uri,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            conn.execute_batch("PRAGMA query_only = ON;")?;
            return Self::reader(conn, path, Some(stamp));
        }
        Self::open_existing(path)
    }

    fn reader(conn: Connection, path: &Path, settled: Option<FileStamp>) -> Result<Catalog> {
        let found: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if found > SCHEMA_VERSION {
            return Err(CatalogError::SchemaTooNew { found, supported: SCHEMA_VERSION });
        }
        Ok(Catalog { conn, path: Some(path.to_path_buf()), settled })
    }

    /// False when a writer changed the catalog file while a connection from
    /// [`Catalog::open_settled`] was reading it without locks. Everything
    /// read through this connection must then be discarded and read again
    /// through [`Catalog::open_existing`]. Always true for other connections.
    pub fn read_is_valid(&self) -> bool {
        match (&self.settled, &self.path) {
            (Some(stamp), Some(path)) => settled_stamp(path).as_ref() == Some(stamp),
            _ => true,
        }
    }

    pub fn open_in_memory() -> Result<Catalog> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        let catalog = Catalog { conn, path: None, settled: None };
        catalog.migrate()?;
        Ok(catalog)
    }

    fn migrate(&self) -> Result<()> {
        let found: i64 = self.conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if found > SCHEMA_VERSION {
            return Err(CatalogError::SchemaTooNew { found, supported: SCHEMA_VERSION });
        }
        self.conn.execute_batch(SCHEMA_SQL)?;
        if found != SCHEMA_VERSION {
            self.conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
        }
        Ok(())
    }

    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// `wal`, `delete` or `memory`, as SQLite reports it.
    pub fn journal_mode(&self) -> Result<String> {
        Ok(self.conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?)
    }

    pub fn integrity_ok(&self) -> Result<bool> {
        let r: String = self.conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        Ok(r == "ok")
    }

    // ---- meta -----------------------------------------------------------

    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    // ---- coverage -------------------------------------------------------

    /// Playable against listed, per library and in total. This is the value
    /// stored when the last job finished; it is recounted from the rows only
    /// when a job is running or stopped early.
    pub fn coverage(&self) -> Result<Coverage> {
        if let Some(stored) = self.meta_get(COVERAGE_KEY)? {
            if let Ok(coverage) = serde_json::from_str(&stored) {
                return Ok(coverage);
            }
        }
        self.count_coverage()
    }

    /// Count coverage from the rows. This reads every entry and region.
    pub fn count_coverage(&self) -> Result<Coverage> {
        let mut stmt = self.conn.prepare(
            "SELECT l.id,
                    COALESCE(SUM(f.state IN ('hashed','analyzed','embedded')), 0),
                    COUNT(f.id),
                    COALESCE(SUM(f.state = 'listed'), 0),
                    COALESCE(SUM(f.state = 'failed'), 0),
                    COALESCE(SUM(f.state = 'missing'), 0),
                    COALESCE(SUM(f.state IN ('analyzed','embedded')), 0),
                    COALESCE(SUM(f.state = 'embedded'), 0)
             FROM libraries l LEFT JOIN files f ON f.library_id = l.id
             GROUP BY l.id ORDER BY l.id",
        )?;
        let mut libs: Vec<LibraryCoverage> = stmt
            .query_map([], |r| {
                Ok(LibraryCoverage {
                    library: r.get(0)?,
                    playable: r.get::<_, i64>(1)? as u64,
                    listed: r.get::<_, i64>(2)? as u64,
                    listed_only: r.get::<_, i64>(3)? as u64,
                    failed: r.get::<_, i64>(4)? as u64,
                    missing: r.get::<_, i64>(5)? as u64,
                    analyzed: r.get::<_, i64>(6)? as u64,
                    embedded: r.get::<_, i64>(7)? as u64,
                    regions: 0,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut stmt = self.conn.prepare(
            "SELECT f.library_id, COUNT(*) FROM regions r JOIN files f ON f.id = r.file_id \
             WHERE r.stale = 0 GROUP BY f.library_id",
        )?;
        let counts: Vec<(String, i64)> =
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<rusqlite::Result<_>>()?;
        for (lib, n) in counts {
            if let Some(l) = libs.iter_mut().find(|l| l.library == lib) {
                l.regions = n as u64;
            }
        }
        Ok(Coverage::from_libraries(libs))
    }

    // ---- files ----------------------------------------------------------

    pub fn file(&self, id: i64) -> Result<Option<FileRecord>> {
        Ok(self
            .conn
            .query_row(&format!("SELECT {FILE_COLS} FROM files WHERE id = ?1"), [id], file_from_row)
            .optional()?)
    }

    /// Every entry whose bytes hash to `content_hash`.
    pub fn files_by_hash(&self, content_hash: &str) -> Result<Vec<FileRecord>> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT {FILE_COLS} FROM files WHERE content_hash = ?1 ORDER BY id"))?;
        let rows = stmt.query_map([content_hash], file_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn file_by_path(&self, library_id: &str, rel_path: &str) -> Result<Option<FileRecord>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {FILE_COLS} FROM files WHERE library_id = ?1 AND rel_path = ?2"),
                params![library_id, rel_path],
                file_from_row,
            )
            .optional()?)
    }

    /// Call `f` for each matching entry in id order.
    pub fn for_each_file(
        &self,
        filter: &FileFilter,
        mut f: impl FnMut(FileRecord) -> Result<()>,
    ) -> Result<()> {
        let mut sql = format!("SELECT {FILE_COLS} FROM files WHERE id > ?1");
        let mut args: Vec<rusqlite::types::Value> = vec![filter.after_id.unwrap_or(0).into()];
        if let Some(lib) = &filter.library {
            args.push(lib.clone().into());
            sql.push_str(&format!(" AND library_id = ?{}", args.len()));
        }
        if !filter.states.is_empty() {
            let list: Vec<String> =
                filter.states.iter().map(|s| format!("'{}'", s.as_str())).collect();
            sql.push_str(&format!(" AND state IN ({})", list.join(",")));
        }
        sql.push_str(" ORDER BY id");
        if let Some(limit) = filter.limit {
            sql.push_str(&format!(" LIMIT {limit}"));
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(args))?;
        while let Some(row) = rows.next()? {
            f(file_from_row(row)?)?;
        }
        Ok(())
    }

    pub fn files(&self, filter: &FileFilter) -> Result<Vec<FileRecord>> {
        let mut out = Vec::new();
        self.for_each_file(filter, |r| {
            out.push(r);
            Ok(())
        })?;
        Ok(out)
    }

    /// Every distinct value per field with its sources, best source first.
    /// Repeated text from several sources is folded into one value.
    pub fn file_fields(&self, file_id: i64) -> Result<Vec<FieldValue>> {
        let mut stmt = self.conn.prepare(
            "SELECT field, value, source FROM file_fields WHERE file_id = ?1 \
             ORDER BY field, priority, value",
        )?;
        let rows: Vec<(String, String, String)> = stmt
            .query_map([file_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut out: Vec<FieldValue> = Vec::new();
        for (field, value, source) in rows {
            let key = sl_core::text::dedupe_key(&value);
            match out
                .iter_mut()
                .find(|v| v.field == field && sl_core::text::dedupe_key(&v.value) == key)
            {
                Some(existing) => {
                    if !existing.sources.contains(&source) {
                        existing.sources.push(source);
                    }
                }
                None => out.push(FieldValue { field, value, sources: vec![source] }),
            }
        }
        Ok(out)
    }

    /// Absolute path of an entry's file, when its library is configured and
    /// the entry has a file.
    pub fn resolve_path(&self, config: &Config, file: &FileRecord) -> Option<PathBuf> {
        let lib = config.library(&file.library_id)?;
        file.rel_path.as_ref().map(|rel| lib.root.join(rel))
    }

    /// Re-hash a file and compare it with the catalog (used before export).
    /// `Ok(true)` when the bytes still match.
    pub fn verify_file_hash(&self, config: &Config, file_id: i64) -> Result<bool> {
        let file = self
            .file(file_id)?
            .ok_or_else(|| CatalogError::Other(format!("no file {file_id}")))?;
        let path = self
            .resolve_path(config, &file)
            .ok_or_else(|| CatalogError::Unavailable("the entry has no file on disk".into()))?;
        let hash = scan::hash_file(&path)?;
        Ok(file.content_hash.as_deref() == Some(hash.as_str()))
    }

    /// Mark an analysed file as embedded (called by the vector unit).
    pub fn mark_embedded(&self, file_id: i64) -> Result<bool> {
        let n = self.conn.execute(
            "UPDATE files SET state = 'embedded', updated_at = ?2 WHERE id = ?1 AND state = 'analyzed'",
            params![file_id, sl_core::now_unix()],
        )?;
        Ok(n > 0)
    }

    // ---- lexical search -------------------------------------------------

    /// BM25 search over every entry, playable or listed only.
    pub fn search_text(
        &self,
        text: &str,
        mode: MatchMode,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<TextHit>> {
        let Some(query) = fts_query(text, mode) else {
            return Ok(Vec::new());
        };
        let mut stmt = self.conn.prepare_cached(
            "SELECT rowid, bm25(entries_fts, 4.0, 6.0, 2.0, 3.0, 3.0, 3.0, 2.0, 1.0, 0.5) AS score \
             FROM entries_fts WHERE entries_fts MATCH ?1 ORDER BY score, rowid LIMIT ?2 OFFSET ?3",
        )?;
        let ids: Vec<(i64, f64)> = stmt
            .query_map(params![query, limit as i64, offset as i64], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut out = Vec::with_capacity(ids.len());
        for (id, score) in ids {
            if let Some(file) = self.file(id)? {
                out.push(TextHit { score: -score, file });
            }
        }
        Ok(out)
    }

    /// Number of entries matching the text, without ranking.
    pub fn count_text(&self, text: &str, mode: MatchMode) -> Result<u64> {
        let Some(query) = fts_query(text, mode) else {
            return Ok(0);
        };
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM entries_fts WHERE entries_fts MATCH ?1",
            [query],
            |r| r.get(0),
        )?;
        Ok(n as u64)
    }

    // ---- regions --------------------------------------------------------

    fn region_where(filter: &RegionFilter, args: &mut Vec<rusqlite::types::Value>) -> String {
        let mut sql = String::from(" WHERE r.id > ?1");
        args.push(filter.after_id.unwrap_or(0).into());
        if !filter.include_stale {
            sql.push_str(" AND r.stale = 0");
        }
        if let Some(file_id) = filter.file_id {
            args.push(file_id.into());
            sql.push_str(&format!(" AND r.file_id = ?{}", args.len()));
        }
        if let Some(lib) = &filter.library {
            args.push(lib.clone().into());
            sql.push_str(&format!(
                " AND r.file_id IN (SELECT id FROM files WHERE library_id = ?{})",
                args.len()
            ));
        }
        if !filter.kinds.is_empty() {
            let list: Vec<String> = filter.kinds.iter().map(|k| format!("'{}'", k.as_str())).collect();
            sql.push_str(&format!(" AND r.kind IN ({})", list.join(",")));
        }
        sql
    }

    /// Call `f` for each matching region in id order.
    pub fn for_each_region(
        &self,
        filter: &RegionFilter,
        mut f: impl FnMut(RegionRecord) -> Result<()>,
    ) -> Result<()> {
        let mut args = Vec::new();
        let mut sql = format!("SELECT {REGION_COLS} FROM regions r");
        sql.push_str(&Self::region_where(filter, &mut args));
        sql.push_str(" ORDER BY r.id");
        if let Some(limit) = filter.limit {
            sql.push_str(&format!(" LIMIT {limit}"));
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(args))?;
        while let Some(row) = rows.next()? {
            f(region_from_row(row)?)?;
        }
        Ok(())
    }

    pub fn regions(&self, filter: &RegionFilter) -> Result<Vec<RegionRecord>> {
        let mut out = Vec::new();
        self.for_each_region(filter, |r| {
            out.push(r);
            Ok(())
        })?;
        Ok(out)
    }

    pub fn region_count(&self, filter: &RegionFilter) -> Result<u64> {
        let mut args = Vec::new();
        let sql = format!("SELECT COUNT(*) FROM regions r{}", Self::region_where(filter, &mut args));
        let n: i64 = self.conn.query_row(&sql, rusqlite::params_from_iter(args), |r| r.get(0))?;
        Ok(n as u64)
    }

    pub fn region(&self, id: i64) -> Result<Option<RegionRecord>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {REGION_COLS} FROM regions r WHERE r.id = ?1"),
                [id],
                region_from_row,
            )
            .optional()?)
    }

    pub fn region_by_key(&self, key: &str) -> Result<Option<RegionRecord>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {REGION_COLS} FROM regions r WHERE r.key = ?1"),
                [key],
                region_from_row,
            )
            .optional()?)
    }

    /// Regions of every kind in one file, in timeline order.
    pub fn regions_for_file(&self, file_id: i64) -> Result<Vec<RegionRecord>> {
        let mut out = self.regions(&RegionFilter { file_id: Some(file_id), ..RegionFilter::default() })?;
        out.sort_by_key(|r| (r.start_frame, r.end_frame));
        Ok(out)
    }

    // ---- per-file analysis ----------------------------------------------

    /// The stored band energy grid of a file.
    pub fn file_grid(&self, file_id: i64) -> Result<Option<Grid>> {
        let row: Option<(i64, Vec<u8>)> = self
            .conn
            .query_row(
                "SELECT grid_hop_frames, grid FROM file_analysis WHERE file_id = ?1",
                [file_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.map(|(hop, bytes)| Grid::from_bytes(hop as u32, &bytes)))
    }

    /// Stored waveform peaks, finest zoom level first.
    pub fn file_peaks(&self, file_id: i64) -> Result<Vec<PeakLevel>> {
        let mut stmt = self.conn.prepare(
            "SELECT frames_per_bin, channels, data FROM file_peaks WHERE file_id = ?1 ORDER BY level",
        )?;
        let rows = stmt.query_map([file_id], |r| {
            let fpb: i64 = r.get(0)?;
            let ch: i64 = r.get(1)?;
            let data: Vec<u8> = r.get(2)?;
            Ok(PeakLevel::from_bytes(fpb as u32, ch as u16, &data))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- jobs -----------------------------------------------------------

    /// Start a job. Earlier jobs of the same kind and library that never
    /// finished are marked interrupted first.
    pub fn job_start(&self, kind: &str, library: Option<&str>, total: u64) -> Result<i64> {
        let now = sl_core::now_unix();
        // A job changes entries and regions, so the stored coverage is void
        // until the job finishes.
        self.conn.execute("DELETE FROM meta WHERE key = ?1", [COVERAGE_KEY])?;
        self.conn.execute(
            "UPDATE jobs SET state = 'interrupted', finished_at = ?3 \
             WHERE state = 'running' AND kind = ?1 AND library_id IS ?2",
            params![kind, library, now],
        )?;
        self.conn.execute(
            "INSERT INTO jobs(kind, library_id, state, total, started_at, updated_at) \
             VALUES (?1, ?2, 'running', ?3, ?4, ?4)",
            params![kind, library, total as i64, now],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn job_progress(&self, id: i64, total: u64, done: u64, failed: u64, skipped: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE jobs SET total = ?2, done = ?3, failed = ?4, skipped = ?5, updated_at = ?6 WHERE id = ?1",
            params![id, total as i64, done as i64, failed as i64, skipped as i64, sl_core::now_unix()],
        )?;
        Ok(())
    }

    pub fn job_finish(&self, id: i64, state: &str, detail: Option<&str>) -> Result<()> {
        let now = sl_core::now_unix();
        self.conn.execute(
            "UPDATE jobs SET state = ?2, detail = ?3, finished_at = ?4, updated_at = ?4 WHERE id = ?1",
            params![id, state, detail, now],
        )?;
        let coverage = self.count_coverage()?;
        self.meta_set(COVERAGE_KEY, &serde_json::to_string(&coverage).unwrap_or_default())?;
        Ok(())
    }

    /// Most recent jobs first.
    pub fn jobs(&self, limit: usize) -> Result<Vec<JobRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, kind, library_id, state, total, done, failed, skipped, started_at, \
             updated_at, finished_at FROM jobs ORDER BY id DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |r| {
            Ok(JobRecord {
                id: r.get(0)?,
                kind: r.get(1)?,
                library_id: r.get(2)?,
                state: r.get(3)?,
                total: r.get::<_, i64>(4)? as u64,
                done: r.get::<_, i64>(5)? as u64,
                failed: r.get::<_, i64>(6)? as u64,
                skipped: r.get::<_, i64>(7)? as u64,
                started_at: r.get(8)?,
                updated_at: r.get(9)?,
                finished_at: r.get(10)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Files waiting for analysis at the current analysis version.
    pub fn pending_analysis(&self, library: Option<&str>) -> Result<u64> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM files WHERE (?1 IS NULL OR library_id = ?1) AND \
             (state = 'hashed' OR (state IN ('analyzed','embedded') AND \
              COALESCE(analysis_version, -1) != ?2))",
            params![library, sl_dsp::ANALYSIS_VERSION],
            |r| r.get(0),
        )?;
        Ok(n as u64)
    }

    // ---- maintenance ----------------------------------------------------

    /// Remove all catalog state for libraries present in `libraries` or `files`
    /// that are not listed in `configured_ids`.
    ///
    /// When `dry_run` is true, reports exact counts without modifying SQLite.
    /// Otherwise executes all deletes atomically inside a `BEGIN IMMEDIATE`
    /// transaction with `PRAGMA foreign_keys = ON` and invalidates cached
    /// coverage so subsequent reads recompute fresh.
    pub fn prune_unconfigured_libraries(
        &mut self,
        configured_ids: &[&str],
        dry_run: bool,
    ) -> Result<PruneReport> {
        let configured: HashSet<&str> = configured_ids.iter().copied().collect();

        let unconfigured_in = |conn: &Connection| -> Result<Vec<String>> {
            let mut stmt = conn.prepare(
                "SELECT id FROM libraries UNION SELECT DISTINCT library_id FROM files ORDER BY 1",
            )?;
            let ids: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<_>>()?;
            Ok(ids.into_iter().filter(|id| !configured.contains(id.as_str())).collect())
        };

        if dry_run {
            let pruned_libraries = unconfigured_in(&self.conn)?;
            let mut files_removed = 0u64;
            let mut regions_removed = 0u64;
            for lib_id in &pruned_libraries {
                let files: i64 = self.conn.query_row(
                    "SELECT COUNT(*) FROM files WHERE library_id = ?1",
                    [lib_id],
                    |r| r.get(0),
                )?;
                let regions: i64 = self.conn.query_row(
                    "SELECT COUNT(*) FROM regions WHERE file_id IN (SELECT id FROM files WHERE library_id = ?1)",
                    [lib_id],
                    |r| r.get(0),
                )?;
                files_removed += files as u64;
                regions_removed += regions as u64;
            }
            return Ok(PruneReport {
                pruned_libraries,
                files_removed,
                regions_removed,
                dry_run: true,
            });
        }

        // PRAGMA foreign_keys must be set outside any active transaction in SQLite.
        self.conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pruned_libraries = unconfigured_in(&tx)?;
        if pruned_libraries.is_empty() {
            tx.commit()?;
            return Ok(PruneReport {
                pruned_libraries,
                files_removed: 0,
                regions_removed: 0,
                dry_run: false,
            });
        }

        let mut files_removed = 0u64;
        let mut regions_removed = 0u64;
        for lib_id in &pruned_libraries {
            let regions: i64 = tx.query_row(
                "SELECT COUNT(*) FROM regions WHERE file_id IN (SELECT id FROM files WHERE library_id = ?1)",
                [lib_id],
                |r| r.get(0),
            )?;
            regions_removed += regions as u64;

            tx.execute(
                "DELETE FROM entries_fts WHERE rowid IN (SELECT id FROM files WHERE library_id = ?1)",
                [lib_id],
            )?;
            let files = tx.execute("DELETE FROM files WHERE library_id = ?1", [lib_id])?;
            files_removed += files as u64;

            tx.execute("DELETE FROM sheet_rows WHERE library_id = ?1", [lib_id])?;
            tx.execute("DELETE FROM jobs WHERE library_id = ?1", [lib_id])?;
            tx.execute("DELETE FROM libraries WHERE id = ?1", [lib_id])?;
            tx.execute(
                "DELETE FROM meta WHERE key = ?1",
                [format!("vector_checkpoint:{lib_id}")],
            )?;
        }
        tx.execute("DELETE FROM meta WHERE key = ?1", [COVERAGE_KEY])?;
        tx.commit()?;

        Ok(PruneReport {
            pruned_libraries,
            files_removed,
            regions_removed,
            dry_run: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts_query_quotes_every_term() {
        assert_eq!(fts_query("calm sea-laps", MatchMode::All).unwrap(), "\"calm\" \"sea\" \"laps\"");
        assert_eq!(fts_query("a b", MatchMode::Any).unwrap(), "\"a\" OR \"b\"");
        assert_eq!(fts_query("\"; DROP TABLE files; --", MatchMode::All).unwrap(), "\"drop\" \"table\" \"files\"");
        assert_eq!(fts_query("  !!! ", MatchMode::All), None);
    }

    #[test]
    fn region_key_is_content_derived() {
        let hash = "0123456789abcdef0123456789abcdef";
        assert_eq!(region_key(hash, RegionKind::Window, 0, 960_000), "0123456789abcdef:w:0-960000");
    }

    #[test]
    fn in_memory_catalog_has_fts5_and_empty_coverage() {
        let c = Catalog::open_in_memory().unwrap();
        assert_eq!(c.coverage().unwrap().listed, 0);
        assert!(c.search_text("anything", MatchMode::All, 5, 0).unwrap().is_empty());
        assert!(c.integrity_ok().unwrap());
    }
}
