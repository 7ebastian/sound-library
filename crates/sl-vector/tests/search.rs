//! Shards, exact and approximate search, and the worker client, proved at
//! the crate boundary with synthetic vectors and a fake worker on a socket in
//! a temporary folder.

use sl_vector::testing::{FakeModel, FakeWorker};
use sl_vector::{
    load, AnnIndex, ExactIndex, ModelIdentity, RowSet, ShardWriter, VectorError, VectorIndex,
    WorkerClient, WorkerError, WorkerLauncher,
};
use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

const DIM: usize = 64;

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 40) as f32 / (1u64 << 23) as f32) - 1.0
    }
}

fn unit(mut v: Vec<f32>) -> Vec<f32> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.iter_mut().for_each(|x| *x /= norm);
    v
}

/// `count` unit vectors gathered around a few centres, like takes of one sound.
fn clustered(count: usize, seed: u64) -> Vec<Vec<f32>> {
    let mut rng = Lcg(seed);
    let centres: Vec<Vec<f32>> = (0..40).map(|_| (0..DIM).map(|_| rng.next()).collect()).collect();
    (0..count)
        .map(|i| {
            let c = &centres[i % centres.len()];
            unit(c.iter().map(|x| x + 0.35 * rng.next()).collect())
        })
        .collect()
}

fn identity(checkpoint: &str) -> ModelIdentity {
    ModelIdentity { model: "fixture/model".into(), checkpoint_sha256: checkpoint.into(), dim: DIM }
}

fn key(i: usize) -> String {
    format!("{:016x}:w:{}-{}", i as u64 * 7919, i * 100, i * 100 + 100)
}

fn append(writer: &mut ShardWriter, rows: std::ops::Range<usize>, vectors: &[Vec<f32>]) -> usize {
    let keys: Vec<String> = rows.clone().map(key).collect();
    let flat: Vec<f32> = rows.flat_map(|i| vectors[i].iter().copied()).collect();
    writer.append(&keys, &flat).unwrap()
}

