//! End-to-end CLI integration tests exercising every `sound-library` command
//! in isolated temporary sandboxes with synthetic WAV fixtures and `FakeWorker`.
//! Never reads `~/.config/sound-library/config.toml` or touches real audio libraries.

use serde_json::{json, Value};
use sl_dsp::wav::{wav_bytes, SampleFormat, WavSpec};
use sl_vector::testing::{FakeModel, FakeWorker};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Sandbox {
    dir: tempfile::TempDir,
    config: PathBuf,
    library: PathBuf,
    data: PathBuf,
    ledger: PathBuf,
    worker_socket: PathBuf,
}

impl Sandbox {
    fn new() -> Sandbox {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("Sound Library").join("Water Fixture");
        std::fs::create_dir_all(&library).unwrap();
        let data = dir.path().join("data");
        let ledger = dir.path().join("ledger.sqlite");
        let worker_socket = dir.path().join("worker.sock");
        let config = dir.path().join("config.toml");
        let sb = Sandbox { dir, config, library, data, ledger, worker_socket };
        sb.write_config(None);
        sb
    }

    fn write_config(&self, worker_program: Option<&Path>) {
        let prog_line = match worker_program {
            Some(p) => format!("worker_program = {:?}\n", p),
            None => String::new(),
        };
        let text = format!(
            "data_root = {:?}\nledger_path = {:?}\njournal_mode = \"wal\"\nworker_socket = {:?}\n{prog_line}\n\
             [[libraries]]\nid = \"water\"\nname = \"Water Fixture\"\nroot = {:?}\nsheet = \"list.csv\"\n",
            self.data, self.ledger, self.worker_socket, self.library,
        );
        std::fs::write(&self.config, text).unwrap();
    }

    fn run(&self, args: &[&str]) -> (i32, Value, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_sound-library"))
            .args(args)
            .env("SOUND_LIBRARY_CONFIG", &self.config)
            .env_remove("SOUND_LIBRARY_WORKER_SOCKET")
            .env_remove("SOUND_LIBRARY_WORKER")
            .env_remove("HOME")
            .current_dir(self.dir.path())
            .output()
            .expect("run sound-library");
        let stdout = String::from_utf8(out.stdout).unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        let value: Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}):\nstdout={stdout}\nstderr={stderr}"));
        (out.status.code().unwrap(), value, stdout, stderr)
    }

    fn run_with_stdin(&self, args: &[&str], stdin_bytes: &[u8]) -> (i32, Value, String) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_sound-library"))
            .args(args)
            .env("SOUND_LIBRARY_CONFIG", &self.config)
            .env_remove("SOUND_LIBRARY_WORKER_SOCKET")
            .env_remove("SOUND_LIBRARY_WORKER")
            .env_remove("HOME")
            .current_dir(self.dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn sound-library");
        child.stdin.as_mut().unwrap().write_all(stdin_bytes).unwrap();
        let out = child.wait_with_output().unwrap();
        let stdout = String::from_utf8(out.stdout).unwrap();
        let value: Value = serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}): {stdout}"));
        (out.status.code().unwrap(), value, stdout)
    }

    fn add_tone_wav(&self, rel: &str, freq_hz: f64, seconds: f64, rate: u32, channels: u16, amp: f32) -> PathBuf {
        let path = self.library.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let frames = (seconds * rate as f64).round() as usize;
        let mut samples = Vec::with_capacity(frames * channels as usize);
        for i in 0..frames {
            let s = amp * (2.0 * std::f64::consts::PI * freq_hz * i as f64 / rate as f64).sin() as f32;
            for _ in 0..channels {
                samples.push(s);
            }
        }
        let spec = WavSpec { sample_rate: rate, channels, format: SampleFormat::Pcm16 };
        std::fs::write(&path, wav_bytes(spec, &samples, &[])).unwrap();
        path
    }

    fn add_noise_wav(&self, rel: &str, seed: u32, seconds: f64, rate: u32, channels: u16, bright: bool) -> PathBuf {
        let path = self.library.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let frames = (seconds * rate as f64).round() as usize;
        let mut state = seed.wrapping_mul(747796405).wrapping_add(2891336453);
        let mut prev = 0.0f32;
        let mut samples = Vec::with_capacity(frames * channels as usize);
        for _ in 0..frames {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let white = ((state >> 8) as f32 / (1u32 << 23) as f32 - 1.0) * 0.25;
            let s = if bright {
                // High-pass differentiate for bright spray texture.
                let v = (white - prev) * 0.7;
                prev = white;
                v
            } else {
                // One-pole low-pass for deep underwater rumble.
                prev = prev * 0.96 + white * 0.04;
                prev * 3.0
            };
            for _ in 0..channels {
                samples.push(s);
            }
        }
        let spec = WavSpec { sample_rate: rate, channels, format: SampleFormat::Pcm16 };
        std::fs::write(&path, wav_bytes(spec, &samples, &[])).unwrap();
        path
    }

    fn seed_water_fixture(&self) {
        self.add_noise_wav("Designed/WATRTurb_Example - Basin Swirl 01.wav", 11, 12.0, 48_000, 2, false);
        self.add_noise_wav("Designed/WATRSpra_Example - Fine Mist Spray 01.wav", 22, 4.0, 48_000, 2, true);
        self.add_tone_wav("Designed/WATRSurf_Example - Steady Stream 01.wav", 320.0, 4.0, 48_000, 2, 0.25);
        self.add_tone_wav("Designed/WATRSplsh_Example - Big Splash 01.wav", 900.0, 2.0, 48_000, 2, 0.35);
        std::fs::write(
            self.library.join("list.csv"),
            "Filename,CatID,Category,SubCategory,FXName,Keywords,Description\n\
             WATRTurb_Example - Basin Swirl 01.wav,WATRTurb,WATER,TURBULENT,Basin Swirl 01,swirl steady wash,Steady churning basin swirl wake\n\
             WATRSpra_Example - Fine Mist Spray 01.wav,WATRSpra,WATER,SPRAY,Fine Mist Spray 01,spray fizz mist,Bright fine water spray mist\n\
             WATRSurf_Example - Steady Stream 01.wav,WATRSurf,WATER,STREAM,Steady Stream 01,stream calm flow,Smooth calm water stream flow\n\
             WATRSplsh_Example - Big Splash 01.wav,WATRSplsh,WATER,SPLASH,Big Splash 01,splash stream impact,Heavy water splash in a stream\n\
             WATRSurf_Example - Gentle Cove Laps 01.wav,WATRSurf,WATER,SURF,Gentle Cove Laps 01,gentle cove laps,Gentle cove laps on shore\n",
        )
        .unwrap();
    }
}

