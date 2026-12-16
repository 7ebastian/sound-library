//! `sound-library bench`: per-stage latency and recall measurements (R9, KTD5).
//!
//! Measures:
//! 1. Lexical FTS5 search latency via `Catalog::open_settled`.
//! 2. Exact f16 vector scan vs USearch ANN latency and Recall@10 (unfiltered
//!    and 10% selective filter) on real library shards.
//! 3. Warm text embedding latency against the local worker.
//! 4. Optional `--scale-vectors <N>` synthetic f16 benchmark reported clearly
//!    separate from real library measurements.

use crate::context::{short_prefix, Context};
use half::f16;
use half::slice::HalfFloatSliceExt;
use serde::Serialize;
use serde_json::{json, Value};
use sl_catalog::{Catalog, FileFilter, MatchMode};
use sl_core::{exit, Config, Envelope, StoreState, Timings};
use sl_vector::ann::EXACT_SCAN_BUDGET_MS;
use sl_vector::exact::{dot, top_k, unit};
use sl_vector::{AnnIndex, ExactIndex, Hit, RowSet, Snapshot, VectorIndex};
use std::collections::HashSet;
use std::time::Instant;
use usearch::{Index, IndexOptions, MetricKind, ScalarKind};

const DEFAULT_ITERATIONS: usize = 200;
const DEFAULT_WARMUP: usize = 10;
const RECALL_K: usize = 10;
const NARROW_SHARE: usize = 10;
const SCALE_CENTRES: usize = 64;
const MAX_THREADS: usize = 8;
const PARALLEL_WORK: usize = 4_000_000;

const FALLBACK_TERMS: &[&str] = &[
    "water",
    "spray",
    "whirlpool",
    "calm",
    "sea",
    "laps",
    "drip",
    "whoosh",
    "underwater",
    "splash",
    "stream",
    "turbulent",
    "wash",
    "bubble",
    "surf",
    "flow",
];

const TEXT_EMBED_PROBES: &[&str] = &[
    "calm water flowing gently past glass",
    "fine bright water spray in air",
    "deep muffled underwater whoosh",
    "steady churning small whirlpool",
    "soft sea laps on smooth stones",
    "heavy crashing ocean wave impact",
    "rapid water droplets dripping in a cave",
    "narrow ribbon of smooth wake",
    "fizzy white water foam hissing",
    "submerged low frequency current rumble",
];

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Measured iterations per search class after warmup.
    #[arg(long, default_value_t = DEFAULT_ITERATIONS, value_name = "N")]
    pub iterations: usize,

    /// Warmup iterations before timing starts.
    #[arg(long, default_value_t = DEFAULT_WARMUP, value_name = "N")]
    pub warmup: usize,

    /// Restrict real library vector benchmark to one library id.
    #[arg(long, value_name = "ID")]
    pub library: Option<String>,

    /// Start the embedding worker if not already running to time warm text embedding.
    #[arg(long)]
    pub start_worker: bool,

    /// Run an isolated synthetic f16 vector scale benchmark with N vectors.
    #[arg(long, value_name = "N")]
    pub scale_vectors: Option<usize>,

    /// Vector dimension for `--scale-vectors`.
    #[arg(long, default_value_t = 512, value_name = "D")]
    pub scale_dim: usize,

    /// Query iterations for `--scale-vectors` (defaults to `--iterations`).
    #[arg(long, value_name = "N")]
    pub scale_queries: Option<usize>,

    /// Skip real library benchmarks (useful with `--scale-vectors`).
    #[arg(long)]
    pub skip_real: bool,
}

#[derive(Debug, Clone, Serialize)]
struct LatencyStats {
    iterations: usize,
    min_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    max_ms: f64,
    mean_ms: f64,
}