fn publish(dir: &Path, rows: std::ops::Range<usize>, vectors: &[Vec<f32>]) {
    let mut writer = ShardWriter::open(dir, &identity("aaa")).unwrap();
    append(&mut writer, rows, vectors);
    writer.publish().unwrap();
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// Best `k` rows by brute force in the test, for comparison.
fn brute(vectors: &[Vec<f32>], query: &[f32], k: usize, allow: impl Fn(usize) -> bool) -> Vec<u32> {
    let mut scored: Vec<(f32, u32)> = vectors
        .iter()
        .enumerate()
        .filter(|(i, _)| allow(*i))
        .map(|(i, v)| (cosine(v, query), i as u32))
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.into_iter().take(k).map(|(_, i)| i).collect()
}

#[test]
fn exact_search_returns_the_known_nearest_neighbour() {
    let dir = tempfile::tempdir().unwrap();
    let vectors = clustered(600, 3);
    publish(dir.path(), 0..600, &vectors);
    let snapshot = load(dir.path()).unwrap().expect("a published generation");
    assert_eq!(snapshot.len(), 600);
    assert_eq!(snapshot.dim(), DIM);
    assert_eq!(snapshot.keys[417], key(417));

    let index = ExactIndex::new(&snapshot);
    let mut rng = Lcg(99);
    let query = unit(vectors[417].iter().map(|x| x + 0.02 * rng.next()).collect());
    let hits = index.search(&query, 10, None).unwrap();
    assert_eq!(hits[0].row, 417);
    assert!(hits[0].score > 0.99, "{}", hits[0].score);
    assert!(hits.windows(2).all(|w| w[0].score >= w[1].score), "hits are not ordered");
    // Half precision changes scores by far less than the gap between neighbours.
    let want = brute(&vectors, &query, 10, |_| true);
    assert_eq!(hits.iter().map(|h| h.row).collect::<Vec<_>>(), want);

    // A filter is applied before ranking: the best row outside it never appears.
    let mut eligible = RowSet::new(snapshot.len());
    (0..600u32).filter(|r| r % 3 == 1).for_each(|r| eligible.insert(r));
    assert!(!eligible.contains(417));
    let filtered = index.search(&query, 10, Some(&eligible)).unwrap();
    let want = brute(&vectors, &query, 10, |i| i % 3 == 1);
    assert_eq!(filtered.iter().map(|h| h.row).collect::<Vec<_>>(), want);
}

#[test]
fn exact_search_agrees_with_itself_on_a_shard_large_enough_to_scan_in_parallel() {
    let dir = tempfile::tempdir().unwrap();
    let vectors = clustered(90_000, 5);
    publish(dir.path(), 0..90_000, &vectors);
    let snapshot = load(dir.path()).unwrap().unwrap();
    let index = ExactIndex::new(&snapshot);
    for q in [11usize, 40_123, 89_999] {
        let hits = index.search(&vectors[q], 10, None).unwrap();
        assert_eq!(hits[0].row as usize, q);
        assert_eq!(hits.iter().map(|h| h.row).collect::<Vec<_>>(), brute(&vectors, &vectors[q], 10, |_| true));
    }
}

#[test]
fn a_shard_refuses_a_worker_that_runs_another_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let vectors = clustered(8, 1);
    publish(dir.path(), 0..8, &vectors);
    let snapshot = load(dir.path()).unwrap().unwrap();
    assert_eq!(snapshot.identity, identity("aaa"));

    let socket = dir.path().join("w.sock");
    let _worker = FakeWorker::start_with(
        &socket,
        FakeModel { checkpoint_sha256: "bbb".into(), dim: DIM, ..FakeModel::default() },
    );
    let mut client = WorkerClient::connect(&socket).unwrap();
    let text = client.embed_text(&["Water runs."]).unwrap();
    let refused = snapshot.identity.ensure_matches(&text.identity);
    match refused {
        Err(VectorError::CheckpointMismatch { shard, worker }) => {
            assert_eq!(shard, "aaa");
            assert_eq!(worker, "bbb");
        }
        other => panic!("vectors from two checkpoints were allowed to meet: {other:?}"),
    }
    // The same checkpoint is accepted.
    assert!(snapshot.identity.ensure_matches(&identity("aaa")).is_ok());
    // A writer that continues with another checkpoint starts over: nothing
    // made by the old checkpoint is carried into its generation.
    let mut writer = ShardWriter::open(dir.path(), &identity("bbb")).unwrap();
    assert!(!writer.contains(&key(0)));
    append(&mut writer, 0..3, &vectors);
    writer.publish().unwrap();
    let next = load(dir.path()).unwrap().unwrap();
    assert_eq!(next.identity, identity("bbb"));
    assert_eq!(next.len(), 3);
}

#[test]
fn interrupted_appends_resume_without_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let vectors = clustered(40, 7);
    publish(dir.path(), 0..10, &vectors);
    {
        let mut writer = ShardWriter::open(dir.path(), &identity("aaa")).unwrap();
        assert_eq!(append(&mut writer, 10..22, &vectors), 12);
        // The process stops here: nothing is published.
    }
    // A stop in the middle of a write leaves part of a vector behind.
    let pending = dir.path().join("pending.f16");
    let mut bytes = std::fs::read(&pending).unwrap();
    assert_eq!(bytes.len(), 12 * DIM * 2);
    bytes.extend_from_slice(&[0x12, 0x34, 0x56]);
    std::fs::write(&pending, bytes).unwrap();
    // Readers still see only what was published.
    assert_eq!(load(dir.path()).unwrap().unwrap().len(), 10);

    let mut writer = ShardWriter::open(dir.path(), &identity("aaa")).unwrap();
    assert_eq!(writer.len(), 22);
    assert!(writer.contains(&key(0)) && writer.contains(&key(21)) && !writer.contains(&key(22)));
    // The resumed job offers rows it already stored; only new ones are taken.
    assert_eq!(append(&mut writer, 18..30, &vectors), 8);
    let report = writer.publish().unwrap();
    assert_eq!(report.count, 30);
    assert_eq!(report.added, 20);

    let snapshot = load(dir.path()).unwrap().unwrap();
    assert_eq!(snapshot.len(), 30);
    let unique: HashSet<&String> = snapshot.keys.iter().collect();
    assert_eq!(unique.len(), 30, "a key was stored twice");
    for (row, k) in snapshot.keys.iter().enumerate() {
        let i = (0..30).find(|i| &key(*i) == k).unwrap();
        assert!(cosine(snapshot.vector(row as u32), &vectors[i]) > 0.9999, "row {row} holds another vector");
    }
    assert!(!pending.exists(), "the pending log outlived its publication");
}

