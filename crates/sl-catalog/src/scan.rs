//! Library scan (U2): walk a read-only library folder, hash each WAV with
//! BLAKE3, read its embedded text, import the publisher spreadsheet and keep
//! the lexical index current.
//!
//! The scan checkpoints in small batches, so an interrupted run resumes: files
//! whose size and modification time still match the catalog are not read again.
//! Deletions are reconciled only after a complete walk of a mounted root.

use crate::riff::{filename_hints, read_riff, FieldCandidate, RiffInfo, Source};
use crate::sheet::{read_sheet, sheet_candidates};
use crate::{Catalog, CatalogError, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use sl_core::config::StoreState;
use sl_core::text::dedupe_key;
use sl_core::{now_unix, LibraryConfig};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;

/// Most failures listed in a report. The count is always exact.
pub const MAX_REPORTED_FAILURES: usize = 50;

const AUDIO_EXTENSIONS: [&str; 12] =
    ["aif", "aiff", "flac", "mp3", "ogg", "opus", "m4a", "aac", "caf", "w64", "rf64", "bwf"];

#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// Re-hash every file even when size and modification time are unchanged.
    pub verify: bool,
    pub threads: usize,
    /// Files per committed batch.
    pub batch_size: usize,
}

impl Default for ScanOptions {
    fn default() -> Self {
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8);
        ScanOptions { verify: false, threads, batch_size: 32 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub total: u64,
    pub done: u64,
    pub failed: u64,
    pub skipped: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Continue,
    /// Stop at once, as a killed process would: the open batch is not committed.
    Stop,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Failure {
    /// Path relative to the library root.
    pub rel_path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct SheetReport {
    pub configured: bool,
    /// True when the sheet was read during this scan.
    pub imported: bool,
    pub rows: u64,
    pub matched: u64,
    pub listed_only: u64,
    pub ambiguous: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ScanReport {
    pub library: String,
    pub job_id: i64,
    /// WAV files found on disk.
    pub files_found: u64,
    /// Files read and hashed in this run.
    pub hashed: u64,
    /// Files skipped because size and modification time were unchanged.
    pub unchanged: u64,
    pub new_files: u64,
    pub moved: u64,
    pub changed: u64,
    pub restored: u64,
    pub failed: u64,
    /// Catalogued files no longer on disk.
    pub missing: u64,
    pub appledouble_skipped: u64,
    /// Audio in formats that are not indexed yet, by extension.
    pub unsupported: BTreeMap<String, u64>,
    pub sheet: SheetReport,
    pub failures: Vec<Failure>,
    pub failures_truncated: bool,
}

struct DiskFile {
    rel_path: String,
    abs_path: PathBuf,
    filename: String,
    size: u64,
    mtime_ns: i64,
}

struct Scanned {
    index: usize,
    hash: Option<String>,
    riff: std::result::Result<RiffInfo, String>,
}

/// BLAKE3 of a file's bytes, read in bounded blocks.
pub fn hash_file(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn mtime_ns(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

struct Walk {
    files: Vec<DiskFile>,
    appledouble: u64,
    unsupported: BTreeMap<String, u64>,
}

fn walk(root: &Path) -> std::io::Result<Walk> {
    let mut out = Walk { files: Vec::new(), appledouble: 0, unsupported: BTreeMap::new() };
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            // The root must be readable; a broken sub-folder is skipped.
            Err(e) if dir == root => return Err(e),
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("._") {
                out.appledouble += 1;
                continue;
            }
            if name.starts_with('.') {
                continue;
            }
            let Ok(ty) = entry.file_type() else { continue };
            if ty.is_symlink() {
                continue;
            }
            let path = entry.path();
            if ty.is_dir() {
                stack.push(path);
                continue;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default();
            if ext == "wav" || ext == "wave" {
                let Ok(meta) = entry.metadata() else { continue };
                let Ok(rel) = path.strip_prefix(root) else { continue };
                let rel_path = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.files.push(DiskFile {
                    rel_path,
                    abs_path: path,
                    filename: name,
                    size: meta.len(),
                    mtime_ns: mtime_ns(&meta),
                });
            } else if AUDIO_EXTENSIONS.contains(&ext.as_str()) {
                *out.unsupported.entry(ext).or_insert(0) += 1;
            }
        }
    }
    out.files.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    Ok(out)
}

fn scan_one(index: usize, file: &DiskFile) -> Scanned {
    let riff = read_riff(&file.abs_path).map_err(|e| e.to_string());
    let hash = hash_file(&file.abs_path).ok();
    let riff = match (&hash, riff) {
        (None, Ok(_)) => Err("io: file could not be read".to_string()),
        (_, r) => r,
    };
    Scanned { index, hash, riff }
}

// ---- field storage --------------------------------------------------------

fn insert_fields(conn: &Connection, file_id: i64, fields: &[FieldCandidate]) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT OR IGNORE INTO file_fields(file_id, field, source, priority, value) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    for f in fields {
        stmt.execute(params![file_id, f.field, f.source.as_str(), f.source.priority(), f.value])?;
    }
    Ok(())
}

/// Replace the values read from the file itself, its name and its folder.
fn set_embedded_fields(
    conn: &Connection,
    file_id: i64,
    filename: &str,
    rel_path: Option<&str>,
    embedded: &[FieldCandidate],
) -> Result<()> {
    let sources: Vec<String> =
        Source::EMBEDDED.iter().map(|s| format!("'{}'", s.as_str())).collect();
    conn.execute(
        &format!("DELETE FROM file_fields WHERE file_id = ?1 AND source IN ({})", sources.join(",")),
        [file_id],
    )?;
    insert_fields(conn, file_id, embedded)?;
    insert_fields(conn, file_id, &filename_hints(filename))?;
    if let Some(folder) = rel_path.and_then(|r| r.rsplit_once('/')).map(|(dir, _)| dir) {
        if let Some(c) = FieldCandidate::new("folder", Source::Folder, &folder.replace('/', " / ")) {
            insert_fields(conn, file_id, &[c])?;
        }
    }
    Ok(())
}

fn set_sheet_fields(conn: &Connection, file_id: i64, sheet_fields_json: Option<&str>) -> Result<()> {
    conn.execute("DELETE FROM file_fields WHERE file_id = ?1 AND source = 'sheet'", [file_id])?;
    if let Some(json) = sheet_fields_json {
        let map: BTreeMap<String, String> = serde_json::from_str(json).unwrap_or_default();
        insert_fields(conn, file_id, &sheet_candidates(&map))?;
    }
    Ok(())
}

/// Recompute the preferred value per field and the entry's lexical index row.
pub(crate) fn refresh_resolved(conn: &Connection, file_id: i64) -> Result<()> {
    let filename: String =
        conn.query_row("SELECT filename FROM files WHERE id = ?1", [file_id], |r| r.get(0))?;
    let mut stmt = conn.prepare_cached(
        "SELECT field, value FROM file_fields WHERE file_id = ?1 ORDER BY priority, field, value",
    )?;
    let rows: Vec<(String, String)> = stmt
        .query_map([file_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;

    const RESOLVED: [&str; 6] = ["cat_id", "category", "sub_category", "fx_name", "keywords", "description"];
    let mut best: HashMap<&str, &str> = HashMap::new();
    // Distinct values per index column; text seen once is not indexed again.
    let mut seen: HashSet<String> = HashSet::new();
    let mut columns: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (field, value) in &rows {
        let column = match field.as_str() {
            f if RESOLVED.contains(&f) => {
                let f = RESOLVED.iter().find(|r| **r == f).copied().unwrap_or("other");
                best.entry(f).or_insert(value.as_str());
                f
            }
            "folder" => "folder",
            _ => "other",
        };
        if seen.insert(dedupe_key(value)) {
            columns.entry(column).or_default().push(value.as_str());
        }
    }
    conn.execute(
        "UPDATE files SET cat_id = ?2, category = ?3, sub_category = ?4, fx_name = ?5, \
         keywords = ?6, description = ?7 WHERE id = ?1",
        params![
            file_id,
            best.get("cat_id"),
            best.get("category"),
            best.get("sub_category"),
            best.get("fx_name"),
            best.get("keywords"),
            best.get("description"),
        ],
    )?;
    let col = |name: &str| columns.get(name).map(|v| v.join("\n")).unwrap_or_default();
    conn.execute("DELETE FROM entries_fts WHERE rowid = ?1", [file_id])?;
    conn.execute(
        "INSERT INTO entries_fts(rowid, filename, fx_name, category, sub_category, cat_id, \
         keywords, description, folder, other) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            file_id,
            filename,
            col("fx_name"),
            col("category"),
            col("sub_category"),
            col("cat_id"),
            col("keywords"),
            col("description"),
            col("folder"),
            col("other"),
        ],
    )?;
    Ok(())
}

fn log_event(conn: &Connection, file_id: i64, kind: &str, detail: serde_json::Value) -> Result<()> {
    conn.execute(
        "INSERT INTO file_events(file_id, kind, detail, at) VALUES (?1, ?2, ?3, ?4)",
        params![file_id, kind, detail.to_string(), now_unix()],
    )?;
    Ok(())
}

// ---- spreadsheet ----------------------------------------------------------

/// Import the sheet when its bytes changed. Returns whether rows were replaced.
fn import_sheet(conn: &Connection, lib: &LibraryConfig, report: &mut SheetReport) -> Result<bool> {
    let Some(path) = lib.sheet_path() else {
        return Ok(false);
    };
    report.configured = true;
    let hash = match hash_file(&path) {
        Ok(h) => h,
        Err(e) => {
            report.error = Some(format!("spreadsheet could not be read: {}", e.kind()));
            return Ok(false);
        }
    };
    let known: Option<String> = conn
        .query_row("SELECT sheet_hash FROM libraries WHERE id = ?1", [&lib.id], |r| r.get(0))
        .optional()?
        .flatten();
    if known.as_deref() == Some(hash.as_str()) {
        return Ok(false);
    }
    let sheet = match read_sheet(&path) {
        Ok(s) => s,
        Err(e) => {
            report.error = Some(e.to_string());
            return Ok(false);
        }
    };
    {
        let mut upsert = conn.prepare_cached(
            "INSERT INTO sheet_rows(library_id, row_index, filename, fields, match_state) \
             VALUES (?1, ?2, ?3, ?4, 'unmatched') \
             ON CONFLICT(library_id, row_index) DO UPDATE SET \
               filename = excluded.filename, fields = excluded.fields, match_state = 'unmatched'",
        )?;
        for row in &sheet.rows {
            let fields = serde_json::to_string(&row.fields).unwrap_or_else(|_| "{}".into());
            upsert.execute(params![lib.id, row.row_index as i64, row.filename, fields])?;
        }
    }
    conn.execute(
        "DELETE FROM sheet_rows WHERE library_id = ?1 AND row_index >= ?2",
        params![lib.id, sheet.rows.len() as i64],
    )?;
    conn.execute(
        "UPDATE libraries SET sheet_hash = ?2, sheet_rows = ?3 WHERE id = ?1",
        params![lib.id, hash, sheet.rows.len() as i64],
    )?;
    report.imported = true;
    Ok(true)
}

/// Match spreadsheet rows to files by file name. A row links to a file only
/// when exactly one row and one file share the name. Rows with no file become
/// listed-only entries. Same-name files are never guessed between.
fn reconcile_sheet(conn: &Connection, library: &str, report: &mut SheetReport) -> Result<()> {
    let now = now_unix();
    // Drop listed-only entries and links whose spreadsheet row is gone.
    let orphans: Vec<i64> = {
        let mut stmt = conn.prepare(
            "SELECT id FROM files WHERE library_id = ?1 AND sheet_row_id IS NOT NULL \
             AND sheet_row_id NOT IN (SELECT id FROM sheet_rows WHERE library_id = ?1)",
        )?;
        let rows = stmt.query_map([library], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for id in orphans {
        unlink_or_drop(conn, id)?;
    }

    let rows: Vec<(i64, String, String, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, filename, fields, match_state FROM sheet_rows WHERE library_id = ?1 ORDER BY row_index",
        )?;
        let rows = stmt.query_map([library], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut by_name: HashMap<&str, usize> = HashMap::new();
    for (_, name, _, _) in &rows {
        *by_name.entry(name.as_str()).or_insert(0) += 1;
    }

    let mut on_disk = conn.prepare_cached(
        "SELECT id, sheet_row_id FROM files WHERE library_id = ?1 AND filename = ?2 AND state != 'listed'",
    )?;
    let mut listed_for_row = conn.prepare_cached(
        "SELECT id FROM files WHERE sheet_row_id = ?1 AND state = 'listed'",
    )?;
    let mut set_state =
        conn.prepare_cached("UPDATE sheet_rows SET match_state = ?2 WHERE id = ?1")?;

    for (row_id, filename, fields, old_state) in &rows {
        let present: Vec<(i64, Option<i64>)> = on_disk
            .query_map(params![library, filename], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let listed: Vec<i64> = listed_for_row
            .query_map([row_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let unique_row = by_name.get(filename.as_str()).copied().unwrap_or(0) == 1;

        let new_state = if present.is_empty() {
            // No file: keep exactly one listed-only entry for this row.
            if listed.is_empty() {
                conn.execute(
                    "INSERT INTO files(library_id, filename, state, sheet_row_id, created_at, updated_at) \
                     VALUES (?1, ?2, 'listed', ?3, ?4, ?4)",
                    params![library, filename, row_id, now],
                )?;
                let id = conn.last_insert_rowid();
                set_embedded_fields(conn, id, filename, None, &[])?;
                set_sheet_fields(conn, id, Some(fields))?;
                refresh_resolved(conn, id)?;
            } else if old_state != "listed_only" {
                let id = listed[0];
                conn.execute("UPDATE files SET filename = ?2, updated_at = ?3 WHERE id = ?1", params![id, filename, now])?;
                set_embedded_fields(conn, id, filename, None, &[])?;
                set_sheet_fields(conn, id, Some(fields))?;
                refresh_resolved(conn, id)?;
            }
            for extra in listed.iter().skip(1) {
                conn.execute("DELETE FROM entries_fts WHERE rowid = ?1", [extra])?;
                conn.execute("DELETE FROM files WHERE id = ?1", [extra])?;
            }
            "listed_only"
        } else if present.len() == 1 && unique_row {
            let (file_id, linked) = present[0];
            if linked != Some(*row_id) || old_state != "matched" {
                conn.execute(
                    "UPDATE files SET sheet_row_id = ?2, updated_at = ?3 WHERE id = ?1",
                    params![file_id, row_id, now],
                )?;
                set_sheet_fields(conn, file_id, Some(fields))?;
                refresh_resolved(conn, file_id)?;
            }
            for extra in &listed {
                conn.execute("DELETE FROM entries_fts WHERE rowid = ?1", [extra])?;
                conn.execute("DELETE FROM files WHERE id = ?1", [extra])?;
            }
            "matched"
        } else {
            // Several files or several rows share the name: link nothing.
            for (file_id, linked) in &present {
                if linked.is_some() {
                    conn.execute(
                        "UPDATE files SET sheet_row_id = NULL, updated_at = ?2 WHERE id = ?1",
                        params![file_id, now],
                    )?;
                    set_sheet_fields(conn, *file_id, None)?;
                    refresh_resolved(conn, *file_id)?;
                }
            }
            for extra in &listed {
                conn.execute("DELETE FROM entries_fts WHERE rowid = ?1", [extra])?;
                conn.execute("DELETE FROM files WHERE id = ?1", [extra])?;
            }
            "ambiguous"
        };
        if new_state != old_state {
            set_state.execute(params![row_id, new_state])?;
        }
        match new_state {
            "matched" => report.matched += 1,
            "listed_only" => report.listed_only += 1,
            _ => report.ambiguous += 1,
        }
    }
    report.rows = rows.len() as u64;
    Ok(())
}

/// A file entry lost its spreadsheet row: unlink it, or drop it when it was
/// listed only.
fn unlink_or_drop(conn: &Connection, file_id: i64) -> Result<()> {
    let state: String = conn.query_row("SELECT state FROM files WHERE id = ?1", [file_id], |r| r.get(0))?;
    if state == "listed" {
        conn.execute("DELETE FROM entries_fts WHERE rowid = ?1", [file_id])?;
        conn.execute("DELETE FROM files WHERE id = ?1", [file_id])?;
    } else {
        conn.execute("UPDATE files SET sheet_row_id = NULL WHERE id = ?1", [file_id])?;
        set_sheet_fields(conn, file_id, None)?;
        refresh_resolved(conn, file_id)?;
    }
    Ok(())
}

// ---- applying one scanned file --------------------------------------------

struct Known {
    id: i64,
    size: Option<i64>,
    mtime_ns: Option<i64>,
    state: String,
    hash: Option<String>,
}

enum Applied {
    New,
    Unchanged,
    Changed,
    Moved,
    Restored,
    Failed(String),
}

#[allow(clippy::too_many_arguments)]
fn apply_scanned(
    conn: &Connection,
    lib: &LibraryConfig,
    roots: &HashMap<String, PathBuf>,
    job_id: i64,
    file: &DiskFile,
    known: Option<&Known>,
    scanned: &Scanned,
) -> Result<Applied> {
    let now = now_unix();
    let hash = scanned.hash.as_deref();
    let failure = scanned.riff.as_ref().err().cloned();
    let riff = scanned.riff.as_ref().ok();

    // Decide which entry this file is.
    let mut outcome = Applied::New;
    let file_id = if let Some(k) = known {
        if k.state == "missing" {
            outcome = Applied::Restored;
        }
        if k.hash.is_some() && k.hash.as_deref() != hash {
            outcome = Applied::Changed;
        } else if !matches!(outcome, Applied::Restored) {
            outcome = Applied::Unchanged;
        }
        k.id
    } else {
        // Moved: the same bytes are catalogued at a path that no longer exists.
        let mut moved_from: Option<(i64, String)> = None;
        if let Some(hash) = hash {
            let mut stmt = conn.prepare_cached(
                "SELECT id, library_id, rel_path FROM files \
                 WHERE content_hash = ?1 AND rel_path IS NOT NULL ORDER BY id",
            )?;
            let candidates: Vec<(i64, String, String)> = stmt
                .query_map([hash], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;
            for (id, library, rel) in candidates {
                let gone = match roots.get(&library) {
                    Some(root) => !root.join(&rel).exists(),
                    None => false,
                };
                if gone {
                    moved_from = Some((id, rel));
                    break;
                }
            }
        }
        if let Some((id, from)) = moved_from {
            conn.execute(
                "UPDATE files SET library_id = ?2, rel_path = ?3, filename = ?4 WHERE id = ?1",
                params![id, lib.id, file.rel_path, file.filename],
            )?;
            log_event(conn, id, "moved", serde_json::json!({ "from": from, "to": file.rel_path }))?;
            outcome = Applied::Moved;
            id
        } else {
            // A listed-only entry with this name becomes the file's entry.
            let listed: Vec<i64> = {
                let mut stmt = conn.prepare_cached(
                    "SELECT id FROM files WHERE library_id = ?1 AND filename = ?2 AND state = 'listed'",
                )?;
                let rows = stmt.query_map(params![lib.id, file.filename], |r| r.get(0))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            let others: i64 = conn.query_row(
                "SELECT COUNT(*) FROM files WHERE library_id = ?1 AND filename = ?2 AND state != 'listed'",
                params![lib.id, file.filename],
                |r| r.get(0),
            )?;
            if listed.len() == 1 && others == 0 {
                conn.execute(
                    "UPDATE files SET rel_path = ?2, state = 'present' WHERE id = ?1",
                    params![listed[0], file.rel_path],
                )?;
                listed[0]
            } else {
                conn.execute(
                    "INSERT INTO files(library_id, filename, rel_path, state, created_at, updated_at) \
                     VALUES (?1, ?2, ?3, 'present', ?4, ?4)",
                    params![lib.id, file.filename, file.rel_path, now],
                )?;
                conn.last_insert_rowid()
            }
        }
    };

    let (old_state, old_hash, analysis_version): (String, Option<String>, Option<i64>) = conn.query_row(
        "SELECT state, content_hash, analysis_version FROM files WHERE id = ?1",
        [file_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let bytes_changed = old_hash.is_some() && old_hash.as_deref() != hash;
    if bytes_changed {
        // Old regions describe audio that is gone: keep them, marked stale.
        conn.execute("UPDATE regions SET stale = 1 WHERE file_id = ?1", [file_id])?;
        conn.execute("DELETE FROM file_analysis WHERE file_id = ?1", [file_id])?;
        conn.execute("DELETE FROM file_peaks WHERE file_id = ?1", [file_id])?;
        log_event(conn, file_id, "changed", serde_json::json!({ "from": old_hash, "to": hash }))?;
    }

    let new_state = match (&failure, bytes_changed) {
        (Some(_), _) => "failed",
        (None, true) => "hashed",
        (None, false) => match old_state.as_str() {
            "analyzed" | "embedded" => old_state.as_str(),
            "missing" if analysis_version.is_some() => "analyzed",
            _ => "hashed",
        },
    };
    conn.execute(
        "UPDATE files SET state = ?2, content_hash = ?3, \
           previous_hash = CASE WHEN ?4 THEN content_hash ELSE previous_hash END, \
           changed_at = CASE WHEN ?4 THEN ?5 ELSE changed_at END, \
           analysis_version = CASE WHEN ?4 THEN NULL ELSE analysis_version END, \
           size_bytes = ?6, mtime_ns = ?7, failure = ?8, seen_scan = ?9, updated_at = ?5 \
         WHERE id = ?1",
        params![
            file_id,
            new_state,
            hash,
            bytes_changed,
            now,
            file.size as i64,
            file.mtime_ns,
            failure,
            job_id,
        ],
    )?;
    if let Some(r) = riff {
        conn.execute(
            "UPDATE files SET format = ?2, sample_rate = ?3, channels = ?4, bits_per_sample = ?5, \
             frames = ?6, duration_s = ?7, cue_frames = ?8 WHERE id = ?1",
            params![
                file_id,
                r.format,
                r.sample_rate,
                r.channels,
                r.bits_per_sample,
                r.frames as i64,
                r.frames as f64 / r.sample_rate as f64,
                serde_json::to_string(&r.cue_frames).unwrap_or_else(|_| "[]".into()),
            ],
        )?;
    }
    let embedded: &[FieldCandidate] = riff.map(|r| r.fields.as_slice()).unwrap_or(&[]);
    set_embedded_fields(conn, file_id, &file.filename, Some(&file.rel_path), embedded)?;
    refresh_resolved(conn, file_id)?;

    if let Some(reason) = failure {
        log_event(conn, file_id, "failed", serde_json::json!({ "reason": reason }))?;
        return Ok(Applied::Failed(reason));
    }
    if matches!(outcome, Applied::Restored) {
        log_event(conn, file_id, "restored", serde_json::json!({ "path": file.rel_path }))?;
    }
    Ok(outcome)
}

struct OpenBatch<'a> {
    conn: &'a Connection,
    open: bool,
}

impl<'a> OpenBatch<'a> {
    fn begin(conn: &'a Connection) -> Result<Self> {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(OpenBatch { conn, open: true })
    }
    fn commit(mut self) -> Result<()> {
        self.conn.execute_batch("COMMIT")?;
        self.open = false;
        Ok(())
    }
}

impl Drop for OpenBatch<'_> {
    fn drop(&mut self) {
        if self.open {
            let _ = self.conn.execute_batch("ROLLBACK");
        }
    }
}

/// Scan one library into the catalog. `progress` is called after each file
/// and may stop the run, which leaves it resumable.
pub fn scan_library(
    catalog: &mut Catalog,
    lib: &LibraryConfig,
    all_libraries: &[LibraryConfig],
    opts: &ScanOptions,
    progress: &mut dyn FnMut(&Progress) -> Control,
) -> Result<ScanReport> {
    match lib.root_state() {
        StoreState::Available => {}
        StoreState::VolumeAbsent => {
            return Err(CatalogError::Unavailable(format!(
                "the volume holding library {:?} is not mounted",
                lib.id
            )))
        }
        StoreState::Absent => {
            return Err(CatalogError::Unavailable(format!("library {:?} root is absent", lib.id)))
        }
    }
    let conn = catalog.conn();
    let now = now_unix();
    conn.execute(
        "INSERT INTO libraries(id, name, last_scan_started) VALUES (?1, ?2, ?3) \
         ON CONFLICT(id) DO UPDATE SET name = excluded.name, last_scan_started = excluded.last_scan_started",
        params![lib.id, lib.display_name(), now],
    )?;
    let mut report = ScanReport { library: lib.id.clone(), ..ScanReport::default() };
    let job_id = catalog.job_start("scan", Some(&lib.id), 0)?;
    report.job_id = job_id;
    let roots: HashMap<String, PathBuf> =
        all_libraries.iter().map(|l| (l.id.clone(), l.root.clone())).collect();

    // Spreadsheet first, so listed entries are searchable before any audio is read.
    {
        let batch = OpenBatch::begin(conn)?;
        import_sheet(conn, lib, &mut report.sheet)?;
        let mut early = SheetReport::default();
        reconcile_sheet(conn, &lib.id, &mut early)?;
        batch.commit()?;
    }

    let found = walk(&lib.root)?;
    report.files_found = found.files.len() as u64;
    report.appledouble_skipped = found.appledouble;
    report.unsupported = found.unsupported;

    let mut known: HashMap<String, Known> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT rel_path, id, size_bytes, mtime_ns, state, content_hash FROM files \
             WHERE library_id = ?1 AND rel_path IS NOT NULL",
        )?;
        let rows = stmt.query_map([&lib.id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Known { id: r.get(1)?, size: r.get(2)?, mtime_ns: r.get(3)?, state: r.get(4)?, hash: r.get(5)? },
            ))
        })?;
        for row in rows {
            let (path, k) = row?;
            known.insert(path, k);
        }
    }

    // Files whose stat still matches a validated entry are not read again.
    let mut todo: Vec<usize> = Vec::new();
    let mut seen_ids: Vec<i64> = Vec::new();
    for (i, f) in found.files.iter().enumerate() {
        let unchanged = !opts.verify
            && known.get(&f.rel_path).is_some_and(|k| {
                k.size == Some(f.size as i64)
                    && k.mtime_ns == Some(f.mtime_ns)
                    && k.hash.is_some()
                    && matches!(k.state.as_str(), "hashed" | "analyzed" | "embedded")
            });
        if unchanged {
            seen_ids.push(known[&f.rel_path].id);
        } else {
            todo.push(i);
        }
    }
    report.unchanged = seen_ids.len() as u64;
    {
        let batch = OpenBatch::begin(conn)?;
        let mut stmt = conn.prepare_cached("UPDATE files SET seen_scan = ?2 WHERE id = ?1")?;
        for id in &seen_ids {
            stmt.execute(params![id, job_id])?;
        }
        drop(stmt);
        batch.commit()?;
    }

    let total = todo.len() as u64;
    let mut state = Progress { total, done: 0, failed: 0, skipped: report.unchanged };
    catalog.job_progress(job_id, total, 0, 0, state.skipped)?;

    let threads = opts.threads.clamp(1, 32).min(todo.len().max(1));
    let batch_size = opts.batch_size.max(1);
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let files = &found.files;
    let todo_ref = &todo;
    let mut interrupted = false;

    let outcome: Result<()> = std::thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel::<Scanned>(threads * 2);
        for _ in 0..threads {
            let tx = tx.clone();
            let (next, stop) = (&next, &stop);
            scope.spawn(move || loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let slot = next.fetch_add(1, Ordering::Relaxed);
                let Some(&index) = todo_ref.get(slot) else { break };
                if tx.send(scan_one(index, &files[index])).is_err() {
                    break;
                }
            });
        }
        drop(tx);

        let run = || -> Result<()> {
            let mut batch = Some(OpenBatch::begin(conn)?);
            let mut in_batch = 0usize;
            for scanned in rx {
                let file = &files[scanned.index];
                let applied =
                    apply_scanned(conn, lib, &roots, job_id, file, known.get(&file.rel_path), &scanned)?;
                report.hashed += 1;
                match applied {
                    Applied::New => report.new_files += 1,
                    Applied::Unchanged => {}
                    Applied::Changed => report.changed += 1,
                    Applied::Moved => report.moved += 1,
                    Applied::Restored => report.restored += 1,
                    Applied::Failed(reason) => {
                        report.failed += 1;
                        state.failed += 1;
                        if report.failures.len() < MAX_REPORTED_FAILURES {
                            report.failures.push(Failure { rel_path: file.rel_path.clone(), reason });
                        } else {
                            report.failures_truncated = true;
                        }
                    }
                }
                state.done += 1;
                in_batch += 1;
                if in_batch >= batch_size {
                    conn.execute(
                        "UPDATE jobs SET done = ?2, failed = ?3, updated_at = ?4 WHERE id = ?1",
                        params![job_id, state.done as i64, state.failed as i64, now_unix()],
                    )?;
                    if let Some(b) = batch.take() {
                        b.commit()?;
                    }
                    batch = Some(OpenBatch::begin(conn)?);
                    in_batch = 0;
                }
                if progress(&state) == Control::Stop {
                    interrupted = true;
                    // Dropping the open batch rolls it back, as a kill would.
                    return Ok(());
                }
            }
            if let Some(b) = batch.take() {
                b.commit()?;
            }
            Ok(())
        };
        let result = run();
        stop.store(true, Ordering::Relaxed);
        result
    });
    outcome?;
    if interrupted {
        return Err(CatalogError::Interrupted);
    }

    // The walk completed on a mounted root: entries not seen are gone.
    {
        let batch = OpenBatch::begin(conn)?;
        let gone: Vec<i64> = {
            let mut stmt = conn.prepare(
                "SELECT id FROM files WHERE library_id = ?1 AND rel_path IS NOT NULL \
                 AND state NOT IN ('listed','missing') AND COALESCE(seen_scan, -1) != ?2",
            )?;
            let rows = stmt.query_map(params![lib.id, job_id], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for id in &gone {
            conn.execute(
                "UPDATE files SET state = 'missing', updated_at = ?2 WHERE id = ?1",
                params![id, now_unix()],
            )?;
            log_event(conn, *id, "missing", serde_json::json!({}))?;
        }
        report.missing = conn.query_row(
            "SELECT COUNT(*) FROM files WHERE library_id = ?1 AND state = 'missing'",
            [&lib.id],
            |r| r.get::<_, i64>(0),
        )? as u64;
        reconcile_sheet(conn, &lib.id, &mut report.sheet)?;
        conn.execute(
            "UPDATE libraries SET last_scan_completed = ?2 WHERE id = ?1",
            params![lib.id, now_unix()],
        )?;
        batch.commit()?;
    }
    // Entries that failed earlier and still fail are part of this report too.
    report.failed = conn.query_row(
        "SELECT COUNT(*) FROM files WHERE library_id = ?1 AND state = 'failed'",
        [&lib.id],
        |r| r.get::<_, i64>(0),
    )? as u64;
    catalog.job_progress(job_id, total, state.done, report.failed, state.skipped)?;
    catalog.job_finish(job_id, "completed", None)?;
    Ok(report)
}
