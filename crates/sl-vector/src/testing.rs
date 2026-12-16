//! A stand-in for the embedding worker, for tests of this crate and of the
//! crates built on it. It speaks the worker's wire format on a Unix socket
//! and embeds with simple arithmetic in place of a model:
//!
//! - audio is placed by how bright it is (zero crossings) and how peaky;
//! - text is placed by a few known words (`hiss` and `spray` are bright,
//!   `rumble` and `underwater` are dark, `splash` and `impact` are peaky) and
//!   by a hash of every other word.
//!
//! Bright noise therefore lands near "hiss", which is enough to prove the
//! plumbing around a model without loading one.

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct FakeModel {
    pub model: String,
    pub checkpoint_sha256: String,
    pub dim: usize,
    pub sample_rate: u32,
    pub max_seconds: u32,
}

impl Default for FakeModel {
    fn default() -> Self {
        FakeModel {
            model: "fake/sl-worker-test".into(),
            checkpoint_sha256: "fake-checkpoint".into(),
            dim: 32,
            sample_rate: 32_000,
            max_seconds: 30,
        }
    }
}

const BRIGHT: [&str; 7] = ["bright", "hiss", "hisses", "spray", "fizz", "fizzy", "fine"];
const DARK: [&str; 6] = ["dark", "deep", "rumble", "underwater", "low", "muffled"];
const PEAKY: [&str; 6] = ["splash", "hit", "impact", "click", "pulse", "drip"];

fn normalise(mut v: Vec<f32>) -> Vec<f32> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        v.iter_mut().for_each(|x| *x /= norm);
    }
    v
}

/// The vector the fake worker gives a text.
pub fn embed_text(text: &str, dim: usize) -> Vec<f32> {
    let mut v = vec![0.0f32; dim.max(4)];
    for word in text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()) {
        if BRIGHT.contains(&word) {
            v[0] += 1.0;
        } else if DARK.contains(&word) {
            v[1] += 1.0;
        } else if PEAKY.contains(&word) {
            v[2] += 1.0;
        } else {
            let hash = word.bytes().fold(1469598103934665603u64, |h, b| (h ^ b as u64).wrapping_mul(1099511628211));
            let slot = 3 + (hash % (v.len() as u64 - 3)) as usize;
            v[slot] += 0.25;
        }
    }
    v.truncate(dim);
    normalise(v)
}

/// The vector the fake worker gives a mono clip.
pub fn embed_audio(clip: &[f32], dim: usize) -> Vec<f32> {
    let mut v = vec![0.0f32; dim.max(4)];
    let crossings = clip.windows(2).filter(|w| (w[0] >= 0.0) != (w[1] >= 0.0)).count();
    let brightness = (2.0 * crossings as f32 / clip.len().max(1) as f32).clamp(0.0, 1.0);
    let peak = clip.iter().fold(0.0f32, |m, x| m.max(x.abs()));
    let rms = (clip.iter().map(|x| x * x).sum::<f32>() / clip.len().max(1) as f32).sqrt();
    let crest = if rms > 1e-9 { (peak / rms).log10() * 20.0 } else { 0.0 };
    v[0] = brightness;
    v[1] = 1.0 - brightness;
    v[2] = ((crest - 10.0) / 20.0).clamp(0.0, 1.0);
    v[3] = 0.05;
    v.truncate(dim);
    normalise(v)
}

fn read_message(stream: &mut UnixStream) -> std::io::Result<(Value, Vec<u8>)> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let mut raw = vec![0u8; u32::from_le_bytes(len) as usize];
    stream.read_exact(&mut raw)?;
    let header: Value = serde_json::from_slice(&raw).map_err(std::io::Error::other)?;
    let mut payload = vec![0u8; header.get("payload_bytes").and_then(Value::as_u64).unwrap_or(0) as usize];
    stream.read_exact(&mut payload)?;
    Ok((header, payload))
}

fn write_message(stream: &mut UnixStream, mut header: Value, payload: &[u8]) -> std::io::Result<()> {
    header["payload_bytes"] = json!(payload.len());
    let raw = serde_json::to_vec(&header)?;
    stream.write_all(&(raw.len() as u32).to_le_bytes())?;
    stream.write_all(&raw)?;
    stream.write_all(payload)?;
    stream.flush()
}