impl LatencyStats {
    fn from_samples(mut samples_ms: Vec<f64>) -> Self {
        if samples_ms.is_empty() {
            return LatencyStats {
                iterations: 0,
                min_ms: 0.0,
                p50_ms: 0.0,
                p95_ms: 0.0,
                p99_ms: 0.0,
                max_ms: 0.0,
                mean_ms: 0.0,
            };
        }
        samples_ms.sort_by(|a, b| a.total_cmp(b));
        let n = samples_ms.len();
        let pct = |p: f64| -> f64 {
            let idx = ((p * n as f64).ceil() as usize).saturating_sub(1).min(n - 1);
            round3(samples_ms[idx])
        };
        let mean = samples_ms.iter().sum::<f64>() / n as f64;
        LatencyStats {
            iterations: n,
            min_ms: round3(samples_ms[0]),
            p50_ms: pct(0.50),
            p95_ms: pct(0.95),
            p99_ms: pct(0.99),
            max_ms: round3(samples_ms[n - 1]),
            mean_ms: round3(mean),
        }
    }
}

pub fn run(ctx: &Context, args: &Args) -> Envelope {
    let mut timings = Timings::new();
    let iterations = args.iterations.max(1);
    let warmup = args.warmup;
    let mut env = Envelope::new("bench");

    let config_res = Config::load(ctx.config_path.as_deref());
    let config = match config_res {
        Ok(c) => Some(c),
        Err(e) => {
            if args.scale_vectors.is_some() && args.skip_real {
                None
            } else if args.scale_vectors.is_some() {
                env.degrade("config", e.code(), Some(e.to_string()));
                None
            } else {
                let mut fail = Envelope::failure("bench", e.code(), e.to_string(), exit::ERROR);
                fail.set_timings(&timings);
                return fail;
            }
        }
    };

    if let (Some(c), Some(lib_id)) = (&config, &args.library) {
        if c.library(lib_id).is_none() {
            let mut fail = Envelope::failure(
                "bench",
                "unknown_library",
                "no library with that id is configured",
                exit::USAGE,
            );
            fail.set_timings(&timings);
            return fail;
        }
    }

    let real_library = if args.skip_real {
        json!({ "status": "skipped" })
    } else if let Some(cfg) = &config {
        run_real_bench(ctx, cfg, args, iterations, warmup, &mut timings, &mut env)
    } else {
        json!({ "status": "unavailable", "reason": "config_missing" })
    };

    let synthetic_scale = match args.scale_vectors {
        Some(0) => {
            let mut fail = Envelope::failure(
                "bench",
                "invalid_request",
                "--scale-vectors must be at least 1",
                exit::USAGE,
            );
            fail.set_timings(&timings);
            return fail;
        }
        Some(n) => {
            let dim = args.scale_dim.max(4);
            let q_iters = args.scale_queries.unwrap_or(iterations).max(1);
            match run_synthetic_scale(n, dim, q_iters, warmup, &mut timings) {
                Ok(v) => Some(v),
                Err(msg) => {
                    let mut fail = Envelope::failure("bench", "scale_bench_failed", msg, exit::ERROR);
                    fail.set_timings(&timings);
                    return fail;
                }
            }
        }
        None => None,
    };

    let mut report = json!({
        "ktd5_exact_budget_ms": EXACT_SCAN_BUDGET_MS,
        "iterations": iterations,
        "warmup": warmup,
        "real_library": real_library,
    });
    if let Some(scale) = synthetic_scale {
        report["synthetic_scale"] = scale;
    }

    env.results.push(report);
    env.set_timings(&timings);
    env
}

