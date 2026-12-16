//! Flat half-precision vector shards, one folder per library.
//!
//! ```text
//! gen-000002.f16     count × dim little-endian f16 values, row major
//! gen-000002.json    sidecar: region keys in row order, the checkpoint that
//!                    made the vectors, and the checksum of the vector file
//! gen-000001.*       the previous generation, kept for readers that hold it
//! pending.f16/.keys  rows appended since the last publication
//! pending.json       the checkpoint the pending rows were made with
//! ```
//!
//! A generation is written once and never changed. Its sidecar is written
//! last, by rename, and is the moment of publication: vectors without a
//! sidecar, or whose bytes disagree with the sidecar's checksum, are not a
//! generation, and readers use the newest generation that verifies.
//!
//! Rows made between publications go to the pending files by appending, so a
//! job that stops keeps what it finished and resumes behind it. Readers never
//! see pending rows. Every file is a plain file moved into place by rename
//! inside this one folder, which is atomic on exFAT too.

use crate::{ModelIdentity, Result, VectorError};
use half::f16;
use half::slice::HalfFloatSliceExt;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

const FORMAT: u32 = 1;
const PENDING_VECTORS: &str = "pending.f16";
const PENDING_KEYS: &str = "pending.keys";
const PENDING_IDENTITY: &str = "pending.json";

#[derive(Debug, Serialize, Deserialize)]
struct Sidecar {
    format: u32,
    generation: u64,
    model: String,
    checkpoint_sha256: String,
    dim: usize,
    count: usize,
    vectors_bytes: u64,
    vectors_blake3: String,
    created_at: i64,
    keys: Vec<String>,
}

/// A generation that was on disk and could not be used.
#[derive(Debug, Clone, PartialEq)]
pub struct Rejected {
    pub generation: u64,
    pub reason: String,
}

/// One verified generation, loaded into memory.
#[derive(Debug, Clone)]
pub struct Snapshot {
    pub generation: u64,
    pub identity: ModelIdentity,
    /// Region key of each row.
    pub keys: Vec<String>,
    pub created_at: i64,
    /// Newer generations that failed verification, newest first.
    pub rejected: Vec<Rejected>,
    /// `count × dim`, row major, each row scaled to unit length.
    vectors: Vec<f32>,
}

impl Snapshot {
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn dim(&self) -> usize {
        self.identity.dim
    }

    pub fn vector(&self, row: u32) -> &[f32] {
        let dim = self.identity.dim;
        &self.vectors[row as usize * dim..(row as usize + 1) * dim]
    }

    pub fn vectors(&self) -> &[f32] {
        &self.vectors
    }
}

fn vectors_name(generation: u64) -> String {
    format!("gen-{generation:06}.f16")
}

fn sidecar_name(generation: u64) -> String {
    format!("gen-{generation:06}.json")
}

/// Generation number of a published file name, either part.
fn generation_of(name: &str) -> Option<u64> {
    let rest = name.strip_prefix("gen-")?;
    let digits = rest.strip_suffix(".f16").or_else(|| rest.strip_suffix(".json"))?;
    digits.parse().ok()
}

/// Generation numbers present in `dir`, in any state, highest first.
fn generations_on_disk(dir: &Path) -> Result<Vec<u64>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let mut found: Vec<u64> = entries
        .flatten()
        .filter_map(|e| generation_of(&e.file_name().to_string_lossy()))
        .collect();
    found.sort_unstable_by(|a, b| b.cmp(a));
    found.dedup();
    Ok(found)
}

fn f16_bytes_to_f32(bytes: &[u8]) -> Vec<f32> {
    let halves: Vec<f16> = bytes.chunks_exact(2).map(|b| f16::from_le_bytes([b[0], b[1]])).collect();
    let mut out = vec![0.0f32; halves.len()];
    halves.convert_to_f32_slice(&mut out);
    out
}

fn f32_to_f16_bytes(values: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 2);
    for v in values {
        out.extend_from_slice(&f16::from_f32(*v).to_le_bytes());
    }
    out
}

