//! End-to-end integration tests for U4 embedding + U5 query, exclusions,
//! similarity, paging, inspection, diversification, and settled reads.
//!
//! Every fixture uses real synthetic WAVs written with `sl_dsp::wav`, indexed
//! through `sl_catalog::scan_library` and `sl_catalog::analyze_pending`, and
//! embedded through `sl_vector::testing::FakeWorker` on a temporary Unix socket.

use rusqlite::params;
use sl_catalog::{
    analyze_pending, scan_library, AnalyzeOptions, Catalog, Control, FileFilter, FileState,
    JournalMode, ScanOptions,
};
use sl_core::{Config, JournalPref, LibraryConfig};
use sl_dsp::wav::{write_wav, ExtraChunk, SampleFormat, WavSpec};
use sl_query::{
    embed_pending, execute_query, execute_query_at, find_similar, find_similar_at, inspect_region,
    inspect_region_at, library_shard_dir, AuditionStatus, EmbedOptions, ExternalClip,
    InspectOptions, QueryError, QueryFilters, QueryRequest, SemanticStatus, SimilarFocus,
    SimilarRequest, MAX_INSPECT_JSON_BYTES,
};
use sl_vector::testing::{FakeModel, FakeWorker};
use sl_vector::{load as load_shard, WorkerClient, WorkerLauncher};
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::Duration;

// ---- Synthetic audio & fixture helpers --------------------------------------

struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> f32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((self.0 >> 40) as f32 / (1u64 << 23) as f32) - 1.0
    }
}

/// Steady low-frequency dark sine/rumble (mono or stereo interleaved).
fn dark_tone(sr: u32, seconds: f64, freq_hz: f64, amp: f32, channels: usize) -> Vec<f32> {
    let frames = (sr as f64 * seconds).round() as usize;
    let mut out = Vec::with_capacity(frames * channels);
    for i in 0..frames {
        let s = amp * (2.0 * std::f64::consts::PI * freq_hz * i as f64 / sr as f64).sin() as f32;
        for _ in 0..channels {
            out.push(s);
        }
    }
    out
}

/// High-frequency bright broadband noise/spray.
fn bright_spray(sr: u32, seconds: f64, amp: f32, channels: usize, seed: u64) -> Vec<f32> {
    let frames = (sr as f64 * seconds).round() as usize;
    let mut rng = Lcg(seed);
    let mut out = Vec::with_capacity(frames * channels);
    let mut prev = 0.0f32;
    for _ in 0..frames {
        // Simple high-pass difference accentuates bright high-frequency energy.
        let white = rng.next();
        let hi = (white - prev) * 0.5 * amp;
        prev = white;
        for _ in 0..channels {
            out.push(hi);
        }
    }
    out
}

/// Peaky impulsive splashes (high crest factor, sharp onsets).
fn peaky_splashes(sr: u32, seconds: f64, amp: f32, channels: usize, seed: u64) -> Vec<f32> {
    let frames = (sr as f64 * seconds).round() as usize;
    let mut rng = Lcg(seed);
    let mut out = vec![0.0f32; frames * channels];
    let hit_period = (sr as usize / 2).max(1);
    let hit_len = (sr as usize / 50).max(16);
    let mut pos = sr as usize / 5;
    while pos + hit_len < frames {
        for j in 0..hit_len {
            let env = (-(j as f32) / (hit_len as f32 * 0.18)).exp();
            let v = amp * env * (0.4 + 0.6 * rng.next().abs()) * if j % 2 == 0 { 1.0 } else { -1.0 };
            for c in 0..channels {
                out[(pos + j) * channels + c] = v;
            }
        }
        pos += hit_period;
    }
    out
}

fn ixml_chunk(cat_id: &str, category: &str, sub_category: &str, fx_name: &str, keywords: &str, desc: &str) -> ExtraChunk {
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><BWFXML><USER>\
         <CatID>{cat_id}</CatID><Category>{category}</Category>\
         <SubCategory>{sub_category}</SubCategory><FXName>{fx_name}</FXName>\
         <Keywords>{keywords}</Keywords><Description>{desc}</Description>\
         </USER></BWFXML>"
    );
    ExtraChunk::after(b"iXML", xml.into_bytes())
}