fn answer(model: &FakeModel, header: &Value, payload: &[u8]) -> Result<(usize, Vec<f32>), String> {
    match header.get("op").and_then(Value::as_str) {
        Some("info") | Some("shutdown") => Ok((0, Vec::new())),
        Some("embed_text") => {
            let texts = header.get("texts").and_then(Value::as_array).ok_or("embed_text: texts must be an array")?;
            let mut out = Vec::with_capacity(texts.len() * model.dim);
            for text in texts {
                let text = text.as_str().map(str::trim).filter(|t| !t.is_empty());
                out.extend(embed_text(text.ok_or("embed_text: texts must be non-empty strings")?, model.dim));
            }
            Ok((texts.len(), out))
        }
        Some("embed_audio") => {
            let rate = header.get("sample_rate").and_then(Value::as_u64).unwrap_or(0);
            if rate != model.sample_rate as u64 {
                return Err(format!("embed_audio: sample_rate must be {}, got {rate}", model.sample_rate));
            }
            let lengths: Vec<usize> = header
                .get("lengths")
                .and_then(Value::as_array)
                .ok_or("embed_audio: lengths must be an array")?
                .iter()
                .map(|l| l.as_u64().unwrap_or(0) as usize)
                .collect();
            let max_frames = (model.max_seconds * model.sample_rate) as usize;
            if lengths.iter().any(|l| *l == 0 || *l > max_frames) {
                return Err(format!("embed_audio: each clip must hold 1 to {max_frames} frames"));
            }
            if payload.len() != 4 * lengths.iter().sum::<usize>() {
                return Err("embed_audio: payload_bytes must equal 4 * sum(lengths)".into());
            }
            let samples: Vec<f32> =
                payload.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
            let mut out = Vec::with_capacity(lengths.len() * model.dim);
            let mut at = 0;
            for len in &lengths {
                out.extend(embed_audio(&samples[at..at + len], model.dim));
                at += len;
            }
            Ok((lengths.len(), out))
        }
        other => Err(format!("unknown op {other:?}")),
    }
}

/// Serve one connection. Returns true when the client asked for shutdown.
fn serve_connection(mut stream: UnixStream, model: &FakeModel, requests: &AtomicUsize) -> bool {
    while let Ok((header, payload)) = read_message(&mut stream) {
        requests.fetch_add(1, Ordering::Relaxed);
        let reply = match answer(model, &header, &payload) {
            Ok((count, vectors)) => {
                let body: Vec<u8> = vectors.iter().flat_map(|v| v.to_le_bytes()).collect();
                let head = json!({
                    "ok": true, "dim": model.dim, "count": count, "model": model.model,
                    "checkpoint_sha256": model.checkpoint_sha256, "device": "cpu",
                    "sample_rate": model.sample_rate, "max_seconds": model.max_seconds,
                    "max_frames": model.max_seconds * model.sample_rate, "protocol": 1,
                });
                write_message(&mut stream, head, &body)
            }
            Err(message) => write_message(&mut stream, json!({ "ok": false, "error": message }), &[]),
        };
        if reply.is_err() {
            return false;
        }
        if header.get("op").and_then(Value::as_str) == Some("shutdown") {
            return true;
        }
    }
    false
}

fn accept_loop(listener: UnixListener, model: FakeModel, stop: Arc<AtomicBool>, requests: Arc<AtomicUsize>) {
    listener.set_nonblocking(true).expect("nonblocking listener");
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).expect("blocking stream");
                let (model, stop, requests) = (model.clone(), stop.clone(), requests.clone());
                std::thread::spawn(move || {
                    if serve_connection(stream, &model, &requests) {
                        stop.store(true, Ordering::Relaxed);
                    }
                });
            }
            Err(_) => std::thread::sleep(Duration::from_millis(2)),
        }
    }
}

/// A fake worker serving on a socket until it is dropped.
pub struct FakeWorker {
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    requests: Arc<AtomicUsize>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl FakeWorker {
    pub fn start(socket: &Path) -> FakeWorker {
        Self::start_with(socket, FakeModel::default())
    }

    pub fn start_with(socket: &Path, model: FakeModel) -> FakeWorker {
        let listener = UnixListener::bind(socket).expect("bind the fake worker socket");
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(AtomicUsize::new(0));
        let thread = {
            let (stop, requests) = (stop.clone(), requests.clone());
            std::thread::spawn(move || accept_loop(listener, model, stop, requests))
        };
        FakeWorker { socket: socket.to_path_buf(), stop, requests, thread: Some(thread) }
    }

    /// Serve in this thread until a client asks for shutdown.
    pub fn serve(socket: &Path, model: FakeModel) {
        let listener = UnixListener::bind(socket).expect("bind the fake worker socket");
        accept_loop(listener, model, Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
        let _ = std::fs::remove_file(socket);
    }

    /// Requests answered so far, of any kind.
    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::Relaxed)
    }
}

impl Drop for FakeWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}
