//! The loopback HTTP server behind the review page.
//!
//! | Request | Answer |
//! |---|---|
//! | `GET /`, `/review.js`, `/review.css` | the embedded page |
//! | `GET /api/comparison` | the comparison, its revision and asset ids |
//! | `GET /api/peaks/<asset>` | waveform peaks of one asset |
//! | `GET /audio/<asset>` | the audio bytes, with range support |
//! | `POST /api/choose`, `/api/reject-all`, `/api/note`, `/api/undo` | one write against a revision |
//!
//! Every request must name this server as its `Host`, which stops a foreign
//! page that rebinds a domain to loopback. A request carrying an `Origin`
//! must carry this server's own, and a write must carry one.

use serde_json::{json, Value};
use sl_ledger::{is_asset_id, Actor, Audio, Comparison, Ledger, LedgerError, Via, Write};
use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response, ResponseBox, Server};

const INDEX_HTML: &str = include_str!("../assets/index.html");
const REVIEW_JS: &str = include_str!("../assets/review.js");
const REVIEW_CSS: &str = include_str!("../assets/review.css");

const WORKERS: usize = 4;
const MAX_BODY_BYTES: usize = 16 * 1024;
const POLL: Duration = Duration::from_millis(200);
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
     connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub ledger_path: PathBuf,
    /// The one comparison this server shows.
    pub comparison_id: String,
    /// Loopback port, or 0 for one chosen by the system.
    pub port: u16,
    /// Stop after this long without a request. `None` runs until stopped.
    pub idle_timeout: Option<Duration>,
}

#[derive(Debug, thiserror::Error)]
pub enum ReviewError {
    #[error(transparent)]
    Ledger(#[from] LedgerError),
    #[error("could not listen on 127.0.0.1:{port}: {message}")]
    Bind { port: u16, message: String },
}

struct Shared {
    server: Server,
    ledger_path: PathBuf,
    comparison_id: String,
    port: u16,
    stop: AtomicBool,
    last_request: Mutex<Instant>,
}

pub struct ReviewServer {
    shared: Option<Arc<Shared>>,
    addr: SocketAddr,
    workers: Vec<JoinHandle<()>>,
    idle_timeout: Option<Duration>,
}

impl ReviewServer {
    /// Check that the ledger holds the comparison, then listen on loopback.
    pub fn start(config: ServerConfig) -> Result<ReviewServer, ReviewError> {
        Ledger::open(&config.ledger_path)?.comparison(&config.comparison_id)?;
        let bind = |message: String| ReviewError::Bind { port: config.port, message };
        let server = Server::http((Ipv4Addr::LOCALHOST, config.port)).map_err(|e| bind(e.to_string()))?;
        let addr = server.server_addr().to_ip().ok_or_else(|| bind("no socket address".into()))?;
        let shared = Arc::new(Shared {
            server,
            ledger_path: config.ledger_path,
            comparison_id: config.comparison_id,
            port: addr.port(),
            stop: AtomicBool::new(false),
            last_request: Mutex::new(Instant::now()),
        });
        let workers = (0..WORKERS)
            .map(|_| {
                let shared = Arc::clone(&shared);
                std::thread::spawn(move || {
                    while !shared.stop.load(Ordering::Relaxed) {
                        match shared.server.recv_timeout(POLL) {
                            Ok(Some(request)) => handle(&shared, request),
                            Ok(None) => {}
                            Err(_) => break,
                        }
                    }
                })
            })
            .collect();
        Ok(ReviewServer { shared: Some(shared), addr, workers, idle_timeout: config.idle_timeout })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/", self.addr.port())
    }

    /// Serve until no request has arrived for the idle timeout, then stop.
    /// Without a timeout this never returns.
    pub fn run_until_idle(self) {
        loop {
            std::thread::sleep(POLL);
            let idle = self
                .shared
                .as_ref()
                .and_then(|s| s.last_request.lock().ok().map(|t| t.elapsed()))
                .unwrap_or_default();
            if self.idle_timeout.map(|limit| idle >= limit).unwrap_or(false) {
                break;
            }
        }
        self.stop();
    }

    /// Stop serving and release the port.
    pub fn stop(mut self) {
        self.shut_down();
    }