struct TestEnv {
    _dir: tempfile::TempDir,
    root: PathBuf,
    lib_dir: PathBuf,
    config: Config,
    catalog: Catalog,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let lib_dir = root.join("lib-water");
        let data_root = root.join("data");
        std::fs::create_dir_all(&lib_dir).unwrap();
        std::fs::create_dir_all(&data_root).unwrap();
        let config = Config {
            data_root: data_root.clone(),
            data_volume: None,
            ledger_path: root.join("ledger.sqlite"),
            journal_mode: JournalPref::Wal,
            image_cache_mib: 64,
            worker_socket: None,
            worker_program: None,
            libraries: vec![LibraryConfig {
                id: "water".into(),
                name: Some("Fixture WATER".into()),
                root: lib_dir.clone(),
                sheet: None,
            }],
        };
        let catalog = Catalog::open(&config.catalog_path(), JournalMode::Wal).unwrap();
        TestEnv {
            _dir: dir,
            root,
            lib_dir,
            config,
            catalog,
        }
    }

    fn write_fixture_wav(
        &self,
        rel_name: &str,
        sr: u32,
        channels: u16,
        samples: &[f32],
        meta: (&str, &str, &str, &str, &str, &str),
    ) -> PathBuf {
        let path = self.lib_dir.join(rel_name);
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        let chunk = ixml_chunk(meta.0, meta.1, meta.2, meta.3, meta.4, meta.5);
        write_wav(
            &path,
            WavSpec {
                sample_rate: sr,
                channels,
                format: SampleFormat::Pcm16,
            },
            samples,
            &[chunk],
        )
        .unwrap();
        path
    }

    fn scan_and_analyze(&mut self) {
        let lib = self.config.library("water").unwrap().clone();
        scan_library(
            &mut self.catalog,
            &lib,
            &self.config.libraries,
            &ScanOptions::default(),
            &mut |_| Control::Continue,
        )
        .unwrap();
        analyze_pending(
            &mut self.catalog,
            &self.config,
            &AnalyzeOptions::default(),
            &mut |_| Control::Continue,
        )
        .unwrap();
    }

    /// Insert a listed-only spreadsheet row (no WAV on disk) directly into the
    /// catalog & FTS5 index, matching `sl-catalog`'s exact listed-only layout.
    fn insert_listed_only(
        &self,
        filename: &str,
        cat_id: &str,
        category: &str,
        sub_category: &str,
        fx_name: &str,
        keywords: &str,
        description: &str,
    ) {
        let now = sl_core::now_unix();
        self.catalog
            .conn()
            .execute(
                "INSERT INTO files(library_id, filename, rel_path, state, cat_id, category, \
                   sub_category, fx_name, keywords, description, created_at, updated_at) \
                 VALUES ('water', ?1, NULL, 'listed', ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
                params![filename, cat_id, category, sub_category, fx_name, keywords, description, now],
            )
            .unwrap();
        let rowid = self.catalog.conn().last_insert_rowid();
        self.catalog
            .conn()
            .execute(
                "INSERT INTO entries_fts(rowid, filename, fx_name, category, sub_category, \
                   cat_id, keywords, description, folder, other) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, '', '')",
                params![rowid, filename, fx_name, category, sub_category, cat_id, keywords, description],
            )
            .unwrap();
        // Refresh cached coverage in meta so `catalog.coverage()` reflects the new row.
        let cov = self.catalog.count_coverage().unwrap();
        self.catalog
            .meta_set("coverage", &serde_json::to_string(&cov).unwrap())
            .unwrap();
    }

    fn start_fake_worker(&self, name: &str, model: FakeModel) -> (FakeWorker, WorkerLauncher) {
        let socket = self.root.join(name);
        let worker = FakeWorker::start_with(&socket, model);
        let launcher = WorkerLauncher {
            socket,
            program: None,
            start_timeout: Duration::from_secs(2),
        };
        (worker, launcher)
    }

    fn embed_all(&mut self, launcher: &WorkerLauncher) -> sl_query::EmbedReport {
        let mut client = launcher.connect().unwrap();
        embed_pending(
            &mut self.catalog,
            &self.config,
            &mut client,
            &EmbedOptions::default(),
            &mut |_| Control::Continue,
        )
        .unwrap()
    }
}

// ---- Test 1: AE1 (listed-only match, nearest playable regions, coverage) ----

#[test]
fn u5_1_ae1_listed_only_match_returns_nearest_playable_and_coverage() {
    let mut env = TestEnv::new();
    // 2 playable files (simulating partial library)
    let spray = bright_spray(48_000, 3.0, 0.25, 2, 11);
    env.write_fixture_wav(
        "WATRSurf_Example - Gentle Cove Wash 01.wav",
        48_000,
        2,
        &spray,
        (
            "WATRSurf",
            "WATER",
            "SURF",
            "Gentle Cove Wash 01",
            "gentle cove surf wash shoreline",
            "Gentle cove surf washing along shore",
        ),
    );
    let deep = dark_tone(48_000, 3.0, 110.0, 0.2, 2);
    env.write_fixture_wav(
        "WATRUndr_Example - Deep Ocean Hum 01.wav",
        48_000,
        2,
        &deep,
        (
            "WATRUndr",
            "WATER",
            "UNDERWATER",
            "Deep Ocean Hum 01",
            "underwater ocean deep rumble",
            "Submerged ocean current rumble",
        ),
    );
    env.scan_and_analyze();

    // Add 3 listed-only rows (no WAV on disk).
    env.insert_listed_only(
        "WATRSurf_Example - Gentle Cove Laps 01.wav",
        "WATRSurf",
        "WATER",
        "SURF",
        "WATRSurf Gentle Cove Laps 01",
        "gentle cove laps fizzy",
        "Gentle cove laps close fizzy water",
    );
    env.insert_listed_only(
        "WATRSurf Missing Wave 01.wav",
        "WATRSurf",
        "WATER",
        "SURF",
        "Missing Wave 01",
        "wave",
        "Missing listed wave",
    );
    env.insert_listed_only(
        "WATRSurf Missing Wave 02.wav",
        "WATRSurf",
        "WATER",
        "SURF",
        "Missing Wave 02",
        "wave",
        "Missing listed wave",
    );

    let (_worker, launcher) = env.start_fake_worker("ae1.sock", FakeModel::default());
    env.embed_all(&launcher);

    let req = QueryRequest {
        text: Some("gentle cove laps".into()),
        limit: 5,
        ..QueryRequest::default()
    };
    let resp = execute_query(&env.catalog, &env.config, &req, Some(&launcher)).unwrap();

    // Listed-only entry must appear in `listed_only`.
    assert!(
        resp.listed_only
            .iter()
            .any(|h| h.text.fx_name.as_deref() == Some("WATRSurf Gentle Cove Laps 01")),
        "expected listed-only match, got: {:?}",
        resp.listed_only
    );
    assert!(resp.listed_only.iter().all(|h| h.listed_only && !h.playable));

    // Nearest playable regions must return (not empty!).
    assert!(!resp.results.is_empty(), "expected nearest playable regions");
    assert_eq!(
        resp.results[0].text.fx_name.as_deref(),
        Some("Gentle Cove Wash 01"),
        "expected Gentle Cove Wash as top playable hit"
    );

    // Exact coverage: 2 playable out of 5 listed (3 listed-only).
    assert_eq!(resp.coverage.playable, 2);
    assert_eq!(resp.coverage.listed, 5);
    assert_eq!(resp.coverage.listed_only, 3);
    assert!(resp.timings_ms.contains_key("total"));
    assert!(resp.timings_ms.contains_key("lexical"));
}

// ---- Test 2: AE2 (long 81.23 s file at 96 kHz -> specific region, not whole file) ----

