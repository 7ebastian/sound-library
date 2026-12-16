//! Configuration: library roots (read only), the rebuildable data root and the
//! default ledger path (KTD2).
//!
//! The file lives at `~/.config/sound-library/config.toml`. `SOUND_LIBRARY_CONFIG`
//! or the CLI `--config` flag points somewhere else, which is how tests stay
//! away from the real file.
//!
//! ```toml
//! data_root = "/path/to/cache/sound-library"
//! ledger_path = "/path/to/project/ledger/ledger.sqlite"
//!
//! [[libraries]]
//! id = "water"
//! name = "Example Water Library"
//! root = "/path/to/sound-libraries/example-water"
//! sheet = "Example_Water_Metadata.xls"
//! ```

use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

pub const CONFIG_ENV: &str = "SOUND_LIBRARY_CONFIG";
pub const WORKER_SOCKET_ENV: &str = "SOUND_LIBRARY_WORKER_SOCKET";
pub const WORKER_PROGRAM_ENV: &str = "SOUND_LIBRARY_WORKER";

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("no configuration file at {0}")]
    Missing(PathBuf),
    #[error("configuration at {path} could not be read: {message}")]
    Unreadable { path: PathBuf, message: String },
    #[error("configuration at {path} is invalid: {message}")]
    Invalid { path: PathBuf, message: String },
}

impl ConfigError {
    pub fn code(&self) -> &'static str {
        match self {
            ConfigError::Missing(_) => "config_missing",
            ConfigError::Unreadable { .. } => "config_unreadable",
            ConfigError::Invalid { .. } => "config_invalid",
        }
    }
}

/// Which SQLite journal the catalog uses (KTD1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JournalPref {
    /// Use the result of the recorded interrupted-write check on the data root.
    #[default]
    Auto,
    Wal,
    Rollback,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LibraryConfig {
    /// Short stable identifier, lowercase letters, digits and dashes.
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    /// Folder holding the recordings. Never written to.
    pub root: PathBuf,
    /// Publisher spreadsheet, relative to `root` unless absolute.
    #[serde(default)]
    pub sheet: Option<PathBuf>,
}