#[test]
fn mid_write_crash_with_mismatched_pending_files_recovers_cleanly_and_preserves_committed_shard() {
    let dir = tempfile::tempdir().unwrap();
    let vectors = clustered(50, 19);
    // Commit generation 1 with rows 0..10.
    publish(dir.path(), 0..10, &vectors);
    let committed_before = load(dir.path()).unwrap().unwrap();
    assert_eq!((committed_before.generation, committed_before.len()), (1, 10));

    // Case 1: SIGKILL during the very first uncommitted batch after vectors
    // were written to pending.f16, while pending.keys is still empty.
    {
        let writer = ShardWriter::open(dir.path(), &identity("aaa")).unwrap();
        assert_eq!(writer.len(), 10);
        // Simulate raw vector bytes landing before any key line was written.
        let extra = vec![0x3cu8; 5 * DIM * 2 + 7];
        std::fs::write(dir.path().join("pending.f16"), extra).unwrap();
        std::fs::write(dir.path().join("pending.keys"), b"").unwrap();
    }
    {
        let mut writer = ShardWriter::open(dir.path(), &identity("aaa")).unwrap();
        assert_eq!(writer.len(), 10, "committed rows must be preserved");
        for i in 0..10 {
            assert!(writer.contains(&key(i)));
        }
        assert_eq!(append(&mut writer, 10..16, &vectors), 6);
        let report = writer.publish().unwrap();
        assert_eq!((report.count, report.added), (16, 6));
    }
    let snap = load(dir.path()).unwrap().unwrap();
    assert_eq!(snap.len(), 16);

    // Case 2: Extra full rows + partial bytes in pending.f16 AND a truncated
    // line + corrupt UTF-8 in pending.keys after 4 valid pending rows.
    {
        let mut writer = ShardWriter::open(dir.path(), &identity("aaa")).unwrap();
        assert_eq!(append(&mut writer, 16..20, &vectors), 4);
    }
    {
        let mut vec_bytes = std::fs::read(dir.path().join("pending.f16")).unwrap();
        vec_bytes.extend(vec![0xABu8; 3 * DIM * 2 + 11]);
        std::fs::write(dir.path().join("pending.f16"), vec_bytes).unwrap();

        let mut key_bytes = std::fs::read(dir.path().join("pending.keys")).unwrap();
        key_bytes.extend_from_slice(b"partial-unterminated-key\xff");
        std::fs::write(dir.path().join("pending.keys"), key_bytes).unwrap();
    }
    {
        let mut writer = ShardWriter::open(dir.path(), &identity("aaa")).unwrap();
        assert_eq!(writer.len(), 20, "valid prefix (4 pending + 16 committed) is preserved");
        assert_eq!(append(&mut writer, 20..26, &vectors), 6);
        let report = writer.publish().unwrap();
        assert_eq!((report.count, report.added), (26, 10));
    }

    // Case 3: More keys in pending.keys than vector rows in pending.f16.
    {
        let mut writer = ShardWriter::open(dir.path(), &identity("aaa")).unwrap();
        assert_eq!(append(&mut writer, 26..32, &vectors), 6);
    }
    {
        let vec_bytes = std::fs::read(dir.path().join("pending.f16")).unwrap();
        // Truncate pending.f16 to 2.5 rows while pending.keys still has 6 keys.
        std::fs::write(dir.path().join("pending.f16"), &vec_bytes[..2 * DIM * 2 + 9]).unwrap();
    }
    {
        let mut writer = ShardWriter::open(dir.path(), &identity("aaa")).unwrap();
        assert_eq!(writer.len(), 28);
        assert!(writer.contains(&key(27)) && !writer.contains(&key(28)));
        assert_eq!(append(&mut writer, 28..32, &vectors), 4);
        let report = writer.publish().unwrap();
        assert_eq!((report.count, report.added), (32, 6));
    }

    // Case 4: Corrupt pending.json with leftover pending.f16/keys.
    std::fs::write(dir.path().join("pending.json"), b"{corrupt").unwrap();
    std::fs::write(dir.path().join("pending.f16"), vec![0u8; 2 * DIM * 2]).unwrap();
    std::fs::write(dir.path().join("pending.keys"), format!("{}\n{}\n", key(32), key(33))).unwrap();
    {
        let mut writer = ShardWriter::open(dir.path(), &identity("aaa")).unwrap();
        assert_eq!(writer.len(), 32);
        assert_eq!(append(&mut writer, 32..36, &vectors), 4);
        let report = writer.publish().unwrap();
        assert_eq!((report.count, report.added), (36, 4));
    }

    // Case 5: Crash right after publish renamed gen-N.json, leaving stale
    // pending.* containing keys already committed in the latest generation.
    std::fs::write(
        dir.path().join("pending.json"),
        serde_json::to_vec(&identity("aaa")).unwrap(),
    )
    .unwrap();
    std::fs::write(dir.path().join("pending.f16"), vec![0u8; 2 * DIM * 2]).unwrap();
    std::fs::write(dir.path().join("pending.keys"), format!("{}\n{}\n", key(34), key(35))).unwrap();
    {
        let mut writer = ShardWriter::open(dir.path(), &identity("aaa")).unwrap();
        assert_eq!(writer.len(), 36);
        assert_eq!(append(&mut writer, 36..40, &vectors), 4);
        let report = writer.publish().unwrap();
        assert_eq!((report.count, report.added), (40, 4));
    }

    // Final snapshot has all 40 unique rows matching their original vectors.
    let final_snap = load(dir.path()).unwrap().unwrap();
    assert_eq!(final_snap.len(), 40);
    let unique: HashSet<&String> = final_snap.keys.iter().collect();
    assert_eq!(unique.len(), 40);
    for (row, k) in final_snap.keys.iter().enumerate() {
        let i = (0..40).find(|i| &key(*i) == k).unwrap();
        assert!(cosine(final_snap.vector(row as u32), &vectors[i]) > 0.9999, "row {row} corrupted");
    }

    // Committed generation mismatch must still strictly error in load().
    let corrupt_dir = tempfile::tempdir().unwrap();
    publish(corrupt_dir.path(), 0..5, &vectors);
    let gen_vec = corrupt_dir.path().join("gen-000001.f16");
    let mut gen_bytes = std::fs::read(&gen_vec).unwrap();
    gen_bytes.truncate(3 * DIM * 2);
    std::fs::write(&gen_vec, gen_bytes).unwrap();
    assert!(matches!(load(corrupt_dir.path()), Err(VectorError::Corrupt(_))));
}