fn assert_envelope(v: &Value, command: &str) {
    assert_eq!(v["schema"], "sound-library/v1", "{v}");
    assert_eq!(v["command"], command, "{v}");
    assert!(v["ok"].is_boolean(), "{v}");
    assert!(v["results"].is_array(), "{v}");
    assert!(v["degraded"].is_array(), "{v}");
    assert!(v["next"].is_array(), "{v}");
    assert!(v["timings_ms"].is_object(), "{v}");
    assert!(v["timings_ms"]["total"].is_number(), "{v}");
}

fn find_status_item<'a>(v: &'a Value, kind: &str, id: &str) -> &'a Value {
    v["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["kind"] == kind && r["id"] == id)
        .unwrap_or_else(|| panic!("missing status item {kind}/{id}: {v}"))
}

fn strings(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
        Value::Object(o) => o.iter().for_each(|(k, x)| {
            out.push(k.clone());
            strings(x, out);
        }),
        _ => {}
    }
}

fn assert_no_private_paths(v: &Value, sb: &Sandbox) {
    let mut all = Vec::new();
    strings(v, &mut all);
    for s in &all {
        assert!(!s.contains(&sb.dir.path().to_string_lossy().to_string()), "leaked temp path: {s}");
        assert!(!s.contains(&sb.library.to_string_lossy().to_string()), "leaked library path: {s}");
    }
}

