//! Client for the local embedding worker.
//!
//! The worker is a separate process that holds the model and answers on a
//! Unix socket. A message is a 4-byte little-endian header length, a JSON
//! header and a raw payload whose length the header gives in `payload_bytes`.
//! Vectors travel as little-endian `f32`. Model facts (sample rate, longest
//! clip, dimensions, checkpoint) are read from the worker, never assumed.

use crate::ModelIdentity;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_HEADER_BYTES: usize = 4 * 1024 * 1024;
const MAX_PAYLOAD_BYTES: usize = 512 * 1024 * 1024;
/// Most texts or clips the worker takes in one request.
pub const MAX_ITEMS_PER_REQUEST: usize = 4096;

#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    /// No worker answers and none could be started. `reason` is a stable
    /// code: `not_running`, `start_failed`, `start_timeout`.
    #[error("the embedding worker is unavailable ({reason}): {detail}")]
    Unavailable { reason: &'static str, detail: String },
    /// The worker read the request and answered with an error.
    #[error("the embedding worker refused the request: {0}")]
    Refused(String),
    /// The exchange broke the wire format.
    #[error("the embedding worker broke the protocol: {0}")]
    Protocol(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// What the worker says about its model.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerInfo {
    pub identity: ModelIdentity,
    /// Rate the audio must be sent at, mono.
    pub sample_rate: u32,
    /// Longest clip the model takes, in frames at `sample_rate`.
    pub max_frames: usize,
    /// `mps` or `cpu`.
    pub device: String,
}

/// Vectors returned by one request, in request order, each of unit length.
#[derive(Debug, Clone, PartialEq)]
pub struct Embeddings {
    pub identity: ModelIdentity,
    pub count: usize,
    pub dim: usize,
    /// `count × dim` values, row major.
    pub vectors: Vec<f32>,
    /// Backend that produced this response.
    pub device: String,
}

impl Embeddings {
    pub fn row(&self, i: usize) -> &[f32] {
        &self.vectors[i * self.dim..(i + 1) * self.dim]
    }
}

pub struct WorkerClient {
    stream: UnixStream,
}

fn identity_of(header: &Value) -> Result<ModelIdentity, WorkerError> {
    let text = |key: &str| {
        header
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| WorkerError::Protocol(format!("the response has no {key}")))
    };
    let dim = header
        .get("dim")
        .and_then(Value::as_u64)
        .ok_or_else(|| WorkerError::Protocol("the response has no dim".into()))?;
    Ok(ModelIdentity { model: text("model")?, checkpoint_sha256: text("checkpoint_sha256")?, dim: dim as usize })
}

impl WorkerClient {
    /// Connect to a running worker. The socket exists only once the model is
    /// loaded, so a successful connection means the worker is ready.
    pub fn connect(socket: &Path) -> Result<WorkerClient, WorkerError> {
        let stream = UnixStream::connect(socket)?;
        stream.set_read_timeout(Some(Duration::from_secs(600)))?;
        stream.set_write_timeout(Some(Duration::from_secs(600)))?;
        Ok(WorkerClient { stream })
    }

    fn request(&mut self, mut header: Value, payload: &[u8]) -> Result<(Value, Vec<u8>), WorkerError> {
        if !payload.is_empty() {
            header["payload_bytes"] = json!(payload.len());
        }
        let raw = serde_json::to_vec(&header).map_err(|e| WorkerError::Protocol(e.to_string()))?;
        self.stream.write_all(&(raw.len() as u32).to_le_bytes())?;
        self.stream.write_all(&raw)?;
        self.stream.write_all(payload)?;
        self.stream.flush()?;

        let mut len = [0u8; 4];
        self.stream.read_exact(&mut len)?;
        let len = u32::from_le_bytes(len) as usize;
        if len == 0 || len > MAX_HEADER_BYTES {
            return Err(WorkerError::Protocol(format!("header length {len}")));
        }
        let mut raw = vec![0u8; len];
        self.stream.read_exact(&mut raw)?;
        let reply: Value =
            serde_json::from_slice(&raw).map_err(|e| WorkerError::Protocol(format!("header: {e}")))?;
        let payload_bytes = reply.get("payload_bytes").and_then(Value::as_u64).unwrap_or(0) as usize;
        if payload_bytes > MAX_PAYLOAD_BYTES {
            return Err(WorkerError::Protocol(format!("payload of {payload_bytes} bytes")));
        }
        let mut body = vec![0u8; payload_bytes];
        self.stream.read_exact(&mut body)?;
        if reply.get("ok").and_then(Value::as_bool) != Some(true) {
            let message = reply.get("error").and_then(Value::as_str).unwrap_or("unknown worker error");
            return Err(WorkerError::Refused(message.to_string()));
        }
        Ok((reply, body))
    }

    fn vectors(&mut self, header: Value, payload: &[u8], expected: usize) -> Result<Embeddings, WorkerError> {
        let (reply, body) = self.request(header, payload)?;
        let identity = identity_of(&reply)?;
        let count = reply.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
        if count != expected || body.len() != count * identity.dim * 4 {
            return Err(WorkerError::Protocol(format!(
                "asked for {expected} vectors of {} values, got {count} in {} bytes",
                identity.dim,
                body.len()
            )));
        }
        let vectors = body.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
        let device = reply.get("device").and_then(Value::as_str).unwrap_or("unknown").to_string();
        Ok(Embeddings { dim: identity.dim, identity, count, vectors, device })
    }