#[test]
fn published_generations_are_immutable_and_checksummed() {
    let dir = tempfile::tempdir().unwrap();
    let vectors = clustered(30, 9);
    publish(dir.path(), 0..10, &vectors);
    let first = dir.path().join("gen-000001.f16");
    let first_bytes = std::fs::read(&first).unwrap();
    assert_eq!(first_bytes.len(), 10 * DIM * 2, "half precision, flat");
    let sidecar: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("gen-000001.json")).unwrap()).unwrap();
    assert_eq!(sidecar["checkpoint_sha256"], "aaa");
    assert_eq!(sidecar["keys"].as_array().unwrap().len(), 10);
    assert_eq!(sidecar["vectors_blake3"], blake3::hash(&first_bytes).to_hex().as_str());

    publish(dir.path(), 10..20, &vectors);
    assert_eq!(std::fs::read(&first).unwrap(), first_bytes, "a published generation was rewritten");
    assert_eq!(load(dir.path()).unwrap().unwrap().generation, 2);

    // The previous generation is kept for readers that still hold it; older ones go.
    publish(dir.path(), 20..30, &vectors);
    assert!(!first.exists());
    assert!(dir.path().join("gen-000002.f16").exists());
    let snapshot = load(dir.path()).unwrap().unwrap();
    assert_eq!((snapshot.generation, snapshot.len()), (3, 30));
    assert!(snapshot.rejected.is_empty());
}

