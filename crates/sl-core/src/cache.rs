//! A size-limited folder of derived files (waveform and spectrogram images,
//! later previews). Entries are plain files written under a temporary name and
//! renamed into place inside the same folder, which is atomic on exFAT too.
//! The oldest entries are removed once the folder exceeds its limit.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct SizeLimitedCache {
    dir: PathBuf,
    max_bytes: u64,
}

impl SizeLimitedCache {
    /// `dir` is created on first write. The caller checks that its volume is present.
    pub fn new(dir: impl Into<PathBuf>, max_bytes: u64) -> Self {
        SizeLimitedCache { dir: dir.into(), max_bytes }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// File name for a key: only `[A-Za-z0-9_-]` survive, so a key can never
    /// escape the cache folder.
    pub fn path_for(&self, key: &str, ext: &str) -> PathBuf {
        let safe: String = key
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .take(120)
            .collect();
        let ext: String = ext.chars().filter(|c| c.is_ascii_alphanumeric()).take(8).collect();
        self.dir.join(format!("{safe}.{ext}"))
    }

    pub fn get(&self, key: &str, ext: &str) -> Option<PathBuf> {
        let p = self.path_for(key, ext);
        match std::fs::metadata(&p) {
            Ok(m) if m.is_file() && m.len() > 0 => Some(p),
            _ => None,
        }
    }

    /// Store `bytes` under `key` and trim the folder to its limit.
    pub fn put(&self, key: &str, ext: &str, bytes: &[u8]) -> io::Result<PathBuf> {
        std::fs::create_dir_all(&self.dir)?;
        let dest = self.path_for(key, ext);
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = self.dir.join(format!(".tmp-{}-{}", std::process::id(), n));
        std::fs::write(&tmp, bytes)?;
        if let Err(e) = std::fs::rename(&tmp, &dest) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        self.evict(Some(&dest))?;
        Ok(dest)
    }

    /// Remove the oldest entries until the folder fits. `keep` is never removed.
    pub fn evict(&self, keep: Option<&Path>) -> io::Result<u64> {
        let mut entries: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
        let mut total = 0u64;
        let rd = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e),
        };
        for entry in rd.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // Skip AppleDouble companions and in-flight temporary files.
            if name.starts_with("._") || name.starts_with(".tmp-") {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            total += meta.len();
            let modified = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            entries.push((modified, meta.len(), entry.path()));
        }
        entries.sort();
        let mut removed = 0u64;
        for (_, len, path) in entries {
            if total <= self.max_bytes {
                break;
            }
            if Some(path.as_path()) == keep {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                total = total.saturating_sub(len);
                removed += 1;
            }
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_oldest_and_keeps_newest() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = SizeLimitedCache::new(tmp.path().join("images"), 2500);
        let a = cache.put("a", "png", &[1u8; 1000]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        let b = cache.put("b", "png", &[2u8; 1000]).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
        let c = cache.put("c", "png", &[3u8; 1000]).unwrap();
        assert!(!a.exists(), "oldest entry should be evicted");
        assert!(b.exists() && c.exists());
        assert_eq!(cache.get("c", "png"), Some(c));
        assert_eq!(cache.get("a", "png"), None);
    }

    #[test]
    fn keys_cannot_escape_the_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = SizeLimitedCache::new(tmp.path().join("images"), 1 << 20);
        let p = cache.put("../../etc/passwd", "png", b"x").unwrap();
        assert_eq!(p.parent().unwrap(), cache.dir());
    }
}