fn run_real_bench(
    ctx: &Context,
    config: &Config,
    args: &Args,
    iterations: usize,
    warmup: usize,
    timings: &mut Timings,
    env: &mut Envelope,
) -> Value {
    // 1. Lexical search latency via Catalog::open_settled.
    let lexical = match config.data_root_state() {
        StoreState::VolumeAbsent => {
            env.degrade("catalog", "volume_absent", Some("the data volume is not mounted".into()));
            json!({ "status": "unavailable", "reason": "volume_absent" })
        }
        _ if !config.catalog_path().is_file() => {
            env.degrade("catalog", "uninitialized", Some("nothing has been scanned yet".into()));
            json!({ "status": "unavailable", "reason": "uninitialized" })
        }
        _ => {
            let open_t = Instant::now();
            match Catalog::open_settled(&config.catalog_path()) {
                Ok(catalog) => {
                    let open_ms = open_t.elapsed().as_secs_f64() * 1000.0;
                    timings.add("catalog_open", open_ms);
                    env.coverage = catalog.coverage().ok();
                    let terms = collect_lexical_terms(&catalog);
                    let stats = timings.stage("lexical_bench", || {
                        for i in 0..warmup {
                            let q = &terms[i % terms.len()];
                            let _ = catalog.search_text(q, MatchMode::All, 10, 0);
                        }
                        let mut samples = Vec::with_capacity(iterations);
                        for i in 0..iterations {
                            let q = &terms[i % terms.len()];
                            let t = Instant::now();
                            let _ = catalog.search_text(q, MatchMode::All, 10, 0);
                            samples.push(t.elapsed().as_secs_f64() * 1000.0);
                        }
                        LatencyStats::from_samples(samples)
                    });
                    json!({
                        "status": "available",
                        "open_mode": "settled",
                        "catalog_open_ms": round3(open_ms),
                        "query_pool_size": terms.len(),
                        "latency_ms": stats,
                    })
                }
                Err(e) => {
                    env.degrade("catalog", "open_failed", Some(e.to_string()));
                    json!({ "status": "unavailable", "reason": "open_failed" })
                }
            }
        }
    };

    // 2. Real library vector shards: exact vs USearch ANN + Recall@10.
    let mut shards_report = Vec::new();
    let targets: Vec<&str> = match &args.library {
        Some(id) => vec![id.as_str()],
        None => config.libraries.iter().map(|l| l.id.as_str()).collect(),
    };
    if config.data_root_state() != StoreState::VolumeAbsent {
        for lib_id in targets {
            let shard_dir = sl_query::library_shard_dir(config, lib_id);
            match sl_vector::load(&shard_dir) {
                Ok(Some(snapshot)) if !snapshot.is_empty() => {
                    let bench = timings.stage(&format!("vector_bench:{lib_id}"), || {
                        bench_real_snapshot(lib_id, &snapshot, iterations, warmup)
                    });
                    shards_report.push(bench);
                }
                Ok(Some(_)) | Ok(None) => {
                    shards_report.push(json!({
                        "library": lib_id,
                        "status": "uninitialized",
                        "vectors": 0,
                    }));
                }
                Err(e) => {
                    env.degrade(format!("vectors:{lib_id}"), "corrupt", Some(e.to_string()));
                    shards_report.push(json!({
                        "library": lib_id,
                        "status": "corrupt",
                    }));
                }
            }
        }
    }

    // 3. Warm text embedding latency.
    let launcher = ctx.worker_launcher(config);
    let worker_client = if args.start_worker {
        timings.stage("worker_connect", || launcher.connect_or_start())
    } else {
        timings.stage("worker_connect", || launcher.connect())
    };
    let text_embed = match worker_client {
        Ok(mut client) => match client.info() {
            Ok(info) => {
                let stats = timings.stage("text_embed_bench", || {
                    for i in 0..warmup.min(10) {
                        let q = TEXT_EMBED_PROBES[i % TEXT_EMBED_PROBES.len()];
                        let _ = client.embed_text(&[q]);
                    }
                    let mut samples = Vec::with_capacity(iterations);
                    for i in 0..iterations {
                        let q = TEXT_EMBED_PROBES[i % TEXT_EMBED_PROBES.len()];
                        let t = Instant::now();
                        if client.embed_text(&[q]).is_ok() {
                            samples.push(t.elapsed().as_secs_f64() * 1000.0);
                        }
                    }
                    LatencyStats::from_samples(samples)
                });
                json!({
                    "status": "available",
                    "model": info.identity.model,
                    "device": info.device,
                    "dim": info.identity.dim,
                    "checkpoint_prefix": short_prefix(&info.identity.checkpoint_sha256),
                    "latency_ms": stats,
                })
            }
            Err(e) => {
                env.degrade("worker", "info_failed", Some(e.to_string()));
                json!({ "status": "unavailable", "reason": "info_failed" })
            }
        },
        Err(e) => {
            env.degrade("worker", "not_running", Some(e.to_string()));
            json!({
                "status": "unavailable",
                "reason": "not_running",
                "hint": "pass --start-worker or start the embedding worker first",
            })
        }
    };

    json!({
        "lexical": lexical,
        "vector_shards": shards_report,
        "text_embed": text_embed,
    })
}