#[test]
fn u5_2_ae2_long_96khz_file_returns_specific_region_not_whole_file() {
    let mut env = TestEnv::new();
    let sr = 96_000u32;
    // 80.0 s at 96 kHz = 7_680_000 frames (long synthetic recording fixture).
    let total_frames = 7_680_000usize;
    let mut samples = vec![0.0f32; total_frames];
    // Background: dark 110 Hz tone across the recording.
    for (i, slot) in samples.iter_mut().enumerate() {
        *slot = 0.15 * (2.0 * std::f64::consts::PI * 110.0 * i as f64 / sr as f64).sin() as f32;
    }
    // Distinct bright spray moment between 45.0 s and 52.0 s.
    let moment_start = 45 * sr as usize;
    let moment_end = 52 * sr as usize;
    let mut rng = Lcg(77);
    let mut prev = 0.0f32;
    for slot in &mut samples[moment_start..moment_end] {
        let w = rng.next();
        *slot = (w - prev) * 0.35;
        prev = w;
    }

    env.write_fixture_wav(
        "WATRTurb_Example - Basin Swirl 01.wav",
        sr,
        1,
        &samples,
        (
            "WATRTurb",
            "WATER",
            "TURBULENT",
            "Example - Basin Swirl 01",
            "swirl turbulent vortex water churn",
            "Long turbulent water recording with a bright spray surge",
        ),
    );
    env.scan_and_analyze();

    let (_worker, launcher) = env.start_fake_worker("ae2.sock", FakeModel::default());
    env.embed_all(&launcher);

    let req = QueryRequest {
        text: Some("swirl bright spray hiss".into()),
        limit: 5,
        ..QueryRequest::default()
    };
    let resp = execute_query(&env.catalog, &env.config, &req, Some(&launcher)).unwrap();
    assert!(!resp.results.is_empty());

    let top = &resp.results[0];
    assert_eq!(top.sample_rate, 96_000);
    // Whole file must be absent from the top hit.
    assert!(
        top.end_frame - top.start_frame < total_frames as u64,
        "top hit spanned the whole file: {}..{}",
        top.start_frame,
        top.end_frame
    );
    // Top hit must overlap the 45-52 s bright spray moment.
    assert!(
        top.start_frame < moment_end as u64 && top.end_frame > moment_start as u64,
        "expected top hit to pinpoint the 45-52 s bright moment, got [{}, {}) ({}..{} s)",
        top.start_frame,
        top.end_frame,
        top.start_s,
        top.end_s
    );
    assert!(top.evidence.embedding);
    assert_eq!(top.evidence.audition, AuditionStatus::None);
}

// ---- Test 3: AE3 (separate exclusion pass: lexical removal + semantic penalty) ----

#[test]
fn u5_3_ae3_exclusion_reports_lexical_removed_and_semantic_demoted_separately() {
    let mut env = TestEnv::new();
    // 1. Clean gentle stream (smooth steady noise/tone, no splash).
    let smooth = dark_tone(48_000, 3.0, 260.0, 0.2, 2);
    env.write_fixture_wav(
        "WATRStrm_Example - Gentle Stream 01.wav",
        48_000,
        2,
        &smooth,
        (
            "WATRStrm",
            "WATER",
            "STREAM",
            "Gentle Stream 01",
            "stream brook gentle flow",
            "Steady gentle stream",
        ),
    );
    // 2. Lexically tagged stream with "splash" -> must be lexically removed.
    let splash_tagged = peaky_splashes(48_000, 3.0, 0.7, 2, 21);
    env.write_fixture_wav(
        "WATRStrm_Example - Stream Splash 01.wav",
        48_000,
        2,
        &splash_tagged,
        (
            "WATRStrm",
            "WATER",
            "STREAM",
            "Stream Splash 01",
            "stream splash rocks impact",
            "Stream with heavy splashes",
        ),
    );
    // 3. Stream with NO "splash" word in metadata, but peaky/splashy audio -> must be semantically demoted.
    let splash_audio_only = peaky_splashes(48_000, 3.0, 0.75, 2, 29);
    env.write_fixture_wav(
        "WATRStrm_Example - Rocky Stream 01.wav",
        48_000,
        2,
        &splash_audio_only,
        (
            "WATRStrm",
            "WATER",
            "STREAM",
            "Rocky Stream 01",
            "stream rocky creek",
            "Rocky creek flowing quickly",
        ),
    );

    env.scan_and_analyze();
    let (_worker, launcher) = env.start_fake_worker("ae3.sock", FakeModel::default());
    env.embed_all(&launcher);

    let req = QueryRequest {
        text: Some("stream".into()),
        exclude: vec!["splash".into()],
        limit: 10,
        ..QueryRequest::default()
    };
    let resp = execute_query(&env.catalog, &env.config, &req, Some(&launcher)).unwrap();

    // Lexically excluded file must not appear in results.
    assert!(
        !resp
            .results
            .iter()
            .any(|h| h.text.filename.contains("Splash")),
        "lexically excluded file leaked into results"
    );
    // Counts reported separately in `exclusions`.
    assert!(
        resp.exclusions.lexical_removed >= 1,
        "expected lexical_removed >= 1, got {:?}",
        resp.exclusions
    );
    assert!(
        resp.exclusions.semantic_applied,
        "expected semantic exclusion pass to run"
    );
    assert!(
        resp.exclusions.semantic_demoted >= 1,
        "expected semantic_demoted >= 1 for peaky audio, got {:?}",
        resp.exclusions
    );
    assert_eq!(
        resp.exclusions.total_affected,
        resp.exclusions.lexical_removed + resp.exclusions.semantic_demoted
    );
    // Smooth stream should rank above the semantically demoted peaky stream.
    assert_eq!(resp.results[0].text.fx_name.as_deref(), Some("Gentle Stream 01"));
    assert!(
        resp.results
            .iter()
            .any(|h| h.text.fx_name.as_deref() == Some("Rocky Stream 01") && h.demoted_by_exclusion),
        "expected Rocky Stream 01 to be flagged demoted_by_exclusion"
    );
}

// ---- Test 4: AE6 (worker stopped -> lexical + measured return, semantic unavailable, audition none) ----