    pub fn info(&mut self) -> Result<WorkerInfo, WorkerError> {
        let (reply, _) = self.request(json!({ "op": "info" }), &[])?;
        let number = |key: &str| {
            reply
                .get(key)
                .and_then(Value::as_u64)
                .ok_or_else(|| WorkerError::Protocol(format!("info has no {key}")))
        };
        let sample_rate = number("sample_rate")? as u32;
        let max_frames = match reply.get("max_frames").and_then(Value::as_u64) {
            Some(frames) => frames as usize,
            None => (number("max_seconds")? * sample_rate as u64) as usize,
        };
        Ok(WorkerInfo {
            identity: identity_of(&reply)?,
            sample_rate,
            max_frames,
            device: reply.get("device").and_then(Value::as_str).unwrap_or("unknown").to_string(),
        })
    }

    /// One vector per text. Text is embedded as written.
    pub fn embed_text(&mut self, texts: &[&str]) -> Result<Embeddings, WorkerError> {
        self.vectors(json!({ "op": "embed_text", "texts": texts }), &[], texts.len())
    }

    /// One vector per clip. Clips are mono at the worker's sample rate, each
    /// at most its longest clip.
    pub fn embed_audio(&mut self, sample_rate: u32, clips: &[&[f32]]) -> Result<Embeddings, WorkerError> {
        let lengths: Vec<usize> = clips.iter().map(|c| c.len()).collect();
        let mut payload = Vec::with_capacity(lengths.iter().sum::<usize>() * 4);
        for clip in clips {
            for sample in clip.iter() {
                payload.extend_from_slice(&sample.to_le_bytes());
            }
        }
        self.vectors(
            json!({ "op": "embed_audio", "sample_rate": sample_rate, "lengths": lengths }),
            &payload,
            clips.len(),
        )
    }

    /// Ask the worker to stop.
    pub fn shutdown(mut self) -> Result<(), WorkerError> {
        self.request(json!({ "op": "shutdown" }), &[]).map(|_| ())
    }
}

/// Finds the running worker or starts one.
#[derive(Debug, Clone)]
pub struct WorkerLauncher {
    pub socket: PathBuf,
    /// Program run as `<program> --socket <socket>` when no worker answers.
    /// `None` never starts one.
    pub program: Option<PathBuf>,
    /// How long to wait for a started worker to load its model.
    pub start_timeout: Duration,
}

impl WorkerLauncher {
    /// Connect to the worker without starting one.
    pub fn connect(&self) -> Result<WorkerClient, WorkerError> {
        WorkerClient::connect(&self.socket).map_err(|e| WorkerError::Unavailable {
            reason: "not_running",
            detail: format!("no worker answers on its socket ({e})"),
        })
    }

    /// Connect to the worker, starting it first when none answers. The
    /// started worker keeps running after this process ends and stops itself
    /// when idle.
    pub fn connect_or_start(&self) -> Result<WorkerClient, WorkerError> {
        let absent = match self.connect() {
            Ok(client) => return Ok(client),
            Err(e) => e,
        };
        let Some(program) = &self.program else {
            return Err(WorkerError::Unavailable {
                reason: "not_running",
                detail: format!(
                    "{absent}; no worker launcher configured (set worker_program in config.toml or SOUND_LIBRARY_WORKER)"
                ),
            });
        };
        let failed = |detail: String| WorkerError::Unavailable { reason: "start_failed", detail };
        if let Some(parent) = self.socket.parent() {
            std::fs::create_dir_all(parent).map_err(|e| failed(format!("socket folder: {e}")))?;
        }
        // The worker writes its log to a file so that it never holds a pipe
        // to a caller that has gone.
        let log_path = self.socket.with_extension("log");
        let log = std::fs::File::create(&log_path).map_err(|e| failed(format!("worker log: {e}")))?;
        let log_err = log.try_clone().map_err(|e| failed(format!("worker log: {e}")))?;
        let mut child = Command::new(program)
            .arg("--socket")
            .arg(&self.socket)
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(log_err)
            // Its own process group: an interrupt aimed at the caller leaves
            // the worker running for the next caller.
            .process_group(0)
            .spawn()
            .map_err(|e| failed(format!("the worker program could not be run: {e}")))?;

        let started = Instant::now();
        let mut exited: Option<String> = None;
        loop {
            if let Ok(client) = WorkerClient::connect(&self.socket) {
                return Ok(client);
            }
            if exited.is_none() {
                if let Ok(Some(status)) = child.try_wait() {
                    // Exit code 3 means another worker owns the socket and is
                    // still loading, so keep waiting for that one.
                    if status.code() != Some(3) {
                        return Err(failed(format!("the worker program stopped with {status} before serving")));
                    }
                    exited = Some(status.to_string());
                }
            }
            if started.elapsed() >= self.start_timeout {
                return Err(WorkerError::Unavailable {
                    reason: "start_timeout",
                    detail: format!(
                        "the worker did not serve within {} s; it may still be loading its model",
                        self.start_timeout.as_secs()
                    ),
                });
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}
