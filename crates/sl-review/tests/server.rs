//! The review server at its HTTP boundary. Each test runs its own server on
//! an ephemeral loopback port over a temporary ledger and synthetic WAVs.

use serde_json::{json, Value};
use sl_dsp::wav::{write_wav, SampleFormat, WavSpec};
use sl_ledger::{Actor, Ledger, State, Via, Write as LedgerWrite};
use sl_review::{media, spec, ReviewServer, ServerConfig};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const PROJECT: &str = "2026-12-fixture-project";

struct Fixture {
    dir: tempfile::TempDir,
    ledger: PathBuf,
}

/// One second of stereo noise at a given peak level.
fn write_noise(path: &Path, seed: u32, amplitude: f32) {
    let mut state = seed.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
    let samples: Vec<f32> = (0..48_000 * 2)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((state >> 8) as f32 / (1u32 << 23) as f32 - 1.0) * amplitude
        })
        .collect();
    let wav = WavSpec { sample_rate: 48_000, channels: 2, format: SampleFormat::Pcm16 };
    write_wav(path, wav, &samples, &[]).unwrap();
}

impl Fixture {
    fn new() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let ledger = dir.path().join("08 Docs").join("Ledger").join("ledger.sqlite");
        Fixture { dir, ledger }
    }

    fn audio(&self, name: &str) -> PathBuf {
        self.dir.path().join("previews").join(name)
    }

    /// Save a three-candidate comparison for `brief` and return its id.
    fn comparison(&self, brief: &str, with_scene: bool) -> String {
        std::fs::create_dir_all(self.dir.path().join("previews")).unwrap();
        let mut candidates = Vec::new();
        for (i, (letter, title)) in [("a", "Current bed"), ("b", "Close natural wake"), ("c", "Glassy tail")]
            .into_iter()
            .enumerate()
        {
            let solo = format!("{brief}-{letter}.wav");
            write_noise(&self.audio(&solo), i as u32 + 1, 0.1 * (i as f32 + 1.0));
            let mut candidate = json!({ "title": title, "audio": solo, "region_key": format!("water:{brief}:{letter}") });
            if with_scene {
                let scene = format!("{brief}-{letter}-scene.wav");
                write_noise(&self.audio(&scene), i as u32 + 11, 0.3);
                candidate["scene_audio"] = json!(scene);
            }
            candidates.push(candidate);
        }
        let spec: spec::ComparisonSpec = serde_json::from_value(json!({
            "project_id": PROJECT,
            "brief_id": brief,
            "title": "Close wake",
            "round": "Round 1",
            "recommend": { "label": "B", "reason": "Least fizz" },
            "candidates": candidates,
        }))
        .unwrap();
        let new = spec::prepare(&spec, &self.dir.path().join("previews")).unwrap();
        Ledger::open_or_create(&self.ledger).unwrap().create_comparison(&new).unwrap().id
    }

    fn serve(&self, id: &str) -> ReviewServer {
        ReviewServer::start(ServerConfig {
            ledger_path: self.ledger.clone(),
            comparison_id: id.to_string(),
            port: 0,
            idle_timeout: None,
        })
        .unwrap()
    }

    fn ledger(&self) -> Ledger {
        Ledger::open(&self.ledger).unwrap()
    }
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("not JSON ({e}): {}", self.text()))
    }
}

