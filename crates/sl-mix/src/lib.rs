//! Mix recipes, the deterministic offline renderer and the exporter.
//!
//! A recipe is an immutable JSON document that pins every input of a mix:
//! source content hashes, source sample frames, processing and seed. The
//! renderer turns a recipe into lossless stems on a 48 kHz stereo mix clock,
//! and the exporter encodes stems into a consumer folder with a runtime
//! manifest.
//!
//! Everything a mix keeps lives in a [`Store`]: a folder in the receiving
//! project's working area, outside its build inputs.
//!
//! ```text
//! <store>/recipes/<recipe id>.json          immutable recipes, one per revision
//! <store>/stems/<role>.v<n>.<stem key>.wav  32-bit float stems, reused by key
//! <store>/stems/<role>.v<n>.<stem key>.json measurements of that stem
//! <store>/masters/<recipe id>.wav           optional summed master
//! <store>/previews/<recipe id>.level-matched.wav
//! ```

pub mod export;
pub mod recipe;
pub mod render;

pub use export::{
    activate, export, validate_export, validate_export_with_ffmpeg, ActivateReport, Asset, AssetQa,
    AssetReport, ExportOptions, ExportReport, Format, LevelReport, Manifest, ManifestDiff, RoleHint,
    ValidationReport, DEFAULT_PEAK_CEILING_DBFS, LOOP_RMS_DBFS, MANIFEST_FILE, MANIFEST_SCHEMA,
    MEMORY_BUDGET_BYTES, ONESHOT_PEAK_DBFS,
};
pub use recipe::{
    Breakpoint, Fade, FadeShape, Layer, LayerChange, LayerKind, LayerRef, LayerSpec, LoopPoints,
    Op, Recipe, RecipeSpec, RevisionSpec, Source, SourceSpec, Trim, RECIPE_SCHEMA,
};
pub use render::{
    apply_loop_crossfade, predict_seam, read_stem, render, stem_key, MasterReport, PreviewReport,
    RenderOptions, RenderReport, SeamReport, StemInfo, StemLoop, StemReport,
};

use sl_catalog::Catalog;
use sl_core::{Config, StoreState};
use std::cell::OnceCell;
use std::path::{Path, PathBuf};

/// The mix clock. Every stem and master is at this rate.
pub const MIX_RATE: u32 = 48_000;
/// Every stem and master has this many channels.
pub const MIX_CHANNELS: usize = 2;
/// Bump when the renderer would produce different PCM from the same recipe.
pub const RENDERER_VERSION: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum MixError {
    #[error("invalid recipe: {0}")]
    Invalid(String),
    #[error("no recipe {0} in this store")]
    UnknownRecipe(String),
    #[error("recipe file {0} does not match its id; recipes are immutable")]
    Tampered(String),
    #[error("layer {role}: source {hash} is not in the catalog")]
    SourceMissing { role: String, hash: String },
    #[error("layer {role}: source {file} changed on disk; its bytes no longer hash to {hash}")]
    SourceChanged { role: String, hash: String, file: String },
    #[error("layer {role}: source {file} cannot be read: {reason}")]
    SourceUnreadable { role: String, file: String, reason: String },
    #[error("sources are unavailable: {0}")]
    SourcesUnavailable(String),
    #[error("layer {role} variant {variant} has no rendered stem")]
    NotRendered { role: String, variant: u32 },
    #[error("export failed: {0}")]
    Export(String),
    #[error("decoded audio needs {bytes} bytes, over the {budget} byte budget")]
    OverBudget { bytes: u64, budget: u64 },
    #[error(
        "asset {file} ({role}:{variant}) exceeds peak ceiling {ceiling_dbfs:.2} dBFS: \
         post_splice_peak={post_splice_peak_dbfs:.2} dBFS (gain_db={gain_db:+.2} dB, \
         loudest 100ms at {max_100ms_at_s:.3}s); reduce gain_db (suggested <= {suggested_gain_db:+.2} dB), \
         use a safer trim or lower target calibration, or pick an alternative region"
    )]
    PeakCeilingExceeded {
        file: String,
        role: String,
        variant: u32,
        gain_db: f64,
        post_splice_peak_dbfs: f64,
        ceiling_dbfs: f64,
        max_100ms_at_s: f64,
        suggested_gain_db: f64,
    },
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("audio: {0}")]
    Dsp(#[from] sl_dsp::DspError),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
}