#[test]
fn u5_4_ae6_worker_stopped_degrades_gracefully_with_no_audition_claim() {
    let mut env = TestEnv::new();
    let audio = bright_spray(48_000, 3.0, 0.3, 2, 41);
    env.write_fixture_wav(
        "MAGElem_Example - Fine Spray 01.wav",
        48_000,
        2,
        &audio,
        (
            "MAGElem",
            "WATER",
            "SPRAY",
            "Fine Spray 01",
            "fine spray mist water",
            "Bright mist spray",
        ),
    );
    env.scan_and_analyze();

    // Embed first so shards exist, then stop the worker by dropping it.
    {
        let (_worker, launcher) = env.start_fake_worker("ae6.sock", FakeModel::default());
        env.embed_all(&launcher);
    }

    let stopped_launcher = WorkerLauncher {
        socket: env.root.join("ae6.sock"),
        program: None,
        start_timeout: Duration::from_millis(100),
    };
    let req = QueryRequest {
        text: Some("fine spray".into()),
        filters: QueryFilters {
            min_duration_s: Some(1.0),
            ..QueryFilters::default()
        },
        limit: 5,
        ..QueryRequest::default()
    };
    let resp = execute_query(&env.catalog, &env.config, &req, Some(&stopped_launcher)).unwrap();

    assert!(!resp.results.is_empty(), "lexical + measured hits must still return");
    assert_eq!(resp.semantic.status, SemanticStatus::Unavailable);
    assert!(
        resp.degraded
            .iter()
            .any(|d| d.component == "worker" && d.reason == "not_running"),
        "expected worker degraded notice, got {:?}",
        resp.degraded
    );
    for hit in &resp.results {
        assert!(hit.evidence.tag);
        assert!(hit.evidence.measurement);
        assert!(!hit.evidence.embedding);
        assert_eq!(hit.evidence.audition, AuditionStatus::None);
        let json = serde_json::to_value(hit).unwrap();
        assert_eq!(json["evidence"]["audition"], "none");
    }
}

// ---- Test 5: Duration and loudness filters remove out-of-range regions ----

#[test]
fn u5_5_duration_and_loudness_filters_exclude_out_of_range_regions() {
    let mut env = TestEnv::new();
    // 1. Short (1.2 s) loud (-10 LUFSish)
    let short_loud = dark_tone(48_000, 1.2, 440.0, 0.5, 2);
    env.write_fixture_wav(
        "WATR_ShortLoud.wav",
        48_000,
        2,
        &short_loud,
        ("WATR", "WATER", "MISC", "Short Loud", "water", "Short loud clip"),
    );
    // 2. Medium (4.0 s) moderate loudness (~ -17 LUFS)
    let med_mid = dark_tone(48_000, 4.0, 440.0, 0.2, 2);
    env.write_fixture_wav(
        "WATR_MedMid.wav",
        48_000,
        2,
        &med_mid,
        ("WATR", "WATER", "MISC", "Med Mid", "water", "Medium moderate clip"),
    );
    // 3. Medium (4.0 s) very quiet (~ -43 LUFS)
    let med_quiet = dark_tone(48_000, 4.0, 440.0, 0.01, 2);
    env.write_fixture_wav(
        "WATR_MedQuiet.wav",
        48_000,
        2,
        &med_quiet,
        ("WATR", "WATER", "MISC", "Med Quiet", "water", "Medium quiet clip"),
    );
    // 4. Long (9.0 s) moderate loudness
    let long_mid = dark_tone(48_000, 9.0, 440.0, 0.2, 2);
    env.write_fixture_wav(
        "WATR_LongMid.wav",
        48_000,
        2,
        &long_mid,
        ("WATR", "WATER", "MISC", "Long Mid", "water", "Long moderate clip"),
    );
    env.scan_and_analyze();

    let req = QueryRequest {
        text: None,
        filters: QueryFilters {
            min_duration_s: Some(2.5),
            max_duration_s: Some(6.0),
            min_lufs_i: Some(-28.0),
            max_lufs_i: Some(-10.0),
            ..QueryFilters::default()
        },
        limit: 10,
        ..QueryRequest::default()
    };
    let resp = execute_query(&env.catalog, &env.config, &req, None).unwrap();

    assert!(!resp.results.is_empty());
    for hit in &resp.results {
        assert!(hit.duration_s >= 2.5 && hit.duration_s <= 6.0, "duration out of range: {}", hit.duration_s);
        let lufs = hit.measurements.lufs_i.expect("filtered region must have LUFS");
        assert!(lufs >= -28.0 && lufs <= -10.0, "LUFS out of range: {lufs}");
        assert!(hit.evidence.measurement);
        assert_eq!(hit.text.fx_name.as_deref(), Some("Med Mid"));
    }

    // Impossible filter returns an honest empty set naming the cause.
    let impossible = QueryRequest {
        text: None,
        filters: QueryFilters {
            min_duration_s: Some(500.0),
            ..QueryFilters::default()
        },
        limit: 10,
        ..QueryRequest::default()
    };
    let empty_resp = execute_query(&env.catalog, &env.config, &impossible, None).unwrap();
    assert!(empty_resp.results.is_empty());
    assert!(empty_resp
        .degraded
        .iter()
        .any(|d| d.component == "results" && d.reason == "filtered_out"));
}

// ---- Test 6: `similar` excludes overlapping windows of the same file from page 1 ----