fn collect_lexical_terms(catalog: &Catalog) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut terms = Vec::new();
    let filter = FileFilter { limit: Some(256), ..FileFilter::default() };
    if let Ok(files) = catalog.files(&filter) {
        for f in files {
            for field in [f.fx_name.as_deref(), f.description.as_deref(), f.keywords.as_deref(), f.category.as_deref()] {
                let Some(text) = field else { continue };
                for raw in text.split(|c: char| !c.is_alphanumeric()) {
                    let w = raw.to_ascii_lowercase();
                    if w.len() >= 3 && w.chars().any(|c| c.is_ascii_alphabetic()) && seen.insert(w.clone()) {
                        terms.push(w);
                        if terms.len() >= 32 {
                            return terms;
                        }
                    }
                }
            }
        }
    }
    if terms.is_empty() {
        FALLBACK_TERMS.iter().map(|s| (*s).to_string()).collect()
    } else {
        terms
    }
}

fn bench_real_snapshot(library_id: &str, snapshot: &Snapshot, iterations: usize, warmup: usize) -> Value {
    let n = snapshot.len();
    let dim = snapshot.dim();
    let k = RECALL_K.min(n);

    // Deterministic queries derived from evenly-spaced shard rows + small noise.
    let mut rng = Lcg(0x51a7_cafe_1234_5678);
    let q_pool_len = iterations.min(64).max(1);
    let queries: Vec<Vec<f32>> = (0..q_pool_len)
        .map(|i| {
            let row = ((i * n) / q_pool_len) as u32;
            let base = snapshot.vector(row);
            let perturbed: Vec<f32> = base.iter().map(|x| x + 0.08 * rng.next()).collect();
            unit(&perturbed)
        })
        .collect();

    let exact = ExactIndex::new(snapshot);
    let build_t = Instant::now();
    let ann = AnnIndex::build(snapshot);
    let ann_build_ms = build_t.elapsed().as_secs_f64() * 1000.0;

    let mut filter_10 = RowSet::new(n);
    for row in (0..n as u32).step_by(10) {
        filter_10.insert(row);
    }
    if filter_10.is_empty() && n > 0 {
        filter_10.insert(0);
    }

    let unfiltered = match &ann {
        Ok(ann_idx) => measure_index_pair(&exact, ann_idx, &queries, k, None, iterations, warmup),
        Err(e) => json!({ "error": e.to_string() }),
    };
    let filtered_10pct = match &ann {
        Ok(ann_idx) => measure_index_pair(&exact, ann_idx, &queries, k, Some(&filter_10), iterations, warmup),
        Err(e) => json!({ "error": e.to_string() }),
    };

    let exact_p95 = unfiltered
        .get("exact_ms")
        .and_then(|v| v.get("p95_ms"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let exceeds_budget = exact_p95 > EXACT_SCAN_BUDGET_MS;

    json!({
        "library": library_id,
        "status": "available",
        "generation": snapshot.generation,
        "vectors": n,
        "dim": dim,
        "f16_bytes": n * dim * 2,
        "model": snapshot.identity.model,
        "checkpoint_prefix": short_prefix(&snapshot.identity.checkpoint_sha256),
        "ann_build_ms": round3(ann_build_ms),
        "unfiltered": unfiltered,
        "filter_10pct": filtered_10pct,
        "exceeds_ktd5_budget": exceeds_budget,
        "recommendation": if exceeds_budget { "build_usearch_ann" } else { "use_exact" },
    })
}

fn measure_index_pair(
    exact: &ExactIndex<'_>,
    ann: &AnnIndex<'_>,
    queries: &[Vec<f32>],
    k: usize,
    eligible: Option<&RowSet>,
    iterations: usize,
    warmup: usize,
) -> Value {
    for i in 0..warmup {
        let q = &queries[i % queries.len()];
        let _ = exact.search(q, k, eligible);
        let _ = ann.search(q, k, eligible);
    }
    let mut exact_ms = Vec::with_capacity(iterations);
    let mut ann_ms = Vec::with_capacity(iterations);
    let mut recalls = Vec::with_capacity(iterations);

    for i in 0..iterations {
        let q = &queries[i % queries.len()];
        let t0 = Instant::now();
        let ex_hits = exact.search(q, k, eligible).unwrap_or_default();
        exact_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

        let t1 = Instant::now();
        let an_hits = ann.search(q, k, eligible).unwrap_or_default();
        ann_ms.push(t1.elapsed().as_secs_f64() * 1000.0);

        recalls.push(recall_at_k(&ex_hits, &an_hits));
    }

    let mean_recall = if recalls.is_empty() {
        1.0
    } else {
        recalls.iter().sum::<f64>() / recalls.len() as f64
    };
    let min_recall = recalls.iter().copied().fold(1.0f64, f64::min);

    json!({
        "k": k,
        "eligible_rows": eligible.map(|s| s.len()),
        "exact_ms": LatencyStats::from_samples(exact_ms),
        "ann_ms": LatencyStats::from_samples(ann_ms),
        "recall_at_k_mean": round4(mean_recall),
        "recall_at_k_min": round4(min_recall),
    })
}

/// Synthetic f16 vector scale benchmark kept strictly separate from real
/// library metrics. Stores vectors as f16 (2 bytes/element) in RAM so 1M–5M
/// vectors stay within the KTD5 memory budget with zero disk writes.
fn run_synthetic_scale(
    n: usize,
    dim: usize,
    iterations: usize,
    warmup: usize,
    timings: &mut Timings,
) -> Result<Value, String> {
    let k = RECALL_K.min(n);

    // Generate deterministic clustered unit vectors in f16 (2 bytes/element).
    let (vectors_f16, queries) = timings.stage("scale_generate", || {
        let mut rng = Lcg(0xdead_beef_9876_5432);
        let centres: Vec<Vec<f32>> = (0..SCALE_CENTRES)
            .map(|_| unit(&(0..dim).map(|_| rng.next()).collect::<Vec<f32>>()))
            .collect();

        let mut buf: Vec<f16> = vec![f16::ZERO; n * dim];
        let threads = std::thread::available_parallelism()
            .map(|t| t.get())
            .unwrap_or(1)
            .min(MAX_THREADS);
        let rows_per_thread = n.div_ceil(threads);
        std::thread::scope(|scope| {
            let centres_ref = &centres;
            for (t, chunk) in buf.chunks_mut(rows_per_thread * dim).enumerate() {
                let row_start = t * rows_per_thread;
                scope.spawn(move || {
                    let mut trng = Lcg(0x1357_9bdf_u64
                        .wrapping_add((t as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15)));
                    let mut tmp = vec![0.0f32; dim];
                    for (local_i, row_slice) in chunk.chunks_exact_mut(dim).enumerate() {
                        let global_i = row_start + local_i;
                        let c = &centres_ref[global_i % centres_ref.len()];
                        let mut norm_sq = 0.0f32;
                        for d in 0..dim {
                            let val = c[d] + 0.35 * trng.next();
                            tmp[d] = val;
                            norm_sq += val * val;
                        }
                        let inv = if norm_sq > 0.0 { 1.0 / norm_sq.sqrt() } else { 1.0 };
                        for d in 0..dim {
                            row_slice[d] = f16::from_f32(tmp[d] * inv);
                        }
                    }
                });
            }
        });

        let q_pool = iterations.min(64).max(1);
        let mut qrng = Lcg(0xfeed_face_2468_ace0);
        let mut qvecs = Vec::with_capacity(q_pool);
        let mut row_f32 = vec![0.0f32; dim];
        for i in 0..q_pool {
            let row = (i * n) / q_pool;
            buf[row * dim..(row + 1) * dim].convert_to_f32_slice(&mut row_f32);
            let perturbed: Vec<f32> = row_f32.iter().map(|x| x + 0.08 * qrng.next()).collect();
            qvecs.push(unit(&perturbed));
        }
        (buf, qvecs)
    });

    // Build USearch F16 cosine index.
    let build_t = Instant::now();
    let options = IndexOptions {
        dimensions: dim,
        metric: MetricKind::Cos,
        quantization: ScalarKind::F16,
        ..Default::default()
    };
    let index = Index::new(&options).map_err(|e| format!("usearch init: {e}"))?;
    index.reserve(n).map_err(|e| format!("usearch reserve: {e}"))?;
    let mut row_f32 = vec![0.0f32; dim];
    for row in 0..n {
        vectors_f16[row * dim..(row + 1) * dim].convert_to_f32_slice(&mut row_f32);
        index
            .add(row as u64, &row_f32)
            .map_err(|e| format!("usearch add row {row}: {e}"))?;
    }
    let ann_build_ms = build_t.elapsed().as_secs_f64() * 1000.0;
    timings.add("scale_ann_build", ann_build_ms);

    // Broad filter: 25% of rows (exercises USearch filtered_search).
    let mut broad_set = RowSet::new(n);
    for row in (0..n as u32).step_by(4) {
        broad_set.insert(row);
    }
    if broad_set.is_empty() && n > 0 {
        broad_set.insert(0);
    }

    // Narrow filter: 10% of rows (exercises AnnIndex narrow-filter exact fallback).
    let mut narrow_set = RowSet::new(n);
    for row in (0..n as u32).step_by(10) {
        narrow_set.insert(row);
    }
    if narrow_set.is_empty() && n > 0 {
        narrow_set.insert(0);
    }

    let unfiltered = timings.stage("scale_unfiltered", || {
        measure_scale_regime(&vectors_f16, dim, n, &index, &queries, k, None, iterations, warmup)
    })?;
    let broad_25pct = timings.stage("scale_broad_25pct", || {
        measure_scale_regime(
            &vectors_f16,
            dim,
            n,
            &index,
            &queries,
            k,
            Some(&broad_set),
            iterations,
            warmup,
        )
    })?;
    let narrow_10pct = timings.stage("scale_narrow_10pct", || {
        measure_scale_regime(
            &vectors_f16,
            dim,
            n,
            &index,
            &queries,
            k,
            Some(&narrow_set),
            iterations,
            warmup,
        )
    })?;

    let exact_p95 = unfiltered
        .get("exact_ms")
        .and_then(|v| v.get("p95_ms"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let exceeds_budget = exact_p95 > EXACT_SCAN_BUDGET_MS;

    Ok(json!({
        "synthetic": true,
        "vectors": n,
        "dim": dim,
        "f16_bytes": (n as u64) * (dim as u64) * 2,
        "usearch_memory_bytes": index.memory_usage(),
        "ann_build_ms": round3(ann_build_ms),
        "unfiltered": unfiltered,
        "broad_filter_25pct": broad_25pct,
        "narrow_filter_10pct": narrow_10pct,
        "exceeds_ktd5_budget": exceeds_budget,
        "recommendation": if exceeds_budget { "build_usearch_ann" } else { "use_exact" },
    }))
}

#[allow(clippy::too_many_arguments)]
fn measure_scale_regime(
    vectors_f16: &[f16],
    dim: usize,
    n: usize,
    index: &Index,
    queries: &[Vec<f32>],
    k: usize,
    eligible: Option<&RowSet>,
    iterations: usize,
    warmup: usize,
) -> Result<Value, String> {
    let uses_exact_fallback = eligible.is_some_and(|set| set.len() * NARROW_SHARE <= n);
    let candidate_rows: Option<Vec<u32>> = eligible.map(|set| set.iter().collect());

    let run_ann = |q: &[f32]| -> Result<Vec<Hit>, String> {
        if uses_exact_fallback {
            return Ok(exact_scan_f16(vectors_f16, dim, n, q, k, candidate_rows.as_deref()));
        }
        let matches = match eligible {
            Some(set) => index
                .filtered_search(q, k, |row| set.contains(row as u32))
                .map_err(|e| format!("usearch filtered_search: {e}"))?,
            None => index
                .search(q, k)
                .map_err(|e| format!("usearch search: {e}"))?,
        };
        let mut hits: Vec<Hit> = matches
            .keys
            .iter()
            .zip(&matches.distances)
            .map(|(row, dist)| Hit { row: *row as u32, score: 1.0 - dist })
            .collect();
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.row.cmp(&b.row)));
        Ok(hits)
    };

    for i in 0..warmup.min(10) {
        let q = &queries[i % queries.len()];
        let _ = exact_scan_f16(vectors_f16, dim, n, q, k, candidate_rows.as_deref());
        let _ = run_ann(q)?;
    }

    let mut exact_ms = Vec::with_capacity(iterations);
    let mut ann_ms = Vec::with_capacity(iterations);
    let mut recalls = Vec::with_capacity(iterations);

    for i in 0..iterations {
        let q = &queries[i % queries.len()];
        let t0 = Instant::now();
        let ex_hits = exact_scan_f16(vectors_f16, dim, n, q, k, candidate_rows.as_deref());
        exact_ms.push(t0.elapsed().as_secs_f64() * 1000.0);

        let t1 = Instant::now();
        let an_hits = run_ann(q)?;
        ann_ms.push(t1.elapsed().as_secs_f64() * 1000.0);

        recalls.push(recall_at_k(&ex_hits, &an_hits));
    }

    let mean_recall = if recalls.is_empty() {
        1.0
    } else {
        recalls.iter().sum::<f64>() / recalls.len() as f64
    };
    let min_recall = recalls.iter().copied().fold(1.0f64, f64::min);

    Ok(json!({
        "k": k,
        "eligible_rows": eligible.map(|s| s.len()),
        "used_exact_fallback": uses_exact_fallback,
        "exact_ms": LatencyStats::from_samples(exact_ms),
        "ann_ms": LatencyStats::from_samples(ann_ms),
        "recall_at_k_mean": round4(mean_recall),
        "recall_at_k_min": round4(min_recall),
    }))
}

fn exact_scan_f16(
    vectors_f16: &[f16],
    dim: usize,
    n: usize,
    query: &[f32],
    k: usize,
    candidates: Option<&[u32]>,
) -> Vec<Hit> {
    let scan_slice = |rows: &[u32]| -> Vec<Hit> {
        let mut tmp = vec![0.0f32; dim];
        top_k(
            rows.iter().map(|&row| {
                let start = row as usize * dim;
                vectors_f16[start..start + dim].convert_to_f32_slice(&mut tmp);
                Hit { row, score: dot(&tmp, query) }
            }),
            k,
        )
    };
    let scan_range = |start_row: usize, end_row: usize| -> Vec<Hit> {
        let mut tmp = vec![0.0f32; dim];
        top_k(
            (start_row..end_row).map(|row| {
                let start = row * dim;
                vectors_f16[start..start + dim].convert_to_f32_slice(&mut tmp);
                Hit { row: row as u32, score: dot(&tmp, query) }
            }),
            k,
        )
    };

    let work = candidates.map_or(n, <[u32]>::len) * dim;
    let threads = std::thread::available_parallelism()
        .map(|t| t.get())
        .unwrap_or(1)
        .min(MAX_THREADS);
    if work < PARALLEL_WORK || threads < 2 {
        return match candidates {
            Some(list) => scan_slice(list),
            None => scan_range(0, n),
        };
    }

    let partial: Vec<Vec<Hit>> = std::thread::scope(|scope| {
        let handles: Vec<_> = match candidates {
            Some(list) => list
                .chunks(list.len().div_ceil(threads))
                .map(|chunk| scope.spawn(move || scan_slice(chunk)))
                .collect(),
            None => {
                let step = n.div_ceil(threads);
                (0..threads)
                    .map(|t| {
                        let lo = (t * step).min(n);
                        let hi = ((t + 1) * step).min(n);
                        scope.spawn(move || scan_range(lo, hi))
                    })
                    .collect()
            }
        };
        handles.into_iter().map(|h| h.join().expect("bench scan thread")).collect()
    });
    top_k(partial.into_iter().flatten(), k)
}

fn recall_at_k(exact: &[Hit], approx: &[Hit]) -> f64 {
    if exact.is_empty() {
        return 1.0;
    }
    let truth: HashSet<u32> = exact.iter().map(|h| h.row).collect();
    let matched = approx.iter().filter(|h| truth.contains(&h.row)).count();
    matched as f64 / truth.len() as f64
}

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 40) as f32 / (1u64 << 23) as f32) - 1.0
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn round4(v: f64) -> f64 {
    (v * 10000.0).round() / 10000.0
}