impl MixError {
    /// Stable machine-readable code for the command envelope.
    pub fn code(&self) -> &'static str {
        match self {
            MixError::Invalid(_) => "invalid_recipe",
            MixError::UnknownRecipe(_) => "unknown_recipe",
            MixError::Tampered(_) => "recipe_tampered",
            MixError::SourceMissing { .. } => "source_missing",
            MixError::SourceChanged { .. } => "source_changed",
            MixError::SourceUnreadable { .. } => "source_unreadable",
            MixError::SourcesUnavailable(_) => "sources_unavailable",
            MixError::NotRendered { .. } => "not_rendered",
            MixError::Export(_) => "export_failed",
            MixError::OverBudget { .. } => "over_memory_budget",
            MixError::PeakCeilingExceeded { .. } => "peak_ceiling_exceeded",
            MixError::Io(_) => "io",
            MixError::Dsp(_) => "audio",
            MixError::Json(_) => "json",
        }
    }
}

pub type Result<T> = std::result::Result<T, MixError>;

/// The mix working area of one receiving project.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    pub fn new(root: impl Into<PathBuf>) -> Store {
        Store { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn recipe_path(&self, id: &str) -> PathBuf {
        self.root.join("recipes").join(format!("{id}.json"))
    }

    /// Path of a file named relative to the store root.
    pub fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    /// Store a recipe. An existing recipe with the same id is left untouched.
    pub fn save_recipe(&self, recipe: &Recipe) -> Result<PathBuf> {
        let path = self.recipe_path(&recipe.id);
        if path.exists() {
            self.load_recipe(&recipe.id)?;
            return Ok(path);
        }
        let mut text = serde_json::to_string_pretty(recipe)?;
        text.push('\n');
        write_atomic(&path, text.as_bytes())?;
        Ok(path)
    }

    /// Load a recipe and check that its content still hashes to its id.
    pub fn load_recipe(&self, id: &str) -> Result<Recipe> {
        let id_ok = !id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit());
        let path = self.recipe_path(id);
        if !id_ok || !path.is_file() {
            return Err(MixError::UnknownRecipe(id.to_string()));
        }
        let recipe: Recipe = serde_json::from_slice(&std::fs::read(&path)?)?;
        if recipe.id != id || recipe.compute_id() != id {
            return Err(MixError::Tampered(format!("recipes/{id}.json")));
        }
        Ok(recipe)
    }

    /// Every stored recipe, ordered by id.
    pub fn list_recipes(&self) -> Result<Vec<Recipe>> {
        let dir = self.root.join("recipes");
        let mut ids = Vec::new();
        if dir.is_dir() {
            for entry in std::fs::read_dir(&dir)? {
                let name = entry?.file_name().to_string_lossy().into_owned();
                if let Some(id) = name.strip_suffix(".json") {
                    ids.push(id.to_string());
                }
            }
        }
        ids.sort();
        ids.iter().map(|id| self.load_recipe(id)).collect()
    }
}

/// Write a file under a temporary name, then rename it into place.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.tmp-{}", std::process::id()));
    let written = std::fs::write(&tmp, bytes).and_then(|_| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

/// Where recipes find their audio: regions by key and files by content hash.
pub trait Sources {
    /// The pinned source span of a catalogued region.
    fn region(&self, key: &str) -> Result<Source>;

    /// The file whose bytes hash to `source.hash`, verified by reading it.
    /// `role` names the layer in errors.
    fn locate(&self, role: &str, source: &Source) -> Result<PathBuf>;
}

/// Sources backed by an open catalog and its configuration.
pub struct CatalogSources<'a> {
    pub catalog: &'a Catalog,
    pub config: &'a Config,
}