impl LibraryConfig {
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }

    pub fn sheet_path(&self) -> Option<PathBuf> {
        self.sheet.as_ref().map(|s| {
            if s.is_absolute() {
                s.clone()
            } else {
                self.root.join(s)
            }
        })
    }

    /// The root is usable when it exists and, for a path under `/Volumes`,
    /// its volume is really mounted.
    pub fn root_state(&self) -> StoreState {
        if let Some(vol) = volume_of(&self.root) {
            if !volume_mounted(&vol) {
                return StoreState::VolumeAbsent;
            }
        }
        if self.root.is_dir() {
            StoreState::Available
        } else {
            StoreState::Absent
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreState {
    Available,
    /// The path does not exist yet but its volume is present, so it can be created.
    Absent,
    /// The volume that should hold the path is not mounted.
    VolumeAbsent,
}

impl StoreState {
    pub fn as_str(&self) -> &'static str {
        match self {
            StoreState::Available => "available",
            StoreState::Absent => "absent",
            StoreState::VolumeAbsent => "volume_absent",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// Rebuildable stores: catalog, vectors, previews, image cache.
    pub data_root: PathBuf,
    /// Mount point that must be present before `data_root` is used. Derived
    /// from `data_root` when it sits under `/Volumes`.
    #[serde(default)]
    pub data_volume: Option<PathBuf>,
    /// Default durable ledger of comparisons, choices and recipes.
    pub ledger_path: PathBuf,
    #[serde(default)]
    pub journal_mode: JournalPref,
    /// Upper bound for the on-demand image cache, in mebibytes.
    #[serde(default = "default_image_cache_mib")]
    pub image_cache_mib: u64,
    /// Unix socket path for the local embedding worker (KTD4).
    #[serde(default)]
    pub worker_socket: Option<PathBuf>,
    /// Program launched on demand to start the embedding worker.
    #[serde(default)]
    pub worker_program: Option<PathBuf>,
    #[serde(default)]
    pub libraries: Vec<LibraryConfig>,
}

fn default_image_cache_mib() -> u64 {
    512
}

impl Config {
    /// `$SOUND_LIBRARY_CONFIG`, else `~/.config/sound-library/config.toml`.
    pub fn default_path() -> PathBuf {
        if let Some(p) = std::env::var_os(CONFIG_ENV) {
            if !p.is_empty() {
                return PathBuf::from(p);
            }
        }
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        home.join(".config").join("sound-library").join("config.toml")
    }

    pub fn load(path: Option<&Path>) -> Result<Config, ConfigError> {
        let path = path.map(Path::to_path_buf).unwrap_or_else(Self::default_path);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(ConfigError::Missing(path))
            }
            Err(e) => {
                return Err(ConfigError::Unreadable { path, message: e.to_string() });
            }
        };
        Self::parse(&text).map_err(|message| ConfigError::Invalid { path, message })
    }

    pub fn parse(text: &str) -> Result<Config, String> {
        let config: Config = toml::from_str(text).map_err(|e| e.to_string())?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), String> {
        if !self.data_root.is_absolute() {
            return Err("data_root must be an absolute path".into());
        }
        if !self.ledger_path.is_absolute() {
            return Err("ledger_path must be an absolute path".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        for lib in &self.libraries {
            let id_ok = !lib.id.is_empty()
                && lib
                    .id
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
            if !id_ok {
                return Err(format!(
                    "library id {:?} must use lowercase letters, digits and dashes",
                    lib.id
                ));
            }
            if !seen.insert(lib.id.clone()) {
                return Err(format!("library id {:?} is used twice", lib.id));
            }
            if !lib.root.is_absolute() {
                return Err(format!("library {:?} root must be an absolute path", lib.id));
            }
            // Libraries are read only: no store may live inside one.
            if path_within(&self.data_root, &lib.root) {
                return Err(format!("data_root must not sit inside library {:?}", lib.id));
            }
            if path_within(&self.ledger_path, &lib.root) {
                return Err(format!("ledger_path must not sit inside library {:?}", lib.id));
            }
        }
        Ok(())
    }

    /// Return the configured read-only library containing `path`, resolving
    /// symlinks on existing ancestors and matching case-insensitively on macOS.
    pub fn library_containing(&self, path: &Path) -> Option<&LibraryConfig> {
        self.libraries.iter().find(|lib| path_within(path, &lib.root))
    }

    pub fn library(&self, id: &str) -> Option<&LibraryConfig> {
        self.libraries.iter().find(|l| l.id == id)
    }

    pub fn catalog_dir(&self) -> PathBuf {
        self.data_root.join("catalog")
    }

    pub fn catalog_path(&self) -> PathBuf {
        self.catalog_dir().join("catalog.sqlite")
    }

    /// A named sub-folder of the data root for another rebuildable store
    /// (`vectors`, `previews`, `images`, `models`).
    pub fn store_dir(&self, name: &str) -> PathBuf {
        self.data_root.join(name)
    }

    pub fn image_cache_dir(&self) -> PathBuf {
        self.store_dir("images")
    }

    pub fn image_cache_bytes(&self) -> u64 {
        self.image_cache_mib.saturating_mul(1024 * 1024)
    }

    /// The volume whose presence gates the data root.
    pub fn effective_data_volume(&self) -> Option<PathBuf> {
        self.data_volume.clone().or_else(|| volume_of(&self.data_root))
    }

    pub fn data_root_state(&self) -> StoreState {
        if let Some(vol) = self.effective_data_volume() {
            if !volume_mounted(&vol) {
                return StoreState::VolumeAbsent;
            }
        }
        if self.data_root.is_dir() {
            StoreState::Available
        } else {
            StoreState::Absent
        }
    }

    /// Create the data root when its volume is present. A missing volume is
    /// an error and no substitute mount directory is ever created.
    pub fn ensure_data_root(&self) -> Result<(), String> {
        match self.data_root_state() {
            StoreState::Available => Ok(()),
            StoreState::Absent => std::fs::create_dir_all(&self.data_root)
                .map_err(|e| format!("data root could not be created: {e}")),
            StoreState::VolumeAbsent => Err("the data volume is not mounted".into()),
        }
    }

    /// Unix socket for the embedding worker: `worker_socket` from config, else
    /// `$SOUND_LIBRARY_WORKER_SOCKET`, else the platform cache directory
    /// (`~/Library/Caches/sound-library/worker.sock` on macOS, or
    /// `${XDG_CACHE_HOME:-~/.cache}/sound-library/worker.sock` on Linux).
    pub fn effective_worker_socket(&self) -> PathBuf {
        if let Some(p) = &self.worker_socket {
            return p.clone();
        }
        if let Some(p) = std::env::var_os(WORKER_SOCKET_ENV) {
            if !p.is_empty() {
                return PathBuf::from(p);
            }
        }
        #[cfg(target_os = "macos")]
        {
            let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
            home.join("Library")
                .join("Caches")
                .join("sound-library")
                .join("worker.sock")
        }
        #[cfg(not(target_os = "macos"))]
        {
            if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
                if !xdg.is_empty() {
                    return PathBuf::from(xdg).join("sound-library").join("worker.sock");
                }
            }
            let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
            home.join(".cache").join("sound-library").join("worker.sock")
        }
    }

    /// Program run to start the embedding worker on demand: `worker_program`
    /// from config, else `$SOUND_LIBRARY_WORKER`, else a `worker/run-worker.sh`
    /// found alongside the installed executable (never the current working directory).
    pub fn effective_worker_program(&self) -> Option<PathBuf> {
        if let Some(p) = &self.worker_program {
            return Some(p.clone());
        }
        if let Some(p) = std::env::var_os(WORKER_PROGRAM_ENV) {
            if !p.is_empty() {
                return Some(PathBuf::from(p));
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            let mut dir = exe.parent();
            for _ in 0..4 {
                let Some(d) = dir else { break };
                let candidate = d.join("worker").join("run-worker.sh");
                if candidate.is_file() {
                    return Some(candidate);
                }
                dir = d.parent();
            }
        }
        None
    }
}

/// Resolve `path` to an absolute, canonicalized-ancestor path so symlinks
/// and relative segments cannot bypass read-only library boundaries.
fn resolve_for_boundary(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let norm = normalize(&abs);
    let mut existing = norm.as_path();
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    while !existing.exists() {
        if let Some(name) = existing.file_name() {
            tail.push(name);
        }
        match existing.parent() {
            Some(parent) if parent != existing => existing = parent,
            _ => break,
        }
    }
    let mut resolved = std::fs::canonicalize(existing).unwrap_or_else(|_| existing.to_path_buf());
    for part in tail.into_iter().rev() {
        resolved.push(part);
    }
    normalize(&resolved)
}

fn path_within(candidate: &Path, root: &Path) -> bool {
    let cand = resolve_for_boundary(candidate);
    let root = resolve_for_boundary(root);
    #[cfg(target_os = "macos")]
    {
        let mut c_it = cand.components();
        for r_comp in root.components() {
            let Some(c_comp) = c_it.next() else {
                return false;
            };
            if c_comp.as_os_str().to_string_lossy().to_lowercase()
                != r_comp.as_os_str().to_string_lossy().to_lowercase()
            {
                return false;
            }
        }
        true
    }
    #[cfg(not(target_os = "macos"))]
    {
        cand.starts_with(&root)
    }
}

/// Lexically normalise a path (no filesystem access).
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `/Volumes/<name>` for a path on an external macOS volume.
pub fn volume_of(path: &Path) -> Option<PathBuf> {
    let mut comps = path.components();
    match (comps.next(), comps.next(), comps.next()) {
        (Some(Component::RootDir), Some(Component::Normal(v)), Some(Component::Normal(name)))
            if v == "Volumes" =>
        {
            Some(Path::new("/Volumes").join(name))
        }
        _ => None,
    }
}

/// True when `volume` is a present directory and, under `/Volumes`, a real
/// mount point (a leftover empty folder on the system disk does not count).
pub fn volume_mounted(volume: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(volume) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if volume.parent() == Some(Path::new("/Volumes")) {
            if let Ok(parent) = std::fs::metadata("/Volumes") {
                return parent.dev() != meta.dev();
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
data_root = "/Volumes/ExternalAudio/Caches/sound-library"
ledger_path = "/tmp/example-project/ledger/ledger.sqlite"

[[libraries]]
id = "water"
name = "Example Water Library"
root = "/Volumes/ExternalAudio/Sound Library/Example Water"
sheet = "Example_Water_Metadata.xls"
"#;

    #[test]
    fn parses_sample_and_derives_paths() {
        let c = Config::parse(SAMPLE).unwrap();
        assert_eq!(c.journal_mode, JournalPref::Auto);
        assert_eq!(
            c.effective_data_volume(),
            Some(PathBuf::from("/Volumes/ExternalAudio"))
        );
        assert_eq!(
            c.catalog_path(),
            PathBuf::from("/Volumes/ExternalAudio/Caches/sound-library/catalog/catalog.sqlite")
        );
        let lib = c.library("water").unwrap();
        assert_eq!(
            lib.sheet_path().unwrap(),
            PathBuf::from(
                "/Volumes/ExternalAudio/Sound Library/Example Water/Example_Water_Metadata.xls"
            )
        );
    }

    #[test]
    fn rejects_store_inside_library() {
        let bad = SAMPLE.replace(
            "/Volumes/ExternalAudio/Caches/sound-library",
            "/Volumes/ExternalAudio/Sound Library/Example Water/cache",
        );
        assert!(Config::parse(&bad).unwrap_err().contains("inside library"));
    }

    #[test]
    fn rejects_duplicate_and_malformed_ids() {
        let dup = format!("{SAMPLE}\n[[libraries]]\nid = \"water\"\nroot = \"/tmp/x\"\n");
        assert!(Config::parse(&dup).unwrap_err().contains("twice"));
        let bad = SAMPLE.replace("id = \"water\"", "id = \"Water Lib\"");
        assert!(Config::parse(&bad).is_err());
    }

    #[test]
    fn absent_volume_is_never_created() {
        let tmp = tempfile::tempdir().unwrap();
        let vol = tmp.path().join("NoSuchVolume");
        let c = Config {
            data_root: vol.join("Caches/sound-library"),
            data_volume: Some(vol.clone()),
            ledger_path: tmp.path().join("ledger.sqlite"),
            journal_mode: JournalPref::Wal,
            image_cache_mib: 1,
            worker_socket: None,
            worker_program: None,
            libraries: vec![],
        };
        assert_eq!(c.data_root_state(), StoreState::VolumeAbsent);
        assert!(c.ensure_data_root().is_err());
        assert!(!vol.exists(), "a substitute mount directory was created");
    }

    #[test]
    fn missing_volume_under_volumes_is_detected() {
        assert!(!volume_mounted(Path::new("/Volumes/sound-library-no-such-volume")));
        assert_eq!(
            volume_of(Path::new("/Volumes/ExternalAudio/a/b")),
            Some(PathBuf::from("/Volumes/ExternalAudio"))
        );
        assert_eq!(volume_of(Path::new("/tmp/local-data")), None);
    }

    #[test]
    fn worker_fields_are_optional_and_override_defaults() {
        let base = Config::parse(SAMPLE).unwrap();
        assert_eq!(base.worker_socket, None);
        assert_eq!(base.worker_program, None);

        let custom = format!(
            "worker_socket = \"/tmp/custom-worker.sock\"\nworker_program = \"/tmp/custom-worker.sh\"\n{SAMPLE}"
        );
        let parsed = Config::parse(&custom).unwrap();
        assert_eq!(parsed.effective_worker_socket(), PathBuf::from("/tmp/custom-worker.sock"));
        assert_eq!(parsed.effective_worker_program(), Some(PathBuf::from("/tmp/custom-worker.sh")));
    }

    #[cfg(unix)]
    #[test]
    fn library_containing_resolves_symlink_aliases() {
        let tmp = tempfile::tempdir().unwrap();
        let real_lib = tmp.path().join("real-lib");
        let link_lib = tmp.path().join("alias-lib");
        std::fs::create_dir_all(&real_lib).unwrap();
        std::os::unix::fs::symlink(&real_lib, &link_lib).unwrap();

        let cfg = Config {
            data_root: tmp.path().join("cache"),
            data_volume: None,
            ledger_path: tmp.path().join("ledger.sqlite"),
            journal_mode: JournalPref::Auto,
            image_cache_mib: 1,
            worker_socket: None,
            worker_program: None,
            libraries: vec![LibraryConfig {
                id: "water".into(),
                name: None,
                root: real_lib.clone(),
                sheet: None,
            }],
        };
        assert!(cfg.library_containing(&link_lib.join("nested/out.wav")).is_some());
        assert!(cfg.library_containing(&tmp.path().join("outside/out.wav")).is_none());
    }
}