#[test]
fn end_to_end_embed_status_query_similar_inspect_and_excerpt() {
    let sb = Sandbox::new();
    sb.seed_water_fixture();

    let (code, v, _, _) = sb.run(&["scan"]);
    assert_envelope(&v, "scan");
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["coverage"]["playable"], 4);
    assert_eq!(v["coverage"]["listed_only"], 1);

    let (code, v, _, _) = sb.run(&["analyze"]);
    assert_envelope(&v, "analyze");
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["coverage"]["analyzed"], 4);

    // Status before embedding: pending_embedding > 0, suggests `sound-library embed`, worker not running.
    let (code, v, _, _) = sb.run(&["status"]);
    assert_envelope(&v, "status");
    assert_eq!(code, 0, "{v}");
    assert_eq!(find_status_item(&v, "store", "vectors")["state"], "uninitialized");
    let lib_item = find_status_item(&v, "library", "water");
    assert!(lib_item["pending_embedding"].as_u64().unwrap() > 0, "{v}");
    assert!(v["next"].as_array().unwrap().iter().any(|n| n["command"] == "sound-library embed"));
    assert_no_private_paths(&v, &sb);

    // Query with worker stopped degrades semantic cleanly and returns lexical + listed-only.
    let (code, v, _, _) = sb.run(&["query", "gentle cove laps"]);
    assert_envelope(&v, "query");
    assert_eq!(code, 3, "stopped worker degrades query: {v}");
    assert_eq!(v["results"][0]["semantic"]["status"], "unavailable");
    assert!(!v["results"][0]["listed_only"].as_array().unwrap().is_empty(), "{v}");

    // Start FakeWorker and embed with --progress.
    let _worker = FakeWorker::start_with(&sb.worker_socket, FakeModel::default());

    let (code, v, _, stderr) = sb.run(&["--progress", "embed", "--no-start", "--batch-size", "4", "--threads", "2"]);
    assert_envelope(&v, "embed");
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["results"][0]["files_embedded"], 4);
    assert!(v["results"][0]["regions_embedded"].as_u64().unwrap() >= 5, "{v}");
    assert!(!stderr.trim().is_empty(), "expected progress JSON lines on stderr");
    for line in stderr.lines() {
        let p: Value = serde_json::from_str(line).expect("progress line must be JSON");
        assert!(p.get("progress").is_some(), "{p}");
    }

    // Status after embedding with worker running: vectors available, pending_embedding == 0, worker available.
    let (code, v, _, _) = sb.run(&["status"]);
    assert_envelope(&v, "status");
    assert_eq!(code, 0, "{v}");
    assert_eq!(find_status_item(&v, "store", "vectors")["state"], "available");
    assert!(find_status_item(&v, "store", "vectors")["total_vectors"].as_u64().unwrap() >= 5);
    assert_eq!(find_status_item(&v, "worker", "embedding")["state"], "available");
    assert_eq!(find_status_item(&v, "worker", "embedding")["model"], "fake/sl-worker-test");
    assert_eq!(find_status_item(&v, "library", "water")["pending_embedding"], 0);
    assert_no_private_paths(&v, &sb);

    // Hybrid query with exclusion (AE3) and negative LUFS filter.
    let (code, v, _, _) = sb.run(&[
        "query",
        "stream",
        "--exclude",
        "splash",
        "--min-lufs",
        "-60",
        "--max-lufs",
        "0",
        "--limit",
        "2",
    ]);
    assert_envelope(&v, "query");
    assert_eq!(code, 0, "{v}");
    let qres = &v["results"][0];
    assert_eq!(qres["semantic"]["status"], "available");
    assert!(qres["exclusions"]["lexical_removed"].as_u64().unwrap() >= 1, "{v}");
    let hits = qres["hits"].as_array().unwrap();
    assert!(!hits.is_empty(), "{v}");
    assert_eq!(hits[0]["evidence"]["audition"], "none");
    let first_key = hits[0]["region_key"].as_str().unwrap().to_string();

    // Paging with --cursor returns no repeats.
    let (code, v_page1, _, _) = sb.run(&["query", "--category", "WATER", "--limit", "2"]);
    assert_eq!(code, 0, "{v_page1}");
    let page1_keys: Vec<String> = v_page1["results"][0]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["region_key"].as_str().unwrap().to_string())
        .collect();
    if let Some(cursor) = v_page1["results"][0]["paging"]["next_cursor"].as_str() {
        let (code, v_page2, _, _) = sb.run(&["query", "--category", "WATER", "--limit", "2", "--cursor", cursor]);
        assert_eq!(code, 0, "{v_page2}");
        for h in v_page2["results"][0]["hits"].as_array().unwrap() {
            let k = h["region_key"].as_str().unwrap().to_string();
            assert!(!page1_keys.contains(&k), "cursor repeated region {k}");
        }
    }

    // Similar by region key with focus.
    let (code, v, _, _) = sb.run(&["similar", "--region", &first_key, "--focus", "spectral-balance", "--limit", "5"]);
    assert_envelope(&v, "similar");
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["results"][0]["focus"], "spectral_balance");
    assert!(!v["results"][0]["hits"].as_array().unwrap().is_empty(), "{v}");

    // Similar by external clip without importing into catalog.
    let ext_path = sb.dir.path().join("external_ref.wav");
    let ext_samples: Vec<f32> = (0..48_000)
        .map(|i| 0.25 * (2.0 * std::f64::consts::PI * 320.0 * i as f64 / 48_000.0).sin() as f32)
        .collect();
    std::fs::write(
        &ext_path,
        wav_bytes(WavSpec { sample_rate: 48_000, channels: 1, format: SampleFormat::Pcm16 }, &ext_samples, &[]),
    )
    .unwrap();
    let (code, v, _, _) = sb.run(&[
        "similar",
        "--file",
        ext_path.to_str().unwrap(),
        "--start-s",
        "0.0",
        "--end-s",
        "0.8",
        "--focus",
        "texture",
    ]);
    assert_envelope(&v, "similar");
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["results"][0]["reference"]["imported_into_catalog"], false);
    assert!(!v["results"][0]["hits"].as_array().unwrap().is_empty(), "{v}");

    // Inspect with --waveform --spectrogram --excerpt stays strictly under 16 KiB.
    let (code, v, stdout, _) = sb.run(&["inspect", &first_key, "--waveform", "--spectrogram", "--excerpt"]);
    assert_envelope(&v, "inspect");
    assert_eq!(code, 0, "{v}");
    assert!(stdout.len() < sl_query::MAX_INSPECT_JSON_BYTES, "inspect envelope exceeded 16 KiB: {}", stdout.len());
    let media = &v["results"][0]["media"];
    assert!(Path::new(media["waveform"]["path"].as_str().unwrap()).is_file());
    assert!(Path::new(media["spectrogram"]["path"].as_str().unwrap()).is_file());
    assert!(Path::new(media["excerpt"]["path"].as_str().unwrap()).is_file());

    // Excerpt with resampling to 48 kHz and explicit --out + BLAKE3 digest verification.
    let out_wav = sb.dir.path().join("cut.wav");
    let (code, v, _, _) = sb.run(&[
        "excerpt",
        &first_key,
        "--pad-ms",
        "50",
        "--rate",
        "48000",
        "--out",
        out_wav.to_str().unwrap(),
    ]);
    assert_envelope(&v, "excerpt");
    assert_eq!(code, 0, "{v}");
    assert!(out_wav.is_file());
    let actual_hash = blake3::hash(&std::fs::read(&out_wav).unwrap()).to_hex().to_string();
    assert_eq!(v["results"][0]["blake3"], actual_hash);
    assert_eq!(v["results"][0]["sample_rate"], 48_000);
    let decoded = sl_dsp::decode_file(&out_wav).unwrap();
    assert_eq!(decoded.frames(), v["results"][0]["frames"].as_u64().unwrap());

    // Excerpt refuses writing inside a configured library root.
    let forbidden_out = sb.library.join("do_not_write.wav");
    let (code, v, _, _) = sb.run(&["excerpt", &first_key, "--out", forbidden_out.to_str().unwrap()]);
    assert_eq!(code, 2, "{v}");
    assert!(!forbidden_out.exists());

    // Bench on real library + running worker + synthetic scale vectors.
    let (code, v, _, _) = sb.run(&[
        "bench",
        "--iterations",
        "8",
        "--warmup",
        "2",
        "--scale-vectors",
        "200",
        "--scale-dim",
        "32",
        "--scale-queries",
        "8",
    ]);
    assert_envelope(&v, "bench");
    assert_eq!(code, 0, "{v}");
    let brep = &v["results"][0];
    assert_eq!(brep["real_library"]["lexical"]["status"], "available");
    assert!(brep["real_library"]["lexical"]["latency_ms"]["p95_ms"].is_number());
    assert_eq!(brep["real_library"]["text_embed"]["status"], "available");
    assert_eq!(brep["real_library"]["vector_shards"][0]["status"], "available");
    assert!(brep["real_library"]["vector_shards"][0]["unfiltered"]["recall_at_k_mean"].as_f64().unwrap() >= 0.95);
    assert_eq!(brep["synthetic_scale"]["synthetic"], true);
    assert_eq!(brep["synthetic_scale"]["vectors"], 200);
    assert_eq!(brep["synthetic_scale"]["dim"], 32);
    assert!(brep["synthetic_scale"]["unfiltered"]["recall_at_k_mean"].as_f64().unwrap() >= 0.95);
    assert!(brep["synthetic_scale"]["broad_filter_25pct"]["recall_at_k_mean"].as_f64().unwrap() >= 0.95);
    assert_eq!(brep["synthetic_scale"]["narrow_filter_10pct"]["used_exact_fallback"], true);
    assert_eq!(brep["synthetic_scale"]["narrow_filter_10pct"]["recall_at_k_mean"], 1.0);
}