impl Sources for CatalogSources<'_> {
    fn region(&self, key: &str) -> Result<Source> {
        let unavailable = |e: sl_catalog::CatalogError| MixError::SourcesUnavailable(e.to_string());
        let region = self
            .catalog
            .region_by_key(key)
            .map_err(unavailable)?
            .ok_or_else(|| MixError::Invalid(format!("no region {key} in the catalog")))?;
        if region.stale {
            return Err(MixError::Invalid(format!("region {key} is stale; its file changed")));
        }
        Ok(Source {
            hash: region.content_hash,
            sample_rate: region.sample_rate,
            start_frame: region.start_frame,
            end_frame: region.end_frame,
        })
    }

    fn locate(&self, role: &str, source: &Source) -> Result<PathBuf> {
        let unavailable = |e: sl_catalog::CatalogError| MixError::SourcesUnavailable(e.to_string());
        let missing = || MixError::SourceMissing { role: role.to_string(), hash: source.hash.clone() };
        let files = self.catalog.files_by_hash(&source.hash).map_err(unavailable)?;
        let mut failure = None;
        for file in &files {
            let Some(path) = self.catalog.resolve_path(self.config, file) else { continue };
            let name = file.filename.clone();
            match sl_catalog::scan::hash_file(&path) {
                Ok(hash) if hash == source.hash => return Ok(path),
                Ok(_) => {
                    failure = Some(MixError::SourceChanged {
                        role: role.to_string(),
                        hash: source.hash.clone(),
                        file: name,
                    });
                }
                Err(e) => {
                    failure.get_or_insert(MixError::SourceUnreadable {
                        role: role.to_string(),
                        file: name,
                        reason: e.to_string(),
                    });
                }
            }
        }
        if failure.is_none() {
            let mut changed_file = None;
            self.catalog
                .for_each_file(&sl_catalog::FileFilter::default(), |file| {
                    if changed_file.is_none() && file.previous_hash.as_deref() == Some(source.hash.as_str()) {
                        changed_file = Some(file.filename);
                    }
                    Ok(())
                })
                .map_err(unavailable)?;
            if let Some(file) = changed_file {
                failure = Some(MixError::SourceChanged {
                    role: role.to_string(),
                    hash: source.hash.clone(),
                    file,
                });
            }
        }
        Err(failure.unwrap_or_else(missing))
    }
}

/// Sources that open the configured catalog on first use, so commands that
/// never touch a source work without a configuration or a mounted volume.
pub struct ConfiguredSources {
    config_path: Option<PathBuf>,
    opened: OnceCell<std::result::Result<(Config, Catalog), String>>,
}

impl ConfiguredSources {
    pub fn new(config_path: Option<PathBuf>) -> ConfiguredSources {
        ConfiguredSources { config_path, opened: OnceCell::new() }
    }

    fn open(&self) -> Result<CatalogSources<'_>> {
        let opened = self.opened.get_or_init(|| {
            let config = Config::load(self.config_path.as_deref()).map_err(|e| e.to_string())?;
            match config.data_root_state() {
                StoreState::VolumeAbsent => return Err("the data volume is not mounted".to_string()),
                StoreState::Absent => return Err("nothing has been scanned yet".to_string()),
                StoreState::Available => {}
            }
            let catalog = Catalog::open_existing(&config.catalog_path()).map_err(|e| e.to_string())?;
            Ok((config, catalog))
        });
        match opened {
            Ok((config, catalog)) => Ok(CatalogSources { catalog, config }),
            Err(message) => Err(MixError::SourcesUnavailable(message.clone())),
        }
    }
}

impl Sources for ConfiguredSources {
    fn region(&self, key: &str) -> Result<Source> {
        self.open()?.region(key)
    }

    fn locate(&self, role: &str, source: &Source) -> Result<PathBuf> {
        self.open()?.locate(role, source)
    }
}