#[test]
fn u5_6_similar_excludes_same_file_overlapping_windows_from_first_page() {
    let mut env = TestEnv::new();
    // 25 s file yields overlapping 10 s windows (0-10, 5-15, 10-20, 15-25) plus loop/event regions.
    let long_spray = bright_spray(48_000, 25.0, 0.25, 2, 51);
    env.write_fixture_wav(
        "MAGElem_Example - Long Spray 01.wav",
        48_000,
        2,
        &long_spray,
        ("MAGElem", "WATER", "SPRAY", "Long Spray 01", "spray", "Long spray recording"),
    );
    // Related separate file with matching bright spray texture.
    let other_spray = bright_spray(48_000, 4.0, 0.25, 2, 52);
    env.write_fixture_wav(
        "MAGElem_Example - Related Spray 01.wav",
        48_000,
        2,
        &other_spray,
        ("MAGElem", "WATER", "SPRAY", "Related Spray 01", "spray", "Another spray recording"),
    );
    // Contrasting dark rumble file.
    let rumble = dark_tone(48_000, 4.0, 90.0, 0.25, 2);
    env.write_fixture_wav(
        "WATRUndr_Example - Deep Rumble 01.wav",
        48_000,
        2,
        &rumble,
        ("WATRUndr", "WATER", "UNDERWATER", "Deep Rumble 01", "rumble", "Deep rumble"),
    );
    env.scan_and_analyze();

    let (_worker, launcher) = env.start_fake_worker("sim6.sock", FakeModel::default());
    env.embed_all(&launcher);

    // Pick the middle window [5s, 15s) of Long Spray 01.
    let long_file = env
        .catalog
        .file_by_path("water", "MAGElem_Example - Long Spray 01.wav")
        .unwrap()
        .unwrap();
    let regions = env.catalog.regions_for_file(long_file.id).unwrap();
    let target_region = regions
        .iter()
        .find(|r| r.start_frame == 5 * 48_000 && r.end_frame == 15 * 48_000)
        .expect("5-15 s window must exist");

    // Works with worker = None (stored shard vectors need no worker).
    let req = SimilarRequest::for_region(&target_region.key);
    let resp = find_similar(&env.catalog, &env.config, &req, None).unwrap();

    assert!(
        resp.same_file_overlaps_excluded >= 2,
        "expected overlapping windows of same file to be excluded, got {}",
        resp.same_file_overlaps_excluded
    );
    assert!(!resp.results.is_empty());
    assert_eq!(resp.semantic.status, SemanticStatus::Available);

    // Neither the target itself nor any overlapping window of the same file may appear on page 1.
    for hit in &resp.results {
        assert_ne!(hit.region_key, target_region.key);
        if hit.file_id == long_file.id {
            let overlaps = hit.start_frame < target_region.end_frame
                && target_region.start_frame < hit.end_frame;
            assert!(
                !overlaps,
                "overlapping same-file window [{}, {}) leaked onto page 1 (target [{}, {}))",
                hit.start_frame,
                hit.end_frame,
                target_region.start_frame,
                target_region.end_frame
            );
        }
        assert_eq!(hit.evidence.audition, AuditionStatus::None);
    }

    // The related spray file should outrank the contrasting deep rumble.
    let spray_pos = resp
        .results
        .iter()
        .position(|h| h.text.fx_name.as_deref() == Some("Related Spray 01"))
        .expect("Related Spray 01 must appear");
    let rumble_pos = resp
        .results
        .iter()
        .position(|h| h.text.fx_name.as_deref() == Some("Deep Rumble 01"))
        .expect("Deep Rumble 01 must appear");
    assert!(spray_pos < rumble_pos, "expected Related Spray ({spray_pos}) before Deep Rumble ({rumble_pos})");
}

// ---- Test 7: Cursor paging returns zero repeats across pages + diversification ----

#[test]
fn u5_7_paging_with_cursor_returns_no_repeats_and_diversifies_families() {
    let mut env = TestEnv::new();
    // Create 10 distinct water files across 8 families (including 3 takes of Spray).
    for take in 1..=3 {
        let s = bright_spray(48_000, 2.0, 0.25, 1, 100 + take);
        env.write_fixture_wav(
            &format!("MAGElem_Example - Strong Water Spray 0{take}.wav"),
            48_000,
            1,
            &s,
            (
                "MAGElem",
                "WATER",
                "SPRAY",
                &format!("Strong Water Spray 0{take}"),
                "water spray hiss",
                "Strong spray take",
            ),
        );
    }
    let names = [
        ("Gentle Brook", 220.0),
        ("Calm Creek", 250.0),
        ("Soft Cascade", 300.0),
        ("Tidal Wash", 350.0),
        ("Harbor Lap", 400.0),
        ("River Drift", 450.0),
        ("Shore Foam", 500.0),
    ];
    for (i, (name, freq)) in names.iter().enumerate() {
        let s = dark_tone(48_000, 2.0, *freq, 0.2, 1);
        env.write_fixture_wav(
            &format!("WATRFlow_Example - {name} 01.wav"),
            48_000,
            1,
            &s,
            (
                "WATRFlow",
                "WATER",
                "FLOW",
                &format!("{name} 01"),
                "water flow",
                "Water flow recording",
            ),
        );
        let _ = i;
    }
    env.scan_and_analyze();

    // Page through all results with limit = 3.
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut all_ranks: Vec<usize> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0usize;
    let mut expected_total = 0usize;

    loop {
        let req = QueryRequest {
            text: Some("water".into()),
            limit: 3,
            cursor: cursor.clone(),
            no_semantic: true,
            ..QueryRequest::default()
        };
        let resp = execute_query(&env.catalog, &env.config, &req, None).unwrap();
        if pages == 0 {
            expected_total = resp.paging.total_candidates;
            // Diversification: page 1 (3 hits) must have 3 distinct source families.
            let fams: HashSet<&str> = resp.results.iter().map(|h| h.source_family.as_str()).collect();
            assert_eq!(fams.len(), resp.results.len(), "page 1 should diversify source families");
        }
        for hit in &resp.results {
            assert!(
                seen_keys.insert(hit.region_key.clone()),
                "duplicate region key across pages: {}",
                hit.region_key
            );
            all_ranks.push(hit.rank);
        }
        pages += 1;
        if !resp.paging.has_more {
            assert!(resp.paging.next_cursor.is_none());
            break;
        }
        cursor = resp.paging.next_cursor;
        assert!(cursor.is_some());
        assert!(pages < 20, "paging loop did not terminate");
    }

    assert!(pages >= 3, "expected at least 3 pages, got {pages}");
    assert_eq!(seen_keys.len(), expected_total);
    let want_ranks: Vec<usize> = (1..=expected_total).collect();
    assert_eq!(all_ranks, want_ranks);

    // Explicit variant preservation keeps all 3 Spray takes together at the top.
    let variant_req = QueryRequest {
        text: Some("strong water spray".into()),
        preserve_variants: true,
        limit: 5,
        no_semantic: true,
        ..QueryRequest::default()
    };
    let variant_resp = execute_query(&env.catalog, &env.config, &variant_req, None).unwrap();
    let spray_hits: usize = variant_resp
        .results
        .iter()
        .filter(|h| h.text.filename.contains("Strong Water Spray"))
        .count();
    assert_eq!(spray_hits, 3, "preserve_variants should keep all 3 takes together");

    // Malformed cursor is rejected cleanly.
    let bad = QueryRequest {
        text: Some("water".into()),
        cursor: Some("not-a-valid-cursor".into()),
        no_semantic: true,
        ..QueryRequest::default()
    };
    assert!(matches!(
        execute_query(&env.catalog, &env.config, &bad, None),
        Err(QueryError::InvalidRequest(_))
    ));
}