/// Read one generation and check it against its sidecar.
fn read_generation(dir: &Path, generation: u64) -> std::result::Result<Snapshot, String> {
    let raw = std::fs::read(dir.join(sidecar_name(generation))).map_err(|e| format!("sidecar: {e}"))?;
    let sidecar: Sidecar = serde_json::from_slice(&raw).map_err(|e| format!("sidecar: {e}"))?;
    if sidecar.format != FORMAT {
        return Err(format!("format {} is not supported", sidecar.format));
    }
    if sidecar.dim == 0 || sidecar.keys.len() != sidecar.count {
        return Err("sidecar counts disagree".into());
    }
    let bytes = std::fs::read(dir.join(vectors_name(generation))).map_err(|e| format!("vectors: {e}"))?;
    let expected = sidecar.count * sidecar.dim * 2;
    if bytes.len() != expected || sidecar.vectors_bytes != expected as u64 {
        return Err(format!("vector file holds {} bytes, expected {expected}", bytes.len()));
    }
    if blake3::hash(&bytes).to_hex().as_str() != sidecar.vectors_blake3 {
        return Err("vector file checksum does not match its sidecar".into());
    }
    let mut vectors = f16_bytes_to_f32(&bytes);
    // Half precision moves each row slightly off unit length.
    for row in vectors.chunks_exact_mut(sidecar.dim) {
        let norm = row.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            row.iter_mut().for_each(|x| *x /= norm);
        }
    }
    Ok(Snapshot {
        generation,
        identity: ModelIdentity {
            model: sidecar.model,
            checkpoint_sha256: sidecar.checkpoint_sha256,
            dim: sidecar.dim,
        },
        keys: sidecar.keys,
        created_at: sidecar.created_at,
        rejected: Vec::new(),
        vectors,
    })
}

/// The newest generation in `dir` that verifies, or `None` when nothing has
/// been published. Newer generations that fail are listed in
/// [`Snapshot::rejected`]. When generations exist and none verifies, the
/// store is damaged.
pub fn load(dir: &Path) -> Result<Option<Snapshot>> {
    let mut rejected = Vec::new();
    for generation in generations_on_disk(dir)? {
        // Vectors whose sidecar never arrived were not published.
        if !dir.join(sidecar_name(generation)).is_file() {
            continue;
        }
        match read_generation(dir, generation) {
            Ok(mut snapshot) => {
                snapshot.rejected = rejected;
                return Ok(Some(snapshot));
            }
            Err(reason) => rejected.push(Rejected { generation, reason }),
        }
    }
    if rejected.is_empty() {
        return Ok(None);
    }
    let causes: Vec<String> =
        rejected.iter().map(|r| format!("generation {}: {}", r.generation, r.reason)).collect();
    Err(VectorError::Corrupt(format!("no generation passed verification ({})", causes.join("; "))))
}

#[derive(Debug, Clone, PartialEq)]
pub struct PublishReport {
    pub generation: u64,
    /// Rows in the published generation.
    pub count: usize,
    /// Rows that were not in the generation before it.
    pub added: usize,
}

/// Write `bytes` under a temporary name and rename it into place.
fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let tmp = dir.join(format!(".tmp-{name}"));
    let mut file = File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, dir.join(name))?;
    Ok(())
}

