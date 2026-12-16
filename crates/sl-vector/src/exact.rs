//! Exact nearest neighbours: one dot product per row. Rows and queries are
//! unit length, so the dot product is the cosine similarity. This scan is the
//! baseline every approximate index is checked against.

use crate::{Hit, Result, RowSet, Snapshot, VectorError, VectorIndex};
use std::cmp::Ordering;
use std::collections::BinaryHeap;

/// Below this many multiply-adds a scan finishes before threads would start.
const PARALLEL_WORK: usize = 8_000_000;
const MAX_THREADS: usize = 8;

pub struct ExactIndex<'a> {
    vectors: &'a [f32],
    dim: usize,
}

/// Dot product in eight independent lanes, which the compiler turns into
/// vector instructions.
#[inline]
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut lanes = [0.0f32; 8];
    let (a8, a_rest) = a.split_at(a.len() - a.len() % 8);
    let (b8, b_rest) = b.split_at(b.len() - b.len() % 8);
    for (x, y) in a8.chunks_exact(8).zip(b8.chunks_exact(8)) {
        for i in 0..8 {
            lanes[i] += x[i] * y[i];
        }
    }
    let tail: f32 = a_rest.iter().zip(b_rest).map(|(x, y)| x * y).sum();
    lanes.iter().sum::<f32>() + tail
}

/// Scale a vector to unit length.
pub fn unit(v: &[f32]) -> Vec<f32> {
    let norm = dot(v, v).sqrt();
    if norm > 0.0 {
        v.iter().map(|x| x / norm).collect()
    } else {
        v.to_vec()
    }
}

/// Orders hits worst first, so a max-heap keeps the best `k` by evicting its top.
struct Worst(Hit);

impl PartialEq for Worst {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Worst {}
impl PartialOrd for Worst {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Worst {
    fn cmp(&self, other: &Self) -> Ordering {
        // Lower score is worse; among equal scores the higher row is worse.
        other.0.score.total_cmp(&self.0.score).then(self.0.row.cmp(&other.0.row))
    }
}

/// The best `k` of a stream of hits, best first. Ties go to the lower row,
/// so the same input always gives the same order.
pub fn top_k(scored: impl Iterator<Item = Hit>, k: usize) -> Vec<Hit> {
    if k == 0 {
        return Vec::new();
    }
    let mut heap: BinaryHeap<Worst> = BinaryHeap::with_capacity(k + 1);
    for hit in scored {
        if heap.len() < k {
            heap.push(Worst(hit));
        } else if let Some(worst) = heap.peek() {
            if Worst(hit) < *worst {
                heap.pop();
                heap.push(Worst(hit));
            }
        }
    }
    let mut out: Vec<Hit> = heap.into_iter().map(|w| w.0).collect();
    out.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.row.cmp(&b.row)));
    out
}

impl<'a> ExactIndex<'a> {
    pub fn new(snapshot: &'a Snapshot) -> ExactIndex<'a> {
        ExactIndex { vectors: snapshot.vectors(), dim: snapshot.dim() }
    }

    fn row(&self, row: u32) -> &[f32] {
        &self.vectors[row as usize * self.dim..(row as usize + 1) * self.dim]
    }

    /// Cosine similarity of one row to a unit-length query.
    pub fn score(&self, query: &[f32], row: u32) -> f32 {
        dot(self.row(row), query)
    }

    /// The best `k` among `rows`.
    fn scan(&self, query: &[f32], k: usize, rows: impl Iterator<Item = u32>) -> Vec<Hit> {
        top_k(rows.map(|row| Hit { row, score: self.score(query, row) }), k)
    }
}

impl VectorIndex for ExactIndex<'_> {
    fn len(&self) -> usize {
        self.vectors.len() / self.dim.max(1)
    }

    fn dim(&self) -> usize {
        self.dim
    }

    fn search(&self, query: &[f32], k: usize, eligible: Option<&RowSet>) -> Result<Vec<Hit>> {
        if query.len() != self.dim {
            return Err(VectorError::Dimension { expected: self.dim, got: query.len() });
        }
        let query = unit(query);
        let rows = self.len();
        let candidates: Option<Vec<u32>> = eligible.map(|set| set.iter().filter(|r| (*r as usize) < rows).collect());
        let work = candidates.as_ref().map_or(rows, Vec::len) * self.dim;
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(MAX_THREADS);
        if work < PARALLEL_WORK || threads < 2 {
            return Ok(match &candidates {
                Some(list) => self.scan(&query, k, list.iter().copied()),
                None => self.scan(&query, k, 0..rows as u32),
            });
        }
        // Each thread keeps the best `k` of its share; the shares are merged.
        let query = &query;
        let partial: Vec<Vec<Hit>> = std::thread::scope(|scope| {
            let handles: Vec<_> = match &candidates {
                Some(list) => list
                    .chunks(list.len().div_ceil(threads))
                    .map(|chunk| scope.spawn(move || self.scan(query, k, chunk.iter().copied())))
                    .collect(),
                None => {
                    let step = rows.div_ceil(threads);
                    (0..threads)
                        .map(|t| {
                            let range = (t * step).min(rows) as u32..((t + 1) * step).min(rows) as u32;
                            scope.spawn(move || self.scan(query, k, range))
                        })
                        .collect()
                }
            };
            handles.into_iter().map(|h| h.join().expect("scan thread")).collect()
        });
        Ok(top_k(partial.into_iter().flatten(), k))
    }
}