// ---- Test 8: `inspect` < 16 KiB + external clip similarity without import ----

#[test]
fn u5_8_inspect_under_16kib_and_external_clip_similarity_without_import() {
    let mut env = TestEnv::new();
    // Create a rich 12 s file with splashes (many onsets) and long metadata to test <16 KiB bound.
    let long_desc = "Dense cascading water droplets over granite ledges. ".repeat(40);
    let splash_take = peaky_splashes(48_000, 12.0, 0.7, 2, 81);
    env.write_fixture_wav(
        "WATRSplsh_Example - Granite Splash 01.wav",
        48_000,
        2,
        &splash_take,
        (
            "WATRSplsh",
            "WATER",
            "SPLASH",
            "Granite Splash 01",
            "splash droplets impacts bright water",
            &long_desc,
        ),
    );
    let bright_take = bright_spray(48_000, 4.0, 0.35, 2, 82);
    env.write_fixture_wav(
        "MAGElem_Example - Glassy Mist 01.wav",
        48_000,
        2,
        &bright_take,
        (
            "MAGElem",
            "WATER",
            "SPRAY",
            "Glassy Mist 01",
            "mist spray bright airy",
            "Bright glassy mist spray",
        ),
    );
    let dark_take = dark_tone(48_000, 4.0, 95.0, 0.3, 2);
    env.write_fixture_wav(
        "WATRUndr_Example - Abyssal Sub 01.wav",
        48_000,
        2,
        &dark_take,
        (
            "WATRUndr",
            "WATER",
            "UNDERWATER",
            "Abyssal Sub 01",
            "underwater sub bass dark",
            "Deep underwater sub bass",
        ),
    );
    env.scan_and_analyze();

    let (_worker, launcher) = env.start_fake_worker("u5_8.sock", FakeModel::default());
    env.embed_all(&launcher);

    // Part A: `inspect` stays strictly under 16 KiB, both plain and with on-demand media.
    let splash_file = env
        .catalog
        .file_by_path("water", "WATRSplsh_Example - Granite Splash 01.wav")
        .unwrap()
        .unwrap();
    let splash_region = &env.catalog.regions_for_file(splash_file.id).unwrap()[0];

    let plain = inspect_region(&env.catalog, &env.config, &splash_region.key, &InspectOptions::default()).unwrap();
    let plain_json = serde_json::to_vec(&plain).unwrap();
    assert!(
        plain_json.len() < MAX_INSPECT_JSON_BYTES,
        "inspect JSON exceeded 16 KiB: {} bytes",
        plain_json.len()
    );
    assert!(plain.band_grid.is_some());
    assert!(plain.loudness.rms_db.is_some());
    assert!(plain.spectrum.centroid_hz.is_some());
    assert!(plain.vector_present);
    assert_eq!(plain.evidence.audition, AuditionStatus::None);
    assert!(!plain.provenance.is_empty());

    // On-demand waveform, spectrogram, and playable WAV excerpt.
    let media_opts = InspectOptions {
        waveform: true,
        spectrogram: true,
        excerpt: true,
        ..InspectOptions::default()
    };
    let with_media = inspect_region(&env.catalog, &env.config, &splash_region.key, &media_opts).unwrap();
    let media_json = serde_json::to_vec(&with_media).unwrap();
    assert!(
        media_json.len() < MAX_INSPECT_JSON_BYTES,
        "inspect-with-media JSON exceeded 16 KiB: {} bytes",
        media_json.len()
    );
    let media = with_media.media.as_ref().expect("media requested");
    let wf = media.waveform.as_ref().expect("waveform path");
    let sp = media.spectrogram.as_ref().expect("spectrogram path");
    let ex = media.excerpt.as_ref().expect("excerpt path");
    assert!(wf.path.is_file() && !wf.cached);
    assert!(sp.path.is_file() && !sp.cached);
    assert!(ex.path.is_file() && !ex.cached);
    assert_eq!(ex.frames, splash_region.end_frame - splash_region.start_frame);

    // Second call hits the cache for all three media assets.
    let cached_media = inspect_region(&env.catalog, &env.config, &splash_region.key, &media_opts)
        .unwrap()
        .media
        .unwrap();
    assert!(cached_media.waveform.unwrap().cached);
    assert!(cached_media.spectrogram.unwrap().cached);
    assert!(cached_media.excerpt.unwrap().cached);

    // Part B: External clip similarity recovers known related take WITHOUT importing into catalog.
    let ext_path = env.root.join("external_reference_mist.wav");
    let ext_audio = bright_spray(48_000, 3.5, 0.35, 2, 999);
    write_wav(
        &ext_path,
        WavSpec {
            sample_rate: 48_000,
            channels: 2,
            format: SampleFormat::Pcm16,
        },
        &ext_audio,
        &[],
    )
    .unwrap();

    let files_before = env.catalog.files(&FileFilter::default()).unwrap().len();
    let regions_before = env.catalog.region_count(&Default::default()).unwrap();

    let mut sim_req = SimilarRequest::for_external_clip(ExternalClip {
        path: ext_path,
        start_frame: None,
        end_frame: None,
        start_s: Some(0.5),
        end_s: Some(2.5),
    });
    sim_req.focus = SimilarFocus::SpectralBalance;

    let sim_resp = find_similar(&env.catalog, &env.config, &sim_req, Some(&launcher)).unwrap();
    assert!(!sim_resp.reference.imported_into_catalog);
    assert_eq!(sim_resp.reference.kind, "external_clip");
    assert!(!sim_resp.results.is_empty());
    assert_eq!(
        sim_resp.results[0].text.fx_name.as_deref(),
        Some("Glassy Mist 01"),
        "expected Glassy Mist 01 as top match for external bright mist reference"
    );
    assert_eq!(sim_resp.semantic.status, SemanticStatus::Available);

    // Catalog must be completely untouched.
    let files_after = env.catalog.files(&FileFilter::default()).unwrap().len();
    let regions_after = env.catalog.region_count(&Default::default()).unwrap();
    assert_eq!(files_before, files_after, "external clip was imported into files table");
    assert_eq!(regions_before, regions_after, "external clip created catalog regions");
}

