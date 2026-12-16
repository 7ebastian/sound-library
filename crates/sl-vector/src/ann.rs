//! Approximate nearest neighbours with USearch, behind the same trait as the
//! exact scan.
//!
//! The exact scan stays the default. An approximate index is worth its build
//! time and its recall loss only once a warm exact scan takes longer than
//! [`EXACT_SCAN_BUDGET_MS`], so one is built and saved next to a generation
//! only after a measurement says so, and it is used only when that file is
//! there. A filter that leaves few rows is always scanned exactly: a graph
//! walk that must skip most of what it visits loses both speed and recall.

use crate::{ExactIndex, Hit, Result, RowSet, Snapshot, VectorError, VectorIndex};
use std::path::{Path, PathBuf};
use usearch::{Index, IndexOptions, MetricKind, ScalarKind};

/// A warm exact scan slower than this is the reason to build an index.
pub const EXACT_SCAN_BUDGET_MS: f64 = 50.0;

/// Filters that keep at most this share of the rows are scanned exactly.
const NARROW_SHARE: usize = 10;

pub struct AnnIndex<'a> {
    index: Index,
    exact: ExactIndex<'a>,
    rows: usize,
}

fn failed(e: impl std::fmt::Display) -> VectorError {
    VectorError::Index(e.to_string())
}

fn empty_index(dim: usize) -> Result<Index> {
    let options = IndexOptions {
        dimensions: dim,
        metric: MetricKind::Cos,
        quantization: ScalarKind::F16,
        ..Default::default()
    };
    Index::new(&options).map_err(failed)
}

/// Where the index of a generation is saved, next to its vectors.
pub fn index_path(dir: &Path, generation: u64) -> PathBuf {
    dir.join(format!("gen-{generation:06}.usearch"))
}

impl<'a> AnnIndex<'a> {
    /// Build an index over every row of a snapshot. Row numbers are the keys.
    pub fn build(snapshot: &'a Snapshot) -> Result<AnnIndex<'a>> {
        let index = empty_index(snapshot.dim())?;
        index.reserve(snapshot.len()).map_err(failed)?;
        for row in 0..snapshot.len() as u32 {
            index.add(row as u64, snapshot.vector(row)).map_err(failed)?;
        }
        Ok(AnnIndex { index, exact: ExactIndex::new(snapshot), rows: snapshot.len() })
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let text = path.to_str().ok_or_else(|| failed("the index path is not valid UTF-8"))?;
        self.index.save(text).map_err(failed)
    }

    /// Read a saved index. It must have been built from this snapshot.
    pub fn open(path: &Path, snapshot: &'a Snapshot) -> Result<AnnIndex<'a>> {
        let index = empty_index(snapshot.dim())?;
        let text = path.to_str().ok_or_else(|| failed("the index path is not valid UTF-8"))?;
        index.load(text).map_err(failed)?;
        if index.size() != snapshot.len() {
            return Err(failed(format!(
                "the saved index holds {} rows and the generation {}",
                index.size(),
                snapshot.len()
            )));
        }
        Ok(AnnIndex { index, exact: ExactIndex::new(snapshot), rows: snapshot.len() })
    }
}

impl VectorIndex for AnnIndex<'_> {
    fn len(&self) -> usize {
        self.rows
    }

    fn dim(&self) -> usize {
        self.exact.dim()
    }

    fn search(&self, query: &[f32], k: usize, eligible: Option<&RowSet>) -> Result<Vec<Hit>> {
        if query.len() != self.dim() {
            return Err(VectorError::Dimension { expected: self.dim(), got: query.len() });
        }
        let matches = match eligible {
            Some(set) if set.len() * NARROW_SHARE <= self.rows => return self.exact.search(query, k, eligible),
            Some(set) => self.index.filtered_search(query, k, |row| set.contains(row as u32)),
            None => self.index.search(query, k),
        }
        .map_err(failed)?;
        // USearch reports cosine distance.
        let mut hits: Vec<Hit> = matches
            .keys
            .iter()
            .zip(&matches.distances)
            .map(|(row, distance)| Hit { row: *row as u32, score: 1.0 - distance })
            .collect();
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.row.cmp(&b.row)));
        Ok(hits)
    }
}