/// Remove all uncommitted pending staging files, ignoring absent ones.
fn remove_pending_files(dir: &Path) -> Result<()> {
    for name in [PENDING_VECTORS, PENDING_KEYS, PENDING_IDENTITY] {
        match std::fs::remove_file(dir.join(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Inspect and normalize uncommitted `pending.*` staging files after a clean
/// stop or a mid-write crash (e.g. SIGKILL between vector and key writes).
///
/// Committed generations are never touched. Any complete, verified matching
/// prefix of `(pending.keys, pending.f16)` under `identity` is kept; trailing
/// partial/extra rows, corrupt keys, mismatched identities, or stale pending
/// files that overlap the already-committed `base` generation are truncated or
/// discarded cleanly so `ShardWriter` always opens in a consistent state.
fn recover_pending(
    dir: &Path,
    identity: &ModelIdentity,
    base_keys: &HashSet<&str>,
) -> Result<Vec<String>> {
    let row_bytes = identity.dim * 2;
    let pending_identity: Option<ModelIdentity> = std::fs::read(dir.join(PENDING_IDENTITY))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok());
    if pending_identity.as_ref() != Some(identity) {
        remove_pending_files(dir)?;
        return Ok(Vec::new());
    }

    let raw_keys = match std::fs::read(dir.join(PENDING_KEYS)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let stored_bytes = match std::fs::metadata(dir.join(PENDING_VECTORS)) {
        Ok(meta) => meta.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
        Err(e) => return Err(e.into()),
    };

    let mut keys: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut keys_exact = true;
    let mut pos = 0usize;
    while pos < raw_keys.len() {
        let Some(rel_nl) = raw_keys[pos..].iter().position(|&b| b == b'\n') else {
            // Incomplete trailing line left by a mid-write crash.
            keys_exact = false;
            break;
        };
        let line_bytes = &raw_keys[pos..pos + rel_nl];
        pos += rel_nl + 1;
        let Ok(line) = std::str::from_utf8(line_bytes) else {
            keys_exact = false;
            break;
        };
        if line.is_empty() || line.contains('\r') {
            keys_exact = false;
            break;
        }
        if base_keys.contains(line) {
            // Stale pending files survived after a committed generation
            // already published these keys; drop them cleanly.
            remove_pending_files(dir)?;
            return Ok(Vec::new());
        }
        if !seen.insert(line.to_string()) {
            keys_exact = false;
            break;
        }
        keys.push(line.to_string());
    }

    let complete_vector_rows = (stored_bytes / row_bytes as u64) as usize;
    let valid_rows = keys.len().min(complete_vector_rows);
    let counts_exact = keys.len() == valid_rows;
    let expected_vec_bytes = (valid_rows * row_bytes) as u64;
    let vectors_exact = stored_bytes == expected_vec_bytes;

    if valid_rows == 0 {
        if !keys_exact || !counts_exact || !vectors_exact || !raw_keys.is_empty() || stored_bytes > 0 {
            remove_pending_files(dir)?;
        }
        return Ok(Vec::new());
    }

    keys.truncate(valid_rows);
    if !vectors_exact {
        // Truncate via a dedicated non-append write handle and sync before
        // reopening for append, avoiding O_APPEND truncation edge cases.
        let file = OpenOptions::new().write(true).open(dir.join(PENDING_VECTORS))?;
        file.set_len(expected_vec_bytes)?;
        file.sync_all()?;
    }
    if !keys_exact || !counts_exact {
        let mut canonical = String::with_capacity(keys.iter().map(|k| k.len() + 1).sum());
        for k in &keys {
            canonical.push_str(k);
            canonical.push('\n');
        }
        write_atomic(dir, PENDING_KEYS, canonical.as_bytes())?;
    }
    Ok(keys)
}

/// Appends rows for one library and publishes them as a new generation.
pub struct ShardWriter {
    dir: PathBuf,
    identity: ModelIdentity,
    /// The published generation these rows extend, when it was made by the
    /// same checkpoint.
    base: Option<Snapshot>,
    pending_keys: Vec<String>,
    known: HashSet<String>,
    vectors_file: File,
    keys_file: File,
}

impl ShardWriter {
    /// Open the shard folder for appending with `identity`. Rows already
    /// published or pending under the same checkpoint are kept; rows made by
    /// another checkpoint are left out of everything this writer publishes.
    pub fn open(dir: &Path, identity: &ModelIdentity) -> Result<ShardWriter> {
        if identity.dim == 0 {
            return Err(VectorError::Dimension { expected: 1, got: 0 });
        }
        std::fs::create_dir_all(dir)?;
        let base = match load(dir) {
            Ok(snapshot) => snapshot.filter(|s| &s.identity == identity),
            // A damaged store is rebuilt from nothing.
            Err(VectorError::Corrupt(_)) => None,
            Err(e) => return Err(e),
        };

        let base_keys: HashSet<&str> = base
            .as_ref()
            .map(|b| b.keys.iter().map(String::as_str).collect())
            .unwrap_or_default();
        let pending_keys = recover_pending(dir, identity, &base_keys)?;

        let vectors_file = OpenOptions::new().create(true).append(true).open(dir.join(PENDING_VECTORS))?;
        let keys_file = OpenOptions::new().create(true).append(true).open(dir.join(PENDING_KEYS))?;
        write_atomic(dir, PENDING_IDENTITY, &serde_json::to_vec(identity).unwrap_or_default())?;

        let mut known: HashSet<String> = pending_keys.iter().cloned().collect();
        if let Some(base) = &base {
            known.extend(base.keys.iter().cloned());
        }
        Ok(ShardWriter {
            dir: dir.to_path_buf(),
            identity: identity.clone(),
            base,
            pending_keys,
            known,
            vectors_file,
            keys_file,
        })
    }

    /// True when the key already has a row, published or pending.
    pub fn contains(&self, key: &str) -> bool {
        self.known.contains(key)
    }

    /// Rows this writer would publish now.
    pub fn len(&self) -> usize {
        self.known.len()
    }

    pub fn is_empty(&self) -> bool {
        self.known.is_empty()
    }

    /// Append one vector per key. A key that already has a row is skipped, so
    /// no key is ever stored twice. Returns the number of rows appended. The
    /// rows are on disk when this returns.
    pub fn append(&mut self, keys: &[String], vectors: &[f32]) -> Result<usize> {
        let dim = self.identity.dim;
        if vectors.len() != keys.len() * dim {
            return Err(VectorError::Dimension { expected: keys.len() * dim, got: vectors.len() });
        }
        let mut bytes = Vec::with_capacity(vectors.len() * 2);
        let mut lines = String::new();
        let mut added = Vec::new();
        for (key, row) in keys.iter().zip(vectors.chunks_exact(dim)) {
            if key.is_empty() || key.contains('\n') || key.contains('\r') || !self.known.insert(key.clone()) {
                continue;
            }
            bytes.extend_from_slice(&f32_to_f16_bytes(row));
            lines.push_str(key);
            lines.push('\n');
            added.push(key.clone());
        }
        if added.is_empty() {
            return Ok(0);
        }
        // Vectors first: a key is only ever recorded for a vector that is there.
        if let Err(e) = self.vectors_file.write_all(&bytes).and_then(|()| self.vectors_file.sync_data()) {
            let _ = self.vectors_file.set_len((self.pending_keys.len() * dim * 2) as u64);
            for k in &added {
                self.known.remove(k);
            }
            return Err(e.into());
        }
        if let Err(e) = self.keys_file.write_all(lines.as_bytes()).and_then(|()| self.keys_file.sync_data()) {
            let _ = self.vectors_file.set_len((self.pending_keys.len() * dim * 2) as u64);
            let _ = self.vectors_file.sync_data();
            for k in &added {
                self.known.remove(k);
            }
            return Err(e.into());
        }
        let count = added.len();
        self.pending_keys.extend(added);
        Ok(count)
    }

    /// Publish every row as a new immutable generation, then drop the pending
    /// files and every generation older than the one this replaces.
    pub fn publish(self) -> Result<PublishReport> {
        let dim = self.identity.dim;
        self.vectors_file.sync_data()?;
        self.keys_file.sync_data()?;
        let pending = std::fs::read(self.dir.join(PENDING_VECTORS))?;
        if pending.len() != self.pending_keys.len() * dim * 2 {
            return Err(VectorError::Corrupt("pending rows and keys disagree".into()));
        }
        let mut keys: Vec<String> = Vec::with_capacity(self.known.len());
        let mut bytes: Vec<u8> = Vec::with_capacity(self.known.len() * dim * 2);
        if let Some(base) = &self.base {
            keys.extend(base.keys.iter().cloned());
            bytes.extend_from_slice(&std::fs::read(self.dir.join(vectors_name(base.generation)))?);
        }
        keys.extend(self.pending_keys.iter().cloned());
        bytes.extend_from_slice(&pending);

        let on_disk = generations_on_disk(&self.dir)?;
        let generation = on_disk.first().copied().unwrap_or(0) + 1;
        let sidecar = Sidecar {
            format: FORMAT,
            generation,
            model: self.identity.model.clone(),
            checkpoint_sha256: self.identity.checkpoint_sha256.clone(),
            dim,
            count: keys.len(),
            vectors_bytes: bytes.len() as u64,
            vectors_blake3: blake3::hash(&bytes).to_hex().to_string(),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
            keys,
        };
        write_atomic(&self.dir, &vectors_name(generation), &bytes)?;
        let raw = serde_json::to_vec(&sidecar).map_err(|e| VectorError::Corrupt(e.to_string()))?;
        write_atomic(&self.dir, &sidecar_name(generation), &raw)?;

        // Published. Everything below only tidies.
        let report =
            PublishReport { generation, count: sidecar.count, added: self.pending_keys.len() };
        let previous = self.base.as_ref().map(|b| b.generation);
        let dir = self.dir.clone();
        drop(self);
        for name in [PENDING_VECTORS, PENDING_KEYS, PENDING_IDENTITY] {
            let _ = std::fs::remove_file(dir.join(name));
        }
        for old in on_disk.into_iter().filter(|g| Some(*g) != previous) {
            let _ = std::fs::remove_file(dir.join(vectors_name(old)));
            let _ = std::fs::remove_file(dir.join(sidecar_name(old)));
        }
        Ok(report)
    }
}