// ---- Test 9: Resumable embedding with interruption, zero duplicates, checkpoint reset ----

#[test]
fn embed_resumes_after_interruption_without_duplicates_and_resets_on_checkpoint_change() {
    let mut env = TestEnv::new();
    for i in 1..=5 {
        let s = bright_spray(48_000, 2.5, 0.25, 2, 200 + i);
        env.write_fixture_wav(
            &format!("WATR_Clip 0{i}.wav"),
            48_000,
            2,
            &s,
            ("WATR", "WATER", "SPRAY", &format!("Clip 0{i}"), "water", "Fixture clip"),
        );
    }
    env.scan_and_analyze();
    let total_regions = env.catalog.region_count(&Default::default()).unwrap() as usize;
    assert!(total_regions >= 5);

    let (_worker1, launcher1) = env.start_fake_worker(
        "emb1.sock",
        FakeModel {
            checkpoint_sha256: "ckpt-v1".into(),
            ..FakeModel::default()
        },
    );

    // Run 1: interrupt after 2 files.
    let mut client1 = launcher1.connect().unwrap();
    let err = embed_pending(
        &mut env.catalog,
        &env.config,
        &mut client1,
        &EmbedOptions {
            batch_size: 2,
            threads: 2,
            ..EmbedOptions::default()
        },
        &mut |p| {
            if p.done >= 2 {
                Control::Stop
            } else {
                Control::Continue
            }
        },
    );
    assert!(matches!(err, Err(QueryError::Interrupted)));
    // Pending rows are persisted, but nothing was published half-baked yet.
    let shard_dir = library_shard_dir(&env.config, "water");
    assert!(load_shard(&shard_dir).unwrap().is_none());

    // Run 2: resume to completion.
    let report = embed_pending(
        &mut env.catalog,
        &env.config,
        &mut client1,
        &EmbedOptions {
            batch_size: 2,
            threads: 2,
            ..EmbedOptions::default()
        },
        &mut |_| Control::Continue,
    )
    .unwrap();
    assert!(report.regions_skipped > 0, "resumed run should skip already-pending regions");
    assert_eq!(report.remaining_files, 0);
    assert_eq!(report.libraries.len(), 1);
    assert!(report.libraries[0].published);
    assert_eq!(report.libraries[0].shard_vectors, total_regions);

    let snap = load_shard(&shard_dir).unwrap().expect("published shard");
    assert_eq!(snap.len(), total_regions);
    let unique: HashSet<&String> = snap.keys.iter().collect();
    assert_eq!(unique.len(), total_regions, "duplicate region keys in shard");
    assert_eq!(snap.identity.checkpoint_sha256, "ckpt-v1");

    // All catalog files are now marked `embedded`.
    let files = env.catalog.files(&FileFilter::default()).unwrap();
    assert!(files.iter().all(|f| f.state == FileState::Embedded));

    // Run 3: idempotent no-op when everything is already embedded.
    let noop = embed_pending(
        &mut env.catalog,
        &env.config,
        &mut client1,
        &EmbedOptions::default(),
        &mut |_| Control::Continue,
    )
    .unwrap();
    assert_eq!(noop.regions_embedded, 0);
    assert!(!noop.libraries[0].published);

    // Run 4: worker switches to checkpoint v2 -> demotes old embedded state and rebuilds cleanly.
    let (_worker2, launcher2) = env.start_fake_worker(
        "emb2.sock",
        FakeModel {
            checkpoint_sha256: "ckpt-v2".into(),
            ..FakeModel::default()
        },
    );
    let mut client2 = WorkerClient::connect(&launcher2.socket).unwrap();
    let rebuilt = embed_pending(
        &mut env.catalog,
        &env.config,
        &mut client2,
        &EmbedOptions::default(),
        &mut |_| Control::Continue,
    )
    .unwrap();
    assert!(rebuilt.libraries[0].checkpoint_reset);
    assert!(rebuilt.libraries[0].published);
    assert_eq!(rebuilt.libraries[0].shard_vectors, total_regions);
    let snap2 = load_shard(&shard_dir).unwrap().unwrap();
    assert_eq!(snap2.identity.checkpoint_sha256, "ckpt-v2");
    assert_eq!(snap2.len(), total_regions);

    // Querying v2 shard with v1 worker refuses to mix checkpoints and degrades gracefully.
    let q = QueryRequest {
        text: Some("water".into()),
        limit: 5,
        ..QueryRequest::default()
    };
    let resp = execute_query(&env.catalog, &env.config, &q, Some(&launcher1)).unwrap();
    assert!(resp
        .degraded
        .iter()
        .any(|d| d.reason == "checkpoint_mismatch"));
    assert!(!resp.results.is_empty(), "lexical fallback still serves hits");
}

// ---- Test 10: Settled read wrappers (`*_at`) record `catalog_open` timing ----