    fn shut_down(&mut self) {
        let Some(shared) = self.shared.take() else {
            return;
        };
        shared.stop.store(true, Ordering::Relaxed);
        for _ in 0..self.workers.len() {
            shared.server.unblock();
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        // Drop the last Arc<Shared>, invoking tiny_http::Server::drop, which
        // signals its background accept thread to exit. Wait briefly until the
        // listening socket is actually released so stop() honors its contract.
        drop(shared);
        let deadline = Instant::now() + Duration::from_secs(1);
        while Instant::now() < deadline {
            if let Ok(probe) = TcpListener::bind(self.addr) {
                drop(probe);
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

impl Drop for ReviewServer {
    fn drop(&mut self) {
        self.shut_down();
    }
}

enum Body {
    Bytes(Vec<u8>),
    File(File, u64),
}

struct Reply {
    status: u16,
    content_type: &'static str,
    headers: Vec<(&'static str, String)>,
    body: Body,
}

impl Reply {
    fn bytes(status: u16, content_type: &'static str, body: impl Into<Vec<u8>>) -> Reply {
        Reply { status, content_type, headers: Vec::new(), body: Body::Bytes(body.into()) }
    }

    fn json(status: u16, value: Value) -> Reply {
        Reply::bytes(status, "application/json; charset=utf-8", value.to_string())
    }

    fn error(status: u16, code: &str, message: impl Into<String>) -> Reply {
        Reply::json(status, json!({ "ok": false, "error": { "code": code, "message": message.into() } }))
    }

    fn with(mut self, name: &'static str, value: impl Into<String>) -> Reply {
        self.headers.push((name, value.into()));
        self
    }

    fn into_response(self) -> ResponseBox {
        let header = |name: &str, value: &str| Header::from_bytes(name.as_bytes(), value.as_bytes());
        let mut headers = vec![
            ("Content-Type", self.content_type.to_string()),
            // Nothing from a comparison is kept by the browser or shown to another site.
            ("Cache-Control", "no-store".to_string()),
            ("X-Content-Type-Options", "nosniff".to_string()),
            ("Cross-Origin-Resource-Policy", "same-origin".to_string()),
            ("Referrer-Policy", "no-referrer".to_string()),
        ];
        headers.extend(self.headers);
        let headers: Vec<Header> = headers.iter().filter_map(|(k, v)| header(k, v).ok()).collect();
        let (reader, length): (Box<dyn Read + Send>, usize) = match self.body {
            Body::Bytes(bytes) => {
                let length = bytes.len();
                (Box::new(Cursor::new(bytes)), length)
            }
            Body::File(file, length) => (Box::new(file.take(length)), length as usize),
        };
        // A fixed length for every body: audio needs it for ranges.
        Response::new(self.status.into(), headers, reader, Some(length), None)
            .with_chunked_threshold(usize::MAX)
            .boxed()
    }
}

fn header<'a>(request: &'a Request, name: &'static str) -> Option<&'a str> {
    request.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str())
}

fn handle(shared: &Shared, mut request: Request) {
    if let Ok(mut last) = shared.last_request.lock() {
        *last = Instant::now();
    }
    let reply = route(shared, &mut request);
    let _ = request.respond(reply.into_response());
}

fn route(shared: &Shared, request: &mut Request) -> Reply {
    let port = shared.port;
    let host = header(request, "Host").unwrap_or_default();
    if !(host == format!("127.0.0.1:{port}") || host.eq_ignore_ascii_case(&format!("localhost:{port}"))) {
        return Reply::error(403, "forbidden_host", "this server answers only to its own loopback address");
    }
    let origin = header(request, "Origin").map(str::to_string);
    let own_origin = |o: &str| o == format!("http://127.0.0.1:{port}") || o == format!("http://localhost:{port}");
    if origin.as_deref().map(|o| !own_origin(o)).unwrap_or(false) {
        return Reply::error(403, "forbidden_origin", "requests from another origin are refused");
    }
    let url = request.url().to_string();
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let reading = matches!(request.method(), Method::Get | Method::Head);
    let not_allowed = || Reply::error(405, "method_not_allowed", "this path does not take that method");

    if let Some(asset) = path.strip_prefix("/audio/") {
        return if reading { audio(shared, asset, header(request, "Range")) } else { not_allowed() };
    }
    if let Some(asset) = path.strip_prefix("/api/peaks/") {
        return if reading { peaks(shared, asset) } else { not_allowed() };
    }
    match path {
        "/" | "/index.html" | "/review.js" | "/review.css" | "/api/comparison" if !reading => not_allowed(),
        "/" | "/index.html" => Reply::bytes(200, "text/html; charset=utf-8", INDEX_HTML)
            .with("Content-Security-Policy", CONTENT_SECURITY_POLICY),
        "/review.js" => Reply::bytes(200, "text/javascript; charset=utf-8", REVIEW_JS),
        "/review.css" => Reply::bytes(200, "text/css; charset=utf-8", REVIEW_CSS),
        "/api/comparison" => match open(shared).and_then(|l| l.comparison(&shared.comparison_id)) {
            Ok(c) => Reply::json(200, json!({ "ok": true, "comparison": page_json(&c) })),
            Err(e) => ledger_error(shared, e),
        },
        "/api/choose" | "/api/reject-all" | "/api/note" | "/api/undo" => {
            if *request.method() != Method::Post {
                return not_allowed();
            }
            if origin.is_none() {
                return Reply::error(403, "forbidden_origin", "a write must come from the review page");
            }
            write(shared, path, request)
        }
        _ => Reply::error(404, "not_found", "no such path"),
    }
}

fn open(shared: &Shared) -> Result<Ledger, LedgerError> {
    Ledger::open(&shared.ledger_path)
}

fn ledger_error(shared: &Shared, error: LedgerError) -> Reply {
    let status = match error {
        LedgerError::StaleRevision { .. } | LedgerError::NothingToUndo => 409,
        LedgerError::UnknownCandidate(_) | LedgerError::Invalid(_) => 400,
        LedgerError::NotFound(_) => 404,
        LedgerError::Absent(_) => 503,
        _ => 500,
    };
    // The page shows the ledger's own words for a refusal it can act on. A
    // storage failure is named without its file path.
    let message = if status >= 500 { "the ledger could not be read or written".to_string() } else { error.to_string() };
    let mut body = json!({ "ok": false, "error": { "code": error.code(), "message": message } });
    if matches!(error, LedgerError::StaleRevision { .. }) {
        // Send the decision that stands, so the page can show what won.
        if let Ok(current) = open(shared).and_then(|l| l.comparison(&shared.comparison_id)) {
            body["comparison"] = page_json(&current);
        }
    }
    Reply::json(status, body)
}

fn write(shared: &Shared, path: &str, request: &mut Request) -> Reply {
    let json_body = header(request, "Content-Type")
        .map(|t| t.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("application/json"))
        .unwrap_or(false);
    if !json_body {
        return Reply::error(415, "unsupported_media_type", "send application/json");
    }
    if request.body_length().map(|n| n > MAX_BODY_BYTES).unwrap_or(false) {
        // Read the body out so the refusal reaches a client still sending it.
        let _ = std::io::copy(&mut request.as_reader().take(1 << 20), &mut std::io::sink());
        return Reply::error(413, "body_too_large", "the request body is too large");
    }
    let mut raw = Vec::new();
    if request.as_reader().take(MAX_BODY_BYTES as u64 + 1).read_to_end(&mut raw).is_err() {
        return Reply::error(400, "invalid_body", "the request body could not be read");
    }
    if raw.len() > MAX_BODY_BYTES {
        return Reply::error(413, "body_too_large", "the request body is too large");
    }
    let Ok(body) = serde_json::from_slice::<Value>(&raw) else {
        return Reply::error(400, "invalid_body", "the request body is not JSON");
    };
    let Some(revision) = body.get("revision").and_then(Value::as_i64) else {
        return Reply::error(400, "invalid_body", "a write names the revision it was made against");
    };
    let text = |key: &str| body.get(key).and_then(Value::as_str);
    let by = Write { revision, actor: Actor::Human, via: Via::Page };
    let id = shared.comparison_id.as_str();
    let saved = open(shared).and_then(|mut ledger| match path {
        "/api/choose" => match text("label") {
            Some(label) => ledger.choose(id, label, text("note"), &by),
            None => Err(LedgerError::Invalid("a choice names a candidate label".into())),
        },
        "/api/reject-all" => ledger.reject_all(id, text("note"), &by),
        "/api/note" => match text("text") {
            Some(note) => ledger.note(id, note, &by),
            None => Err(LedgerError::Invalid("a note carries text".into())),
        },
        _ => ledger.undo(id, &by),
    });
    match saved {
        Ok(c) => Reply::json(200, json!({ "ok": true, "comparison": page_json(&c) })),
        Err(e) => ledger_error(shared, e),
    }
}

/// Look up an asset of this server's comparison. Anything that is not an
/// asset id, a file path included, is refused before the ledger is asked.
fn asset(shared: &Shared, asset_id: &str) -> Result<Audio, Reply> {
    if !is_asset_id(asset_id) {
        return Err(Reply::error(400, "invalid_asset_id", "audio is served by asset id only"));
    }
    match open(shared).and_then(|l| l.asset(&shared.comparison_id, asset_id)) {
        Ok(Some(audio)) => Ok(audio),
        Ok(None) => Err(Reply::error(404, "asset_not_found", "this comparison has no such asset")),
        Err(e) => Err(ledger_error(shared, e)),
    }
}

fn peaks(shared: &Shared, asset_id: &str) -> Reply {
    let audio = match asset(shared, asset_id) {
        Ok(a) => a,
        Err(reply) => return reply,
    };
    match open(shared).and_then(|l| l.peaks(&audio.asset_id)) {
        Ok(peaks) => Reply::json(200, json!({ "ok": true, "asset": audio.asset_id, "peaks": peaks })),
        Err(e) => ledger_error(shared, e),
    }
}

fn audio_content_type(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("wav") | Some("wave") => "audio/wav",
        Some("m4a") | Some("mp4") | Some("aac") => "audio/mp4",
        Some("webm") => "audio/webm",
        Some("ogg") | Some("opus") | Some("oga") => "audio/ogg",
        Some("mp3") => "audio/mpeg",
        Some("flac") => "audio/flac",
        _ => "application/octet-stream",
    }
}

fn audio(shared: &Shared, asset_id: &str, range: Option<&str>) -> Reply {
    let audio = match asset(shared, asset_id) {
        Ok(a) => a,
        Err(reply) => return reply,
    };
    let gone = || Reply::error(410, "audio_missing", "the audio file for this candidate is not on disk");
    let Ok(mut file) = File::open(&audio.path) else { return gone() };
    let Ok(length) = file.metadata().map(|m| m.len()) else { return gone() };
    let content_type = audio_content_type(&audio.path);
    match parse_range(range, length) {
        Range::Whole => Reply { status: 200, content_type, headers: Vec::new(), body: Body::File(file, length) }
            .with("Accept-Ranges", "bytes"),
        Range::Part(start, end) => {
            if file.seek(SeekFrom::Start(start)).is_err() {
                return gone();
            }
            Reply { status: 206, content_type, headers: Vec::new(), body: Body::File(file, end - start + 1) }
                .with("Accept-Ranges", "bytes")
                .with("Content-Range", format!("bytes {start}-{end}/{length}"))
        }
        Range::Unsatisfiable => Reply::error(416, "range_not_satisfiable", "the range lies outside the file")
            .with("Content-Range", format!("bytes */{length}")),
    }
}

#[derive(Debug, PartialEq)]
enum Range {
    Whole,
    /// First and last byte, inclusive.
    Part(u64, u64),
    Unsatisfiable,
}

/// One `bytes=` range. Several ranges, other units and anything malformed
/// fall back to the whole file, as the header is advisory.
fn parse_range(header: Option<&str>, length: u64) -> Range {
    let Some(spec) = header.and_then(|h| h.trim().strip_prefix("bytes=")) else {
        return Range::Whole;
    };
    let Some((first, last)) = spec.trim().split_once('-') else {
        return Range::Whole;
    };
    match (first.trim().parse::<u64>(), last.trim().parse::<u64>(), first.trim().is_empty(), last.trim().is_empty()) {
        (Ok(start), Ok(end), _, _) if start <= end => {
            if start >= length {
                Range::Unsatisfiable
            } else {
                Range::Part(start, end.min(length - 1))
            }
        }
        (Ok(start), _, _, true) => {
            if start >= length {
                Range::Unsatisfiable
            } else {
                Range::Part(start, length - 1)
            }
        }
        (_, Ok(suffix), true, _) => {
            if suffix == 0 || length == 0 {
                Range::Unsatisfiable
            } else {
                Range::Part(length - suffix.min(length), length - 1)
            }
        }
        _ => Range::Whole,
    }
}

/// The comparison as the page sees it: asset ids, never file locations.
fn page_json(c: &Comparison) -> Value {
    let audio = |a: &Option<Audio>| match a {
        None => Value::Null,
        Some(a) => json!({
            "asset": a.asset_id,
            "duration_s": a.duration_s,
            "sample_rate": a.sample_rate,
            "channels": a.channels,
            "gain_db": a.gain_db,
            "loudness": a.loudness.as_ref().map(|l| json!({ "basis": l.basis, "db": l.db })),
            "available": a.is_available(),
        }),
    };
    json!({
        "id": c.id,
        "project_id": c.project_id,
        "brief_id": c.brief_id,
        "brief_title": c.brief_title,
        "title": c.title,
        "round_label": c.round_label,
        "question": c.question,
        "switch_mode": c.switch_mode.as_str(),
        "state": c.state.as_str(),
        "revision": c.revision,
        "chosen": c.chosen,
        "note": c.note,
        "can_undo": c.can_undo,
        "last_write": {
            "action": c.last_write.action.as_str(),
            "actor": c.last_write.actor.as_str(),
            "via": c.last_write.via.as_str(),
            "at": c.last_write.at,
        },
        "recommendation": c.recommendation.as_ref().map(|r| json!({ "label": r.label, "reason": r.reason })),
        "candidates": c.candidates.iter().map(|k| json!({
            "label": k.label,
            "title": k.title,
            "note": k.note,
            "solo": audio(&k.solo),
            "scene": audio(&k.scene),
        })).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::{audio_content_type, parse_range, Range};
    use std::path::Path;

    #[test]
    fn ranges_parse_as_one_span_or_fall_back_to_the_whole_file() {
        assert_eq!(parse_range(None, 100), Range::Whole);
        assert_eq!(parse_range(Some("bytes=0-9"), 100), Range::Part(0, 9));
        assert_eq!(parse_range(Some("bytes=90-"), 100), Range::Part(90, 99));
        assert_eq!(parse_range(Some("bytes=-10"), 100), Range::Part(90, 99));
        assert_eq!(parse_range(Some("bytes=-500"), 100), Range::Part(0, 99));
        assert_eq!(parse_range(Some("bytes=50-500"), 100), Range::Part(50, 99));
        assert_eq!(parse_range(Some("bytes=100-"), 100), Range::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=-0"), 100), Range::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=9-0"), 100), Range::Whole);
        assert_eq!(parse_range(Some("bytes=0-1,5-6"), 100), Range::Whole);
        assert_eq!(parse_range(Some("items=0-1"), 100), Range::Whole);
        assert_eq!(parse_range(Some("bytes=a-b"), 100), Range::Whole);
    }

    #[test]
    fn content_types_cover_wav_m4a_webm_and_ogg() {
        assert_eq!(audio_content_type(Path::new("a.wav")), "audio/wav");
        assert_eq!(audio_content_type(Path::new("a.WAV")), "audio/wav");
        assert_eq!(audio_content_type(Path::new("a.m4a")), "audio/mp4");
        assert_eq!(audio_content_type(Path::new("a.webm")), "audio/webm");
        assert_eq!(audio_content_type(Path::new("a.WEBM")), "audio/webm");
        assert_eq!(audio_content_type(Path::new("a.ogg")), "audio/ogg");
        assert_eq!(audio_content_type(Path::new("a.opus")), "audio/ogg");
        assert_eq!(audio_content_type(Path::new("a.mp3")), "audio/mpeg");
        assert_eq!(audio_content_type(Path::new("a.flac")), "audio/flac");
        assert_eq!(audio_content_type(Path::new("a.bin")), "application/octet-stream");
    }
}