#[test]
fn compare_lifecycle_stale_revision_undo_and_detached_open_http() {
    let sb = Sandbox::new();
    let wav_a = sb.dir.path().join("cand_a.wav");
    let wav_b = sb.dir.path().join("cand_b.wav");
    let samples_a: Vec<f32> = (0..24_000)
        .map(|i| 0.2 * (2.0 * std::f64::consts::PI * 220.0 * i as f64 / 48_000.0).sin() as f32)
        .collect();
    let samples_b: Vec<f32> = (0..24_000)
        .map(|i| 0.2 * (2.0 * std::f64::consts::PI * 440.0 * i as f64 / 48_000.0).sin() as f32)
        .collect();
    let spec = WavSpec { sample_rate: 48_000, channels: 1, format: SampleFormat::Pcm16 };
    std::fs::write(&wav_a, wav_bytes(spec, &samples_a, &[])).unwrap();
    std::fs::write(&wav_b, wav_bytes(spec, &samples_b, &[])).unwrap();

    let comp_spec = json!({
        "project_id": "example-game",
        "brief_id": "example-wake",
        "brief_title": "Close wake",
        "title": "Wake options",
        "round": "Round 1",
        "question": "Which wake sits cleanest under the hull?",
        "switch": "aligned",
        "recommend": { "label": "B", "reason": "Cleaner upper body" },
        "candidates": [
            { "label": "A", "title": "Current bed", "audio": wav_a.to_str().unwrap() },
            { "label": "B", "title": "Close natural wake", "audio": wav_b.to_str().unwrap() }
        ]
    });

    // Create via stdin `-`.
    let (code, v, _) = sb.run_with_stdin(&["compare", "create", "--spec", "-"], comp_spec.to_string().as_bytes());
    assert_envelope(&v, "compare");
    assert_eq!(code, 0, "{v}");
    let cid = v["results"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(v["results"][0]["revision"], 1);
    assert_eq!(v["results"][0]["state"], "open");

    // Status now reports ledger available with 1 open comparison.
    let (code, st, _, _) = sb.run(&["status"]);
    assert_eq!(code, 0, "{st}");
    let ledger_st = find_status_item(&st, "store", "ledger");
    assert_eq!(ledger_st["state"], "available");
    assert_eq!(ledger_st["open_comparisons"], 1);

    // List and show.
    let (code, v, _, _) = sb.run(&["compare", "list"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["results"].as_array().unwrap().len(), 1);

    let (code, v, _, _) = sb.run(&["compare", "show", &cid]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["results"][0]["id"], cid);
    assert_eq!(v["results"][0]["history"].as_array().unwrap().len(), 1);

    // Choose B at revision 1 -> revision 2.
    let (code, v, _, _) = sb.run(&[
        "compare", "choose", &cid, "B", "--revision", "1", "--note", "Less fizz", "--actor", "human",
    ]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["results"][0]["revision"], 2);
    assert_eq!(v["results"][0]["state"], "chosen");
    assert_eq!(v["results"][0]["chosen"], "B");

    // Stale revision 1 is refused (AE4) and B remains.
    let (code, v, _, _) = sb.run(&["compare", "choose", &cid, "A", "--revision", "1"]);
    assert_eq!(code, 1, "{v}");
    assert_eq!(v["ok"], false);
    assert_eq!(v["error"]["code"], "stale_revision");
    assert_eq!(v["results"][0]["chosen"], "B");
    assert_eq!(v["results"][0]["revision"], 2);

    // Note at revision 2 -> revision 3.
    let (code, v, _, _) = sb.run(&["compare", "note", &cid, "--revision", "2", "Keep B for cruise"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["results"][0]["revision"], 3);
    assert_eq!(v["results"][0]["note"], "Keep B for cruise");

    // Undo at revision 3 -> revision 4.
    let (code, v, _, _) = sb.run(&["compare", "undo", &cid, "--revision", "3"]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["results"][0]["revision"], 4);

    // Open detached server -> returns immediately with URL/port/pid, serves HTTP on loopback.
    let (code, v, _, _) = sb.run(&["compare", "open", &cid, "--port", "0", "--idle-seconds", "15"]);
    assert_envelope(&v, "compare");
    assert_eq!(code, 0, "{v}");
    let url = v["results"][0]["url"].as_str().unwrap().to_string();
    let port = v["results"][0]["port"].as_u64().unwrap() as u16;
    let pid = v["results"][0]["pid"].as_u64().unwrap();
    assert!(url.starts_with("http://127.0.0.1:"), "{url}");
    assert_eq!(v["results"][0]["comparison_id"], cid);
    assert_eq!(v["results"][0]["revision"], 4);

    // Verify HTTP response from the detached review server.
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect to detached review server");
    let req = format!(
        "GET /api/comparison HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).unwrap();
    assert!(resp.starts_with("HTTP/1.1 200"), "unexpected HTTP reply: {resp}");
    let body = resp.split("\r\n\r\n").nth(1).unwrap_or("");
    let json_body: Value = serde_json::from_str(body).expect("valid JSON from /api/comparison");
    assert_eq!(json_body["ok"], true);
    assert_eq!(json_body["comparison"]["id"], cid);

    // Shut down the detached test server cleanly.
    let _ = Command::new("kill").arg("-TERM").arg(pid.to_string()).status();
}

#[test]
fn recipe_revise_render_and_export_with_activation_revert() {
    let sb = Sandbox::new();
    let wash_path = sb.add_tone_wav("Designed/WATRTurb_Fixture - Wash.wav", 220.0, 2.0, 48_000, 2, 0.2);
    let spray_path = sb.add_tone_wav("Designed/MAGElem_Fixture - Spray.wav", 880.0, 1.0, 48_000, 2, 0.25);
    let wash_alt_path = sb.add_tone_wav("Designed/WATRTurb_Fixture - Wash Alt.wav", 330.0, 2.0, 48_000, 2, 0.2);
    std::fs::write(sb.library.join("list.csv"), "Filename,Description\n").unwrap();

    let (code, _, _, _) = sb.run(&["scan"]);
    assert_eq!(code, 0);

    let hash_of = |p: &Path| blake3::hash(&std::fs::read(p).unwrap()).to_hex().to_string();
    let store_dir = sb.dir.path().join("mix-store");
    let export_dir = sb.dir.path().join("consumer-export");

    // Root recipe (v1) with wash loop + spray oneshot.
    let r1_spec = json!({
        "name": "Example Wake",
        "seed": 42,
        "layers": [
            {
                "role": "wash",
                "kind": "loop",
                "source": {
                    "hash": hash_of(&wash_path),
                    "sample_rate": 48000,
                    "start_frame": 0,
                    "end_frame": 96000
                },
                "loop": { "start": 12000, "end": 84000, "crossfade_frames": 4800 }
            },
            {
                "role": "spray",
                "kind": "oneshot",
                "source": {
                    "hash": hash_of(&spray_path),
                    "sample_rate": 48000,
                    "start_frame": 0,
                    "end_frame": 48000
                }
            }
        ]
    });
    let (code, v, _) = sb.run_with_stdin(
        &["recipe", "create", "--store", store_dir.to_str().unwrap(), "--spec", "-"],
        r1_spec.to_string().as_bytes(),
    );
    assert_envelope(&v, "recipe");
    assert_eq!(code, 0, "{v}");
    let r1_id = v["results"][0]["id"].as_str().unwrap().to_string();

    // Render v1 with --master and --preview.
    let (code, v, _, _) = sb.run(&[
        "render", &r1_id, "--store", store_dir.to_str().unwrap(), "--master", "--preview",
    ]);
    assert_envelope(&v, "render");
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["results"][0]["stems"].as_array().unwrap().len(), 2);
    assert!(v["results"][0]["master"]["file"].is_string());
    assert!(v["results"][0]["preview"]["file"].is_string());
    let spray_hash_r1 = v["results"][0]["stems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["role"] == "spray")
        .unwrap()["pcm_blake3"]
        .as_str()
        .unwrap()
        .to_string();

    // Revise wash layer only (AE5) -> child records parent and reuses spray stem.
    let rev_spec = json!({
        "layers": [
            {
                "role": "wash",
                "kind": "loop",
                "source": {
                    "hash": hash_of(&wash_alt_path),
                    "sample_rate": 48000,
                    "start_frame": 0,
                    "end_frame": 96000
                },
                "loop": { "start": 12000, "end": 84000, "crossfade_frames": 4800 }
            }
        ]
    });
    let (code, v, _) = sb.run_with_stdin(
        &["recipe", "revise", &r1_id, "--store", store_dir.to_str().unwrap(), "--spec", "-"],
        rev_spec.to_string().as_bytes(),
    );
    assert_envelope(&v, "recipe");
    assert_eq!(code, 0, "{v}");
    let r2_id = v["results"][0]["id"].as_str().unwrap().to_string();
    assert_eq!(v["results"][0]["parent"], r1_id);

    // List and show recipes.
    let (code, v, _, _) = sb.run(&["recipe", "list", "--store", store_dir.to_str().unwrap()]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["results"].as_array().unwrap().len(), 2);
    let (code, v, _, _) = sb.run(&["recipe", "show", &r2_id, "--store", store_dir.to_str().unwrap()]);
    assert_eq!(code, 0, "{v}");
    assert_eq!(v["results"][0]["id"], r2_id);

    // Render v2: spray stem is reused with identical PCM digest.
    let (code, v, _, _) = sb.run(&["render", &r2_id, "--store", store_dir.to_str().unwrap()]);
    assert_eq!(code, 0, "{v}");
    let spray_r2 = v["results"][0]["stems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["role"] == "spray")
        .unwrap();
    assert_eq!(spray_r2["reused"], true);
    assert_eq!(spray_r2["pcm_blake3"], spray_hash_r1);

    // Force re-render reprints stems cleanly.
    let (code, v, _, _) = sb.run(&["render", &r2_id, "--store", store_dir.to_str().unwrap(), "--force"]);
    assert_eq!(code, 0, "{v}");
    assert!(v["results"][0]["stems"].as_array().unwrap().iter().all(|s| s["reused"] == false));

    // Export v1 and v2 (WAV works with ffmpeg), then activate back to v1.
    let has_ffmpeg = Command::new("ffmpeg").arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok();
    if has_ffmpeg {
        let (code, v, _, _) = sb.run(&[
            "export",
            "run",
            &r1_id,
            "--store",
            store_dir.to_str().unwrap(),
            "--out",
            export_dir.to_str().unwrap(),
            "--format",
            "wav",
            "--gain-db",
            "wash=-6.0",
        ]);
        assert_envelope(&v, "export");
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["results"][0]["revision"], r1_id);
        assert!(export_dir.join("manifest.json").is_file());

        let (code, v, _, _) = sb.run(&[
            "export",
            "run",
            &r2_id,
            "--store",
            store_dir.to_str().unwrap(),
            "--out",
            export_dir.to_str().unwrap(),
            "--format",
            "wav",
        ]);
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["results"][0]["activation"]["previous_revision"], r1_id);

        let (code, v, _, _) = sb.run(&[
            "export",
            "activate",
            &r1_id,
            "--store",
            store_dir.to_str().unwrap(),
            "--out",
            export_dir.to_str().unwrap(),
        ]);
        assert_envelope(&v, "export");
        assert_eq!(code, 0, "{v}");
        assert_eq!(v["results"][0]["revision"], r1_id);
        assert_eq!(v["results"][0]["previous_revision"], r2_id);
    }
}