#[test]
fn settled_catalog_entrypoints_execute_query_similar_and_inspect() {
    let mut env = TestEnv::new();
    let s = bright_spray(48_000, 2.0, 0.3, 2, 301);
    env.write_fixture_wav(
        "WATR_Settled 01.wav",
        48_000,
        2,
        &s,
        ("WATR", "WATER", "SPRAY", "Settled 01", "settled water", "Settled read test"),
    );
    let s2 = bright_spray(48_000, 2.0, 0.25, 2, 302);
    env.write_fixture_wav(
        "WATR_Settled 02.wav",
        48_000,
        2,
        &s2,
        ("WATR", "WATER", "SPRAY", "Settled 02", "settled water", "Second settled file"),
    );
    env.scan_and_analyze();
    let region_key = env
        .catalog
        .regions(&Default::default())
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
        .key;

    let q_resp = execute_query_at(
        &env.config,
        &QueryRequest {
            text: Some("settled".into()),
            no_semantic: true,
            ..QueryRequest::default()
        },
        None,
    )
    .unwrap();
    assert!(!q_resp.results.is_empty());
    assert!(q_resp.timings_ms.contains_key("catalog_open"));

    let sim_resp = find_similar_at(
        &env.config,
        &SimilarRequest::for_region(&region_key),
        None,
    )
    .unwrap();
    assert!(!sim_resp.results.is_empty());
    assert!(sim_resp.timings_ms.contains_key("catalog_open"));

    let insp = inspect_region_at(&env.config, &region_key, &InspectOptions::default()).unwrap();
    assert_eq!(insp.region_key, region_key);
    assert!(insp.timings_ms.contains_key("catalog_open"));
}

// ---- Test 11: UCS filters + AcousticTarget fusion + SimilarFocus modes ----

#[test]
fn ucs_filters_acoustic_target_and_similar_focus_modes_rank_accurately() {
    let mut env = TestEnv::new();
    // 1. Steady dark low-frequency loopable water bed (high loop_seam, low centroid, 0 onsets).
    let steady_dark = dark_tone(48_000, 4.0, 120.0, 0.25, 2);
    env.write_fixture_wav(
        "WATRUndr_Example - Steady Sub Bed 01.wav",
        48_000,
        2,
        &steady_dark,
        ("WATRUndr", "WATER", "UNDERWATER", "Steady Sub Bed 01", "water bed steady", "Steady underwater bed"),
    );
    // 2. Bright steady spray (high centroid, steady).
    let steady_bright = bright_spray(48_000, 4.0, 0.25, 2, 401);
    env.write_fixture_wav(
        "MAGElem_Example - Steady Bright Spray 01.wav",
        48_000,
        2,
        &steady_bright,
        ("MAGElem", "WATER", "SPRAY", "Steady Bright Spray 01", "water spray bright", "Steady bright spray"),
    );
    // 3. Rhythmic peaky splashes (many onsets, sharp attack/crest).
    let rhythmic = peaky_splashes(48_000, 4.0, 0.7, 2, 402);
    env.write_fixture_wav(
        "WATRSplsh_Example - Rhythmic Plops 01.wav",
        48_000,
        2,
        &rhythmic,
        ("WATRSplsh", "WATER", "SPLASH", "Rhythmic Plops 01", "water drops rhythmic", "Rhythmic water hits"),
    );
    env.scan_and_analyze();

    // UCS sub_category filter restricts strictly to SPRAY.
    let ucs_req = QueryRequest {
        text: Some("water".into()),
        filters: QueryFilters {
            sub_category: Some("SPRAY".into()),
            ..QueryFilters::default()
        },
        no_semantic: true,
        ..QueryRequest::default()
    };
    let ucs_resp = execute_query(&env.catalog, &env.config, &ucs_req, None).unwrap();
    assert!(!ucs_resp.results.is_empty());
    assert!(ucs_resp
        .results
        .iter()
        .all(|h| h.text.sub_category.as_deref() == Some("SPRAY")));

    // AcousticTarget with prefer_steady + low centroid ranks Steady Sub Bed #1.
    let aco_req = QueryRequest {
        text: Some("water".into()),
        acoustic_target: Some(sl_query::AcousticTarget {
            centroid_hz: Some(150.0),
            prefer_steady: true,
            ..Default::default()
        }),
        no_semantic: true,
        ..QueryRequest::default()
    };
    let aco_resp = execute_query(&env.catalog, &env.config, &aco_req, None).unwrap();
    assert_eq!(
        aco_resp.results[0].text.fx_name.as_deref(),
        Some("Steady Sub Bed 01")
    );
    assert!(aco_resp.results[0].evidence.measurement);

    // SimilarFocus::Rhythm on an external rhythmic clip recovers Rhythmic Plops #1
    // even with no semantic worker running!
    let ext_rhythm = env.root.join("ext_rhythm.wav");
    let ext_samples = peaky_splashes(48_000, 3.0, 0.65, 2, 499);
    write_wav(
        &ext_rhythm,
        WavSpec {
            sample_rate: 48_000,
            channels: 2,
            format: SampleFormat::Pcm16,
        },
        &ext_samples,
        &[],
    )
    .unwrap();
    let mut sim_rhythm = SimilarRequest::for_external_clip(ExternalClip {
        path: ext_rhythm,
        start_frame: None,
        end_frame: None,
        start_s: None,
        end_s: None,
    });
    sim_rhythm.focus = SimilarFocus::Rhythm;
    sim_rhythm.no_semantic = true;
    let sim_resp = find_similar(&env.catalog, &env.config, &sim_rhythm, None).unwrap();
    assert_eq!(
        sim_resp.results[0].text.fx_name.as_deref(),
        Some("Rhythmic Plops 01"),
        "Rhythm focus should recover rhythmic splashes first"
    );

    // SimilarFocus::Texture on an external steady dark clip recovers Steady Sub Bed #1.
    let ext_tex = env.root.join("ext_tex.wav");
    let tex_samples = dark_tone(48_000, 3.0, 125.0, 0.25, 2);
    write_wav(
        &ext_tex,
        WavSpec {
            sample_rate: 48_000,
            channels: 2,
            format: SampleFormat::Pcm16,
        },
        &tex_samples,
        &[],
    )
    .unwrap();
    let mut sim_tex = SimilarRequest::for_external_clip(ExternalClip {
        path: ext_tex,
        start_frame: None,
        end_frame: None,
        start_s: None,
        end_s: None,
    });
    sim_tex.focus = SimilarFocus::Texture;
    sim_tex.no_semantic = true;
    let tex_resp = find_similar(&env.catalog, &env.config, &sim_tex, None).unwrap();
    assert_eq!(
        tex_resp.results[0].text.fx_name.as_deref(),
        Some("Steady Sub Bed 01"),
        "Texture focus should recover steady dark bed first"
    );
}