#[test]
fn an_interrupted_generation_falls_back_to_the_last_verified_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let vectors = clustered(30, 11);
    publish(dir.path(), 0..10, &vectors);
    publish(dir.path(), 10..25, &vectors);
    assert_eq!(load(dir.path()).unwrap().unwrap().generation, 2);

    // The newest generation loses its tail, as after a stop mid-copy.
    let second = dir.path().join("gen-000002.f16");
    let bytes = std::fs::read(&second).unwrap();
    std::fs::write(&second, &bytes[..bytes.len() - 100]).unwrap();
    let snapshot = load(dir.path()).unwrap().unwrap();
    assert_eq!((snapshot.generation, snapshot.len()), (1, 10));
    assert_eq!(snapshot.rejected.len(), 1);
    assert_eq!(snapshot.rejected[0].generation, 2);

    // Same length, one changed byte: the checksum catches it.
    let mut flipped = bytes.clone();
    flipped[77] ^= 0x40;
    std::fs::write(&second, &flipped).unwrap();
    let snapshot = load(dir.path()).unwrap().unwrap();
    assert_eq!(snapshot.generation, 1);
    assert!(snapshot.rejected[0].reason.contains("checksum"), "{}", snapshot.rejected[0].reason);

    // Vectors written without their sidecar were never published.
    std::fs::write(&second, &bytes).unwrap();
    std::fs::write(dir.path().join("gen-000003.f16"), &bytes).unwrap();
    std::fs::write(dir.path().join(".tmp-gen-000004.f16"), b"partial").unwrap();
    let snapshot = load(dir.path()).unwrap().unwrap();
    assert_eq!((snapshot.generation, snapshot.len()), (2, 25));

    // The next publication numbers itself after everything on disk.
    let mut writer = ShardWriter::open(dir.path(), &identity("aaa")).unwrap();
    append(&mut writer, 25..30, &vectors);
    let report = writer.publish().unwrap();
    assert!(report.generation > 3, "{}", report.generation);
    assert_eq!(load(dir.path()).unwrap().unwrap().len(), 30);

    // No verified generation at all is an error with the causes, and an
    // empty folder is simply no vectors yet.
    let empty = tempfile::tempdir().unwrap();
    assert!(load(empty.path()).unwrap().is_none());
    assert!(load(&empty.path().join("absent")).unwrap().is_none());
    std::fs::write(empty.path().join("gen-000001.json"), b"{ not json").unwrap();
    assert!(matches!(load(empty.path()), Err(VectorError::Corrupt(_))));
}