fn send(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: Option<&str>) -> Reply {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut request = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        request.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    for (k, v) in headers {
        request.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    request.push_str(body.unwrap_or(""));
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or_else(|| panic!("no header end: {raw:?}"));
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Reply { status, headers, body: raw[split + 4..].to_vec() }
}

fn get(port: u16, path: &str) -> Reply {
    send(port, "GET", path, &[], None)
}

/// A write as the page sends it: same origin, JSON body.
fn post(port: u16, path: &str, body: Value) -> Reply {
    let origin = format!("http://127.0.0.1:{port}");
    send(
        port,
        "POST",
        path,
        &[("Origin", origin.as_str()), ("Content-Type", "application/json")],
        Some(&body.to_string()),
    )
}

fn comparison(port: u16) -> Value {
    let reply = get(port, "/api/comparison");
    assert_eq!(reply.status, 200, "{}", reply.text());
    reply.json()["comparison"].clone()
}

#[test]
fn a_stale_revision_is_refused_and_the_earlier_choice_stays() {
    let fx = Fixture::new();
    let id = fx.comparison("wake", false);
    let server = fx.serve(&id);
    let port = server.port();
    assert_eq!(comparison(port)["revision"], 1);

    // Two tabs loaded revision 1. The first one chooses B.
    let first = post(port, "/api/choose", json!({ "revision": 1, "label": "B" }));
    assert_eq!(first.status, 200, "{}", first.text());
    assert_eq!(first.json()["comparison"]["chosen"], "B");
    assert_eq!(first.json()["comparison"]["revision"], 2);

    // The old tab submits A against revision 1.
    let stale = post(port, "/api/choose", json!({ "revision": 1, "label": "A" }));
    assert_eq!(stale.status, 409, "{}", stale.text());
    let body = stale.json();
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"]["code"], "stale_revision");
    // The refusal carries the decision that stands, so the page can show it.
    assert_eq!(body["comparison"]["chosen"], "B");
    assert_eq!(body["comparison"]["revision"], 2);

    for (path, body) in [
        ("/api/reject-all", json!({ "revision": 1 })),
        ("/api/note", json!({ "revision": 1, "text": "late" })),
        ("/api/undo", json!({ "revision": 1 })),
    ] {
        assert_eq!(post(port, path, body).status, 409, "{path}");
    }
    let now = comparison(port);
    assert_eq!((now["state"].as_str(), now["chosen"].as_str(), now["revision"].as_i64()), (Some("chosen"), Some("B"), Some(2)));
    assert_eq!(fx.ledger().history(&id).unwrap().len(), 2);
}

#[test]
fn a_choice_persists_after_the_server_restarts() {
    let fx = Fixture::new();
    let id = fx.comparison("wake", false);
    let server = fx.serve(&id);
    let reply = post(server.port(), "/api/choose", json!({ "revision": 1, "label": "C", "note": "keep the tail" }));
    assert_eq!(reply.status, 200, "{}", reply.text());
    let old_port = server.port();
    server.stop();
    assert!(TcpStream::connect(("127.0.0.1", old_port)).is_err(), "the stopped server still accepts connections");

    let server = fx.serve(&id);
    let now = comparison(server.port());
    assert_eq!(now["state"], "chosen");
    assert_eq!(now["chosen"], "C");
    assert_eq!(now["note"], "keep the tail");
    assert_eq!(now["revision"], 2);
    assert_eq!(now["last_write"]["actor"], "human");
    assert_eq!(now["last_write"]["via"], "page");
}

#[test]
fn audio_is_served_by_asset_id_of_this_comparison_only() {
    let fx = Fixture::new();
    let id = fx.comparison("wake", false);
    let other = fx.comparison("crossing", false);
    let server = fx.serve(&id);
    let port = server.port();

    let own = comparison(port)["candidates"][0]["solo"]["asset"].as_str().unwrap().to_string();
    let ok = get(port, &format!("/audio/{own}"));
    assert_eq!(ok.status, 200);
    assert_eq!(ok.header("Content-Type"), Some("audio/wav"));
    assert_eq!(ok.body, std::fs::read(fx.audio("wake-a.wav")).unwrap());

    // An id that exists in the ledger but belongs to another comparison.
    let foreign = fx.ledger().comparison(&other).unwrap().candidates[0].solo.clone().unwrap();
    let reply = get(port, &format!("/audio/{}", foreign.asset_id));
    assert_eq!(reply.status, 404, "{}", reply.text());
    assert_eq!(reply.json()["error"]["code"], "asset_not_found");
    assert_eq!(get(port, &format!("/api/peaks/{}", foreign.asset_id)).status, 404);
    // A well-formed id nobody issued.
    assert_eq!(get(port, "/audio/aud-aaaaaaaaaaaaaaaa").status, 404);

    // A path where the id belongs is refused, in every spelling.
    let real = fx.audio("wake-a.wav");
    let real = real.to_string_lossy();
    let encoded = real.replace('/', "%2F");
    for path in [
        format!("/audio/{real}"),
        format!("/audio{real}"),
        format!("/audio/{encoded}"),
        "/audio/../previews/wake-a.wav".to_string(),
        "/audio/..%2Fpreviews%2Fwake-a.wav".to_string(),
        "/audio/wake-a.wav".to_string(),
        format!("/audio/{own}/../{own}"),
        format!("/audio/{own}.wav"),
        "/audio/".to_string(),
    ] {
        let reply = get(port, &path);
        assert_eq!(reply.status, 400, "{path}: {}", reply.text());
        assert_eq!(reply.json()["error"]["code"], "invalid_asset_id", "{path}");
        assert!(!reply.body.starts_with(b"RIFF"), "{path} returned audio");
    }
    // Nothing else on disk is reachable either.
    for path in ["/previews/wake-a.wav", "/../../etc/hosts", "/api/comparison/../../audio"] {
        assert_eq!(get(port, path).status, 404, "{path}");
    }
    // The comparison JSON names assets by id and never by location.
    let text = get(port, "/api/comparison").text();
    assert!(!text.contains(fx.dir.path().to_string_lossy().as_ref()), "a path leaked: {text}");
    assert!(!text.contains("wake-a.wav"));
}

#[test]
fn a_write_from_a_foreign_origin_is_refused() {
    let fx = Fixture::new();
    let id = fx.comparison("wake", false);
    let server = fx.serve(&id);
    let port = server.port();
    let body = json!({ "revision": 1, "label": "A" }).to_string();
    let json_type = ("Content-Type", "application/json");
    let own_origin = format!("http://127.0.0.1:{port}");
    let rebound_host = format!("evil.example:{port}");
    let other_port = format!("http://127.0.0.1:{}", port.wrapping_add(1).max(1024));

    let refused: Vec<(&str, Vec<(&str, &str)>)> = vec![
        ("another site", vec![("Origin", "https://evil.example"), json_type]),
        ("no origin", vec![json_type]),
        ("null origin", vec![("Origin", "null"), json_type]),
        ("another loopback port", vec![("Origin", other_port.as_str()), json_type]),
        ("a rebound host name", vec![("Host", rebound_host.as_str()), ("Origin", own_origin.as_str()), json_type]),
        ("an https look-alike", vec![("Origin", "https://127.0.0.1"), json_type]),
    ];
    for (what, headers) in &refused {
        let reply = send(port, "POST", "/api/choose", headers, Some(&body));
        assert_eq!(reply.status, 403, "{what}: {}", reply.text());
        assert_eq!(reply.json()["ok"], false, "{what}");
        assert!(reply.header("Access-Control-Allow-Origin").is_none(), "{what}");
    }
    // A form post, which a foreign page can send without a preflight.
    let form = send(
        port,
        "POST",
        "/api/choose",
        &[("Origin", own_origin.as_str()), ("Content-Type", "text/plain")],
        Some(&body),
    );
    assert_eq!(form.status, 415, "{}", form.text());
    // A preflight gets no permission.
    let preflight = send(
        port,
        "OPTIONS",
        "/api/choose",
        &[("Origin", "https://evil.example"), ("Access-Control-Request-Method", "POST")],
        None,
    );
    assert!(preflight.status >= 400);
    assert!(preflight.header("Access-Control-Allow-Origin").is_none());
    // Reads from a foreign site or a rebound name are refused as well.
    assert_eq!(send(port, "GET", "/api/comparison", &[("Origin", "https://evil.example")], None).status, 403);
    assert_eq!(send(port, "GET", "/api/comparison", &[("Host", rebound_host.as_str())], None).status, 403);

    let now = comparison(port);
    assert_eq!((now["state"].as_str(), now["revision"].as_i64()), (Some("open"), Some(1)));

    // The page's own origin, by either loopback name, is accepted.
    let ok = send(
        port,
        "POST",
        "/api/choose",
        &[("Host", &format!("localhost:{port}")), ("Origin", &format!("http://localhost:{port}")), json_type],
        Some(&body),
    );
    assert_eq!(ok.status, 200, "{}", ok.text());
    assert_eq!(comparison(port)["chosen"], "A");
}

#[test]
fn the_server_listens_on_loopback_only() {
    let fx = Fixture::new();
    let id = fx.comparison("wake", false);
    let server = fx.serve(&id);
    assert!(server.addr().ip().is_loopback());
    assert_eq!(server.url(), format!("http://127.0.0.1:{}/", server.port()));
}

#[test]
fn loading_the_page_starts_no_playback() {
    let fx = Fixture::new();
    let id = fx.comparison("wake", false);
    let server = fx.serve(&id);
    let port = server.port();

    let page = get(port, "/");
    assert_eq!(page.status, 200);
    assert!(page.header("Content-Type").unwrap().starts_with("text/html"));
    let csp = page.header("Content-Security-Policy").expect("the page carries a content security policy");
    assert!(csp.contains("default-src 'none'") && csp.contains("script-src 'self'"), "{csp}");
    let html = page.text().to_lowercase();
    assert!(html.contains("review.js") && html.contains("review.css"));
    // No media element, no autoplay, no inline script and nothing off this machine.
    for banned in ["autoplay", "<audio", "<video", "<embed", "<iframe", "onload=", "http://", "https://", "//cdn"] {
        assert!(!html.contains(banned), "index.html contains {banned}");
    }
    assert_eq!(html.matches("<script").count(), 1);
    assert!(html.contains("<script src=\"/review.js\" defer></script>"));

    let script = get(port, "/review.js");
    assert_eq!(script.status, 200);
    assert!(script.header("Content-Type").unwrap().contains("javascript"));
    let js = script.text();
    for banned in ["autoplay", ".play(", "new Audio(", "createMediaElementSource", "http://", "https://"] {
        assert!(!js.contains(banned), "review.js contains {banned}");
    }
    // One place builds the live audio context, and it insists on a real
    // key press, click or tap.
    assert_eq!(js.matches("window.AudioContext").count(), 1, "one construction site");
    let guard_at = js.find("function ensureContext(event)").expect("ensureContext(event) exists");
    let guard = &js[guard_at..js[guard_at..].find("\n  }\n").map(|i| guard_at + i).unwrap()];
    assert!(guard.contains("window.AudioContext"), "the context is built inside the guard");
    assert!(guard.find("event.isTrusted").unwrap() < guard.find("window.AudioContext").unwrap());
    // Every caller hands over the event that triggered it.
    assert!(js.matches("ensureContext(").count() >= 2, "playback goes through the guard");
    assert_eq!(js.matches("ensureContext(").count(), js.matches("ensureContext(event)").count());
    // One place starts a voice. Preloading decodes without a live context.
    assert_eq!(js.matches(".start(").count(), 1);
    assert!(js.contains("OfflineAudioContext"));
    assert_eq!(js.matches(".resume(").count(), 1);
    assert!(guard.contains(".resume("));

    let css = get(port, "/review.css");
    assert_eq!(css.status, 200);
    assert!(css.header("Content-Type").unwrap().starts_with("text/css"));
    assert!(!css.text().contains("http"), "the stylesheet loads nothing remote");
}

#[test]
fn undo_restores_the_prior_state_as_a_new_revision() {
    let fx = Fixture::new();
    let id = fx.comparison("wake", false);
    let server = fx.serve(&id);
    let port = server.port();
    assert_eq!(comparison(port)["can_undo"], false);
    assert_eq!(post(port, "/api/undo", json!({ "revision": 1 })).status, 409);

    post(port, "/api/choose", json!({ "revision": 1, "label": "A" }));
    post(port, "/api/choose", json!({ "revision": 2, "label": "B" }));
    let undone = post(port, "/api/undo", json!({ "revision": 3 }));
    assert_eq!(undone.status, 200, "{}", undone.text());
    let c = &undone.json()["comparison"];
    assert_eq!((c["state"].as_str(), c["chosen"].as_str(), c["revision"].as_i64()), (Some("chosen"), Some("A"), Some(4)));
    assert_eq!(c["last_write"]["action"], "undo");
    assert_eq!(c["can_undo"], true);

    let undone = post(port, "/api/undo", json!({ "revision": 4 }));
    let c = &undone.json()["comparison"];
    assert_eq!((c["state"].as_str(), c["chosen"].as_str(), c["revision"].as_i64()), (Some("open"), None, Some(5)));
    assert_eq!(c["can_undo"], false);

    let history = fx.ledger().history(&id).unwrap();
    assert_eq!(history.len(), 5, "undo adds revisions and removes none");
    assert_eq!(history[3].restores_revision, Some(2));
}

#[test]
fn closing_the_page_records_nothing_and_rejecting_all_excludes_the_candidates() {
    let fx = Fixture::new();
    let id = fx.comparison("wake", true);
    let server = fx.serve(&id);
    let port = server.port();

    // Everything a page load and a listening session fetch.
    let loaded = comparison(port);
    for path in ["/", "/review.js", "/review.css", "/api/comparison"] {
        assert_eq!(get(port, path).status, 200, "{path}");
    }
    for candidate in loaded["candidates"].as_array().unwrap() {
        for variant in ["solo", "scene"] {
            let asset = candidate[variant]["asset"].as_str().unwrap();
            assert_eq!(get(port, &format!("/audio/{asset}")).status, 200);
            let peaks = get(port, &format!("/api/peaks/{asset}"));
            assert_eq!(peaks.status, 200);
            assert!(peaks.json()["peaks"].as_array().unwrap().len() >= 2);
        }
    }
    // The tab closes: the server goes away with nothing said.
    server.stop();
    let c = fx.ledger().comparison(&id).unwrap();
    assert_eq!((c.state, c.revision, c.chosen), (State::Open, 1, None));
    assert_eq!(fx.ledger().history(&id).unwrap().len(), 1);
    assert!(fx.ledger().rejected_for_brief(PROJECT, "wake").unwrap().is_empty());

    // "None of these" from the page keeps all three out for this brief.
    let server = fx.serve(&id);
    let reply = post(server.port(), "/api/reject-all", json!({ "revision": 1, "note": "all too fizzy" }));
    assert_eq!(reply.status, 200, "{}", reply.text());
    assert_eq!(reply.json()["comparison"]["state"], "none");
    let rejected = fx.ledger().rejected_for_brief(PROJECT, "wake").unwrap();
    assert_eq!(rejected.len(), 3);
    assert_eq!(rejected[0].region_key.as_deref(), Some("water:wake:a"));
    assert_eq!(rejected[0].note.as_deref(), Some("all too fizzy"));
    assert!(fx.ledger().rejected_for_brief(PROJECT, "crossing").unwrap().is_empty());
}

#[test]
fn a_decision_from_the_page_and_one_from_chat_see_each_other() {
    let fx = Fixture::new();
    let id = fx.comparison("wake", false);
    let server = fx.serve(&id);
    let port = server.port();

    post(port, "/api/choose", json!({ "revision": 1, "label": "B" }));
    let mut chat = fx.ledger();
    let seen = chat.comparison(&id).unwrap();
    assert_eq!((seen.chosen.as_deref(), seen.revision), (Some("B"), 2));

    // Chat replaces the choice; the page reads it and its old token is refused.
    chat.choose(&id, "C", None, &LedgerWrite { revision: 2, actor: Actor::Agent, via: Via::Cli }).unwrap();
    let now = comparison(port);
    assert_eq!((now["chosen"].as_str(), now["revision"].as_i64()), (Some("C"), Some(3)));
    assert_eq!(now["last_write"]["actor"], "agent");
    assert_eq!(now["last_write"]["via"], "cli");
    assert_eq!(post(port, "/api/choose", json!({ "revision": 2, "label": "A" })).status, 409);
}

#[test]
fn audio_supports_range_requests() {
    let fx = Fixture::new();
    let id = fx.comparison("wake", false);
    let server = fx.serve(&id);
    let port = server.port();
    let asset = comparison(port)["candidates"][1]["solo"]["asset"].as_str().unwrap().to_string();
    let path = format!("/audio/{asset}");
    let bytes = std::fs::read(fx.audio("wake-b.wav")).unwrap();
    let len = bytes.len();

    let full = get(port, &path);
    assert_eq!(full.status, 200);
    assert_eq!(full.header("Accept-Ranges"), Some("bytes"));
    assert_eq!(full.header("Content-Length"), Some(len.to_string().as_str()));
    assert!(full.header("Transfer-Encoding").is_none());
    assert_eq!(full.body, bytes);

    let part = send(port, "GET", &path, &[("Range", "bytes=100-299")], None);
    assert_eq!(part.status, 206);
    assert_eq!(part.header("Content-Range"), Some(format!("bytes 100-299/{len}").as_str()));
    assert_eq!(part.header("Content-Length"), Some("200"));
    assert_eq!(part.body, &bytes[100..300]);

    let tail = send(port, "GET", &path, &[("Range", "bytes=-64")], None);
    assert_eq!(tail.status, 206);
    assert_eq!(tail.header("Content-Range"), Some(format!("bytes {}-{}/{len}", len - 64, len - 1).as_str()));
    assert_eq!(tail.body, &bytes[len - 64..]);

    let open_ended = send(port, "GET", &path, &[("Range", &format!("bytes={}-", len - 10))], None);
    assert_eq!(open_ended.status, 206);
    assert_eq!(open_ended.body, &bytes[len - 10..]);

    let clamped = send(port, "GET", &path, &[("Range", &format!("bytes=0-{}", len * 2))], None);
    assert_eq!(clamped.status, 206);
    assert_eq!(clamped.body.len(), len);

    let beyond = send(port, "GET", &path, &[("Range", &format!("bytes={len}-"))], None);
    assert_eq!(beyond.status, 416);
    assert_eq!(beyond.header("Content-Range"), Some(format!("bytes */{len}").as_str()));

    let head = send(port, "HEAD", &path, &[], None);
    assert_eq!(head.status, 200);
    assert_eq!(head.header("Content-Length"), Some(len.to_string().as_str()));
    assert!(head.body.is_empty());
}

#[test]
fn missing_audio_is_reported_and_the_comparison_stays_usable() {
    let fx = Fixture::new();
    let id = fx.comparison("wake", false);
    std::fs::remove_file(fx.audio("wake-b.wav")).unwrap();
    let server = fx.serve(&id);
    let port = server.port();

    let c = comparison(port);
    assert_eq!(c["candidates"][0]["solo"]["available"], true);
    assert_eq!(c["candidates"][1]["solo"]["available"], false);
    let asset = c["candidates"][1]["solo"]["asset"].as_str().unwrap();
    let gone = get(port, &format!("/audio/{asset}"));
    assert_eq!(gone.status, 410, "{}", gone.text());
    assert_eq!(gone.json()["error"]["code"], "audio_missing");
    // The waveform and a decision are still available.
    assert_eq!(get(port, &format!("/api/peaks/{asset}")).status, 200);
    assert_eq!(post(port, "/api/reject-all", json!({ "revision": 1 })).status, 200);
}

#[test]
fn the_comparison_json_carries_what_the_page_needs() {
    let fx = Fixture::new();
    let id = fx.comparison("wake", true);
    let server = fx.serve(&id);
    let c = comparison(server.port());
    assert_eq!(c["id"], id.as_str());
    assert_eq!(c["title"], "Close wake");
    assert_eq!(c["round_label"], "Round 1");
    assert_eq!(c["switch_mode"], "aligned");
    assert_eq!(c["recommendation"]["label"], "B");
    assert_eq!(c["recommendation"]["reason"], "Least fizz");
    let labels: Vec<_> = c["candidates"].as_array().unwrap().iter().map(|x| x["label"].as_str().unwrap()).collect();
    assert_eq!(labels, ["A", "B", "C"]);
    // Solo files were written at rising levels, so the offsets fall; the
    // quietest file is the reference.
    let gains: Vec<f64> = c["candidates"].as_array().unwrap().iter().map(|x| x["solo"]["gain_db"].as_f64().unwrap()).collect();
    assert_eq!(gains[0], 0.0);
    assert!((gains[1] + 6.02).abs() < 0.2, "{gains:?}");
    assert!((gains[2] + 9.54).abs() < 0.2, "{gains:?}");
    // Scene mixes share one level and need no offset.
    for candidate in c["candidates"].as_array().unwrap() {
        assert!(candidate["scene"]["gain_db"].as_f64().unwrap().abs() < 0.2);
        assert!((candidate["solo"]["duration_s"].as_f64().unwrap() - 1.0).abs() < 1e-6);
        assert_eq!(candidate["solo"]["loudness"]["basis"], "lufs_i");
    }
}

#[test]
fn malformed_writes_are_refused_without_a_new_revision() {
    let fx = Fixture::new();
    let id = fx.comparison("wake", false);
    let server = fx.serve(&id);
    let port = server.port();
    let origin = format!("http://127.0.0.1:{port}");
    let page = [("Origin", origin.as_str()), ("Content-Type", "application/json")];

    assert_eq!(send(port, "POST", "/api/choose", &page, Some("{not json")).status, 400);
    assert_eq!(post(port, "/api/choose", json!({ "label": "A" })).status, 400, "a write needs a revision");
    assert_eq!(post(port, "/api/choose", json!({ "revision": 1 })).status, 400, "a choice needs a label");
    let unknown = post(port, "/api/choose", json!({ "revision": 1, "label": "F" }));
    assert_eq!(unknown.status, 400);
    assert_eq!(unknown.json()["error"]["code"], "unknown_candidate");
    let huge = "x".repeat(64 * 1024);
    assert_eq!(post(port, "/api/note", json!({ "revision": 1, "text": huge })).status, 413);
    assert_eq!(get(port, "/api/choose").status, 405);
    assert_eq!(send(port, "POST", "/api/comparison", &page, Some("{}")).status, 405);
    assert_eq!(send(port, "DELETE", "/api/comparison", &page, None).status, 405);
    assert_eq!(comparison(port)["revision"], 1);
}

#[test]
fn starting_needs_an_existing_ledger_and_comparison() {
    let fx = Fixture::new();
    let config = |id: &str| ServerConfig {
        ledger_path: fx.ledger.clone(),
        comparison_id: id.to_string(),
        port: 0,
        idle_timeout: None,
    };
    assert!(ReviewServer::start(config("cmp-aaaaaaaa")).is_err());
    assert!(!fx.ledger.exists(), "starting a server never creates a ledger");
    let id = fx.comparison("wake", false);
    assert!(ReviewServer::start(config("cmp-aaaaaaaa")).is_err());
    assert!(ReviewServer::start(config(&id)).is_ok());
}

#[test]
fn an_idle_server_stops_by_itself() {
    let fx = Fixture::new();
    let id = fx.comparison("wake", false);
    let server = ReviewServer::start(ServerConfig {
        ledger_path: fx.ledger.clone(),
        comparison_id: id,
        port: 0,
        idle_timeout: Some(Duration::from_millis(600)),
    })
    .unwrap();
    let port = server.port();
    let started = Instant::now();
    let waiter = std::thread::spawn(move || server.run_until_idle());
    // Requests keep it alive past the timeout.
    while started.elapsed() < Duration::from_millis(900) {
        assert_eq!(get(port, "/api/comparison").status, 200);
        std::thread::sleep(Duration::from_millis(100));
    }
    waiter.join().unwrap();
    assert!(started.elapsed() >= Duration::from_millis(1400), "stopped while in use");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
}

fn ffmpeg_has_encoder(encoder: &str) -> bool {
    Command::new("ffmpeg")
        .args(["-v", "error", "-encoders"])
        .output()
        .map(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains(encoder))
        .unwrap_or(false)
}

#[test]
fn compressed_m4a_webm_and_ogg_describe_and_serve_cleanly() {
    let fx = Fixture::new();
    let previews = fx.dir.path().join("previews");
    std::fs::create_dir_all(&previews).unwrap();

    // Generate a 1-second stereo WAV source and encode real compressed files via ffmpeg.
    let src_wav = previews.join("src.wav");
    write_noise(&src_wav, 42, 0.25);

    let m4a_path = previews.join("take-a.m4a");
    let status = Command::new("ffmpeg")
        .args(["-y", "-v", "error", "-i"])
        .arg(&src_wav)
        .args(["-c:a", "aac", "-b:a", "192k"])
        .arg(&m4a_path)
        .status()
        .expect("ffmpeg must be installed to run compressed preview tests");
    assert!(status.success(), "ffmpeg failed to encode m4a");

    let m4a_facts = media::describe(&m4a_path).expect("m4a describe should succeed");
    assert_eq!(m4a_facts.channels, 2);
    assert_eq!(m4a_facts.sample_rate, 48_000);
    assert!((m4a_facts.duration_s - 1.0).abs() < 0.15, "duration_s={}", m4a_facts.duration_s);
    assert!(m4a_facts.lufs_i.is_some());
    assert!(m4a_facts.rms_db.is_some());
    assert!(!m4a_facts.peaks.is_empty());

    let mut candidates = vec![json!({ "title": "AAC stereo", "audio": "take-a.m4a" })];
    let mut expected_types: Vec<(&str, PathBuf)> = vec![("audio/mp4", m4a_path.clone())];

    if ffmpeg_has_encoder("libopus") {
        let webm_path = previews.join("take-b.webm");
        let status = Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-i"])
            .arg(&src_wav)
            .args(["-c:a", "libopus", "-b:a", "128k"])
            .arg(&webm_path)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg failed to encode webm");

        let webm_facts = media::describe(&webm_path).expect("webm describe should succeed via ffmpeg fallback");
        assert_eq!(webm_facts.channels, 2);
        assert_eq!(webm_facts.sample_rate, 48_000);
        assert!((webm_facts.duration_s - 1.0).abs() < 0.15, "duration_s={}", webm_facts.duration_s);
        assert!(webm_facts.lufs_i.is_some());
        assert!(webm_facts.rms_db.is_some());
        assert!(!webm_facts.peaks.is_empty());

        candidates.push(json!({ "title": "WebM Opus", "audio": "take-b.webm" }));
        expected_types.push(("audio/webm", webm_path));

        let ogg_path = previews.join("take-c.ogg");
        let status = Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-i"])
            .arg(&src_wav)
            .args(["-c:a", "libopus", "-b:a", "128k"])
            .arg(&ogg_path)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg failed to encode ogg");

        let ogg_facts = media::describe(&ogg_path).expect("ogg describe should succeed via ffmpeg fallback");
        assert_eq!(ogg_facts.channels, 2);
        assert_eq!(ogg_facts.sample_rate, 48_000);
        assert!((ogg_facts.duration_s - 1.0).abs() < 0.15, "duration_s={}", ogg_facts.duration_s);

        candidates.push(json!({ "title": "Ogg Opus", "audio": "take-c.ogg" }));
        expected_types.push(("audio/ogg", ogg_path));
    } else {
        // Need at least 2 candidates for a comparison when libopus is absent.
        candidates.push(json!({ "title": "Source WAV", "audio": "src.wav" }));
        expected_types.push(("audio/wav", src_wav));
    }

    let spec_val: spec::ComparisonSpec = serde_json::from_value(json!({
        "project_id": PROJECT,
        "brief_id": "compressed-delivery",
        "title": "Compressed formats",
        "candidates": candidates,
    }))
    .unwrap();
    let new = spec::prepare(&spec_val, &previews).unwrap();
    let id = Ledger::open_or_create(&fx.ledger).unwrap().create_comparison(&new).unwrap().id;
    let server = fx.serve(&id);
    let port = server.port();

    let cmp = comparison(port);
    for (i, (expected_mime, file_path)) in expected_types.iter().enumerate() {
        let asset = cmp["candidates"][i]["solo"]["asset"].as_str().unwrap();
        let reply = get(port, &format!("/audio/{asset}"));
        assert_eq!(reply.status, 200, "candidate {i}");
        assert_eq!(reply.header("Content-Type"), Some(*expected_mime), "candidate {i}");
        assert_eq!(reply.body, std::fs::read(file_path).unwrap(), "candidate {i} bytes");

        let peaks = get(port, &format!("/api/peaks/{asset}"));
        assert_eq!(peaks.status, 200, "candidate {i} peaks");
        assert!(peaks.json()["peaks"].as_array().unwrap().len() >= 2);
    }

    // Verify MAX_PREVIEW_SECONDS is enforced on the ffmpeg fallback path as well.
    if ffmpeg_has_encoder("libopus") {
        let too_long = previews.join("too-long.webm");
        let status = Command::new("ffmpeg")
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", "anullsrc=r=48000:cl=mono",
                "-t", "302",
                "-c:a", "libopus", "-b:a", "16k",
            ])
            .arg(&too_long)
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg failed to encode long webm");
        match media::describe(&too_long) {
            Err(media::MediaError::TooLong { seconds, .. }) => {
                assert!(seconds > media::MAX_PREVIEW_SECONDS, "seconds={seconds}");
            }
            other => panic!("expected MediaError::TooLong, got {other:?}"),
        }
    }
}
