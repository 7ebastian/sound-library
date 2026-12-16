//! Region vectors: the on-disk shard store, exact and approximate nearest
//! neighbour search behind one trait, and the client for the local embedding
//! worker.
//!
//! This crate knows nothing about the catalog. A vector is tied to its region
//! only by the region's stable key, kept in the shard's sidecar.

pub mod ann;
pub mod exact;
pub mod shard;
pub mod testing;
pub mod worker;

pub use ann::AnnIndex;
pub use exact::{top_k, ExactIndex};
pub use shard::{load, PublishReport, ShardWriter, Snapshot};
pub use worker::{Embeddings, WorkerClient, WorkerError, WorkerInfo, WorkerLauncher};

use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum VectorError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("vector store is damaged: {0}")]
    Corrupt(String),
    #[error(
        "the vectors were made with checkpoint {shard} and the worker runs checkpoint {worker}; \
         vectors from different checkpoints cannot be compared"
    )]
    CheckpointMismatch { shard: String, worker: String },
    #[error("expected vectors of {expected} dimensions, got {got}")]
    Dimension { expected: usize, got: usize },
    #[error("index: {0}")]
    Index(String),
}

pub type Result<T> = std::result::Result<T, VectorError>;

/// The model that produced a set of vectors. Two sets are comparable only
/// when their identities are equal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelIdentity {
    pub model: String,
    /// SHA-256 of the checkpoint file both towers were loaded from.
    pub checkpoint_sha256: String,
    pub dim: usize,
}

impl ModelIdentity {
    /// Refuse to compare vectors from another checkpoint.
    pub fn ensure_matches(&self, worker: &ModelIdentity) -> Result<()> {
        if self.checkpoint_sha256 != worker.checkpoint_sha256 {
            return Err(VectorError::CheckpointMismatch {
                shard: self.checkpoint_sha256.clone(),
                worker: worker.checkpoint_sha256.clone(),
            });
        }
        if self.dim != worker.dim {
            return Err(VectorError::Dimension { expected: self.dim, got: worker.dim });
        }
        Ok(())
    }
}

/// One search result: a row of the index and its cosine similarity.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hit {
    pub row: u32,
    pub score: f32,
}

/// A set of rows that may be returned, used to apply filters before ranking.
#[derive(Debug, Clone, Default)]
pub struct RowSet {
    bits: Vec<u64>,
    count: usize,
}

impl RowSet {
    pub fn new(rows: usize) -> RowSet {
        RowSet { bits: vec![0; rows.div_ceil(64)], count: 0 }
    }

    pub fn insert(&mut self, row: u32) {
        let (word, bit) = (row as usize / 64, row as usize % 64);
        if word >= self.bits.len() {
            self.bits.resize(word + 1, 0);
        }
        if self.bits[word] & (1 << bit) == 0 {
            self.bits[word] |= 1 << bit;
            self.count += 1;
        }
    }

    pub fn contains(&self, row: u32) -> bool {
        let (word, bit) = (row as usize / 64, row as usize % 64);
        self.bits.get(word).is_some_and(|w| w & (1 << bit) != 0)
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.bits.iter().enumerate().flat_map(|(w, word)| {
            let mut rest = *word;
            std::iter::from_fn(move || {
                if rest == 0 {
                    return None;
                }
                let bit = rest.trailing_zeros();
                rest &= rest - 1;
                Some((w * 64) as u32 + bit)
            })
        })
    }
}

/// Nearest neighbour search by cosine similarity. The exact scan and the
/// approximate index both implement it, so either can serve a query.
pub trait VectorIndex {
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn dim(&self) -> usize;
    /// The `k` rows most similar to `query`, best first. With `eligible`, only
    /// rows in the set are considered.
    fn search(&self, query: &[f32], k: usize, eligible: Option<&RowSet>) -> Result<Vec<Hit>>;
}