fn recall(index: &dyn VectorIndex, exact: &dyn VectorIndex, queries: &[Vec<f32>], eligible: Option<&RowSet>) -> f64 {
    let (mut found, mut wanted) = (0usize, 0usize);
    for q in queries {
        let truth: HashSet<u32> = exact.search(q, 10, eligible).unwrap().iter().map(|h| h.row).collect();
        let got = index.search(q, 10, eligible).unwrap();
        assert!(got.len() <= 10);
        if let Some(set) = eligible {
            assert!(got.iter().all(|h| set.contains(h.row)), "a row outside the filter was returned");
        }
        found += got.iter().filter(|h| truth.contains(&h.row)).count();
        wanted += truth.len();
    }
    found as f64 / wanted as f64
}

#[test]
fn approximate_search_meets_the_recall_floor_with_and_without_a_filter() {
    let dir = tempfile::tempdir().unwrap();
    let vectors = clustered(6000, 13);
    publish(dir.path(), 0..6000, &vectors);
    let snapshot = load(dir.path()).unwrap().unwrap();
    let exact = ExactIndex::new(&snapshot);
    let ann = AnnIndex::build(&snapshot).unwrap();
    assert_eq!(ann.len(), 6000);

    let mut rng = Lcg(21);
    let queries: Vec<Vec<f32>> = (0..100)
        .map(|i| unit(vectors[i * 53].iter().map(|x| x + 0.1 * rng.next()).collect()))
        .collect();
    let open = recall(&ann, &exact, &queries, None);
    assert!(open >= 0.95, "recall@10 without a filter is {open}");

    // One row in three is eligible.
    let mut broad = RowSet::new(6000);
    (0..6000u32).filter(|r| r % 3 == 0).for_each(|r| broad.insert(r));
    let filtered = recall(&ann, &exact, &queries, Some(&broad));
    assert!(filtered >= 0.95, "recall@10 with a broad filter is {filtered}");

    // One row in a hundred is eligible: the narrow set is scanned exactly.
    let mut narrow = RowSet::new(6000);
    (0..6000u32).filter(|r| r % 100 == 7).for_each(|r| narrow.insert(r));
    let selective = recall(&ann, &exact, &queries, Some(&narrow));
    assert!(selective >= 0.95, "recall@10 with a selective filter is {selective}");

    // A saved index answers the same after it is read back.
    let file = dir.path().join("gen-000001.usearch");
    ann.save(&file).unwrap();
    let reopened = AnnIndex::open(&file, &snapshot).unwrap();
    let a: Vec<u32> = ann.search(&queries[0], 10, None).unwrap().iter().map(|h| h.row).collect();
    let b: Vec<u32> = reopened.search(&queries[0], 10, None).unwrap().iter().map(|h| h.row).collect();
    assert_eq!(a, b);
}

#[test]
fn the_worker_client_embeds_text_and_audio_and_survives_a_refused_request() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("w.sock");
    let worker = FakeWorker::start(&socket);
    let mut client = WorkerClient::connect(&socket).unwrap();

    let info = client.info().unwrap();
    assert_eq!(info.sample_rate, 32_000);
    assert_eq!(info.max_frames, 30 * 32_000);
    assert_eq!(info.identity.dim, FakeModel::default().dim);

    let text = client.embed_text(&["Fine spray hisses.", "A deep rumble."]).unwrap();
    assert_eq!((text.count, text.dim), (2, info.identity.dim));
    assert_eq!(text.vectors.len(), 2 * info.identity.dim);
    assert_eq!(text.identity, info.identity);
    let norm: f32 = text.row(0).iter().map(|x| x * x).sum::<f32>().sqrt();
    assert!((norm - 1.0).abs() < 1e-4);

    // Bright noise is nearer the hiss than the rumble; the same clip embeds
    // to the same vector twice.
    let mut rng = Lcg(5);
    let bright: Vec<f32> = (0..16_000).map(|_| rng.next() * 0.3).collect();
    let dull: Vec<f32> = (0..16_000).map(|i| (i as f32 * 0.01).sin() * 0.3).collect();
    let audio = client.embed_audio(info.sample_rate, &[&bright, &dull, &bright]).unwrap();
    assert_eq!(audio.count, 3);
    assert!(cosine(audio.row(0), audio.row(2)) > 0.999);
    assert!(cosine(audio.row(0), text.row(0)) > cosine(audio.row(0), text.row(1)));
    assert!(cosine(audio.row(1), text.row(1)) > cosine(audio.row(1), text.row(0)));

    // The worker refuses a clip longer than its window and the connection
    // stays usable.
    let long = vec![0.1f32; info.max_frames + 1];
    match client.embed_audio(info.sample_rate, &[&long]) {
        Err(WorkerError::Refused(message)) => assert!(message.contains("embed_audio"), "{message}"),
        other => panic!("an oversized clip was accepted: {:?}", other.map(|e| e.count)),
    }
    assert_eq!(client.embed_text(&["Still here."]).unwrap().count, 1);
    assert!(worker.requests() >= 5);
}

#[test]
fn an_absent_worker_is_reported_and_stored_vectors_stay_searchable() {
    let dir = tempfile::tempdir().unwrap();
    let vectors = clustered(50, 17);
    publish(dir.path(), 0..50, &vectors);

    let launcher = WorkerLauncher {
        socket: dir.path().join("nobody.sock"),
        program: None,
        start_timeout: Duration::from_secs(1),
    };
    match launcher.connect_or_start() {
        Err(WorkerError::Unavailable { reason, .. }) => assert_eq!(reason, "not_running"),
        other => panic!("expected an unavailable worker, got {:?}", other.map(|_| "a client")),
    }

    // Search by example needs no worker: the reference is a stored row.
    let snapshot = load(dir.path()).unwrap().unwrap();
    let hits = ExactIndex::new(&snapshot).search(snapshot.vector(20), 3, None).unwrap();
    assert_eq!(hits[0].row, 20);
    assert_eq!(hits.len(), 3);
}

#[test]
fn the_worker_is_started_on_demand_and_a_failed_start_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("w.sock");
    // The launcher runs a program with `--socket <path>`. Here the program is
    // this test binary serving the fake worker (see `fake_worker_process`).
    let script = dir.path().join("start-worker.sh");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nSL_FAKE_WORKER_SOCKET=\"$2\" exec {:?} --exact fake_worker_process --ignored --nocapture\n",
            std::env::current_exe().unwrap()
        ),
    )
    .unwrap();
    make_executable(&script);
    let launcher =
        WorkerLauncher { socket: socket.clone(), program: Some(script), start_timeout: Duration::from_secs(20) };
    let mut client = launcher.connect_or_start().expect("the worker starts on demand");
    assert_eq!(client.embed_text(&["Water."]).unwrap().count, 1);
    // A second caller finds the running worker.
    let mut second = launcher.connect_or_start().unwrap();
    assert_eq!(second.info().unwrap().identity, client.info().unwrap().identity);
    client.shutdown().unwrap();

    // A program that exits without serving is a failed start.
    let broken = dir.path().join("broken.sh");
    std::fs::write(&broken, "#!/bin/sh\nexit 4\n").unwrap();
    make_executable(&broken);
    let launcher = WorkerLauncher {
        socket: dir.path().join("never.sock"),
        program: Some(broken),
        start_timeout: Duration::from_secs(20),
    };
    match launcher.connect_or_start() {
        Err(WorkerError::Unavailable { reason, detail }) => {
            assert_eq!(reason, "start_failed");
            assert!(detail.contains('4'), "{detail}");
        }
        other => panic!("expected a failed start, got {:?}", other.map(|_| "a client")),
    }
}

fn make_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Not a test: the body of the worker process started by the launcher test.
#[test]
#[ignore]
fn fake_worker_process() {
    if let Some(socket) = std::env::var_os("SL_FAKE_WORKER_SOCKET") {
        FakeWorker::serve(Path::new(&socket), FakeModel::default());
    }
}
