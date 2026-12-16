"""Warm local audio/text embedding worker for sound-library.

One process holds one pinned CLAP2-Small checkpoint (audio and text towers from the same
weights file) and serves length-prefixed requests on a private Unix domain socket.
The wire protocol is specified in ``worker/PROTOCOL.md``; this file is its reference
implementation. Audio never leaves the machine: the only network use is the first
download of the pinned checkpoint from Hugging Face, and the process forces
``HF_HUB_OFFLINE=1`` as soon as the verified weights are on disk.

Run from ``worker/``::

    ./run-worker.sh                      # real model, default socket
    uv run python -m sl_worker.server --fake --socket /tmp/x.sock   # no model, tests
"""

from __future__ import annotations

import argparse
import fcntl
import hashlib
import json
import math
import os
import resource
import signal
import socket
import stat
import struct
import sys
import threading
import time
from pathlib import Path
from typing import Any, Protocol

import numpy as np

from . import __version__

PROTOCOL_VERSION = 1

# --- pinned checkpoint -------------------------------------------------------------
MODEL_ID = "laion/clap2-small-audioxl-s1B"
MODEL_REVISION = "c36ea6e8f98edc0e2ae847c6cf534f72655337d0"
WEIGHTS_FILE = "open_clip_model.safetensors"
# sha256 of WEIGHTS_FILE at MODEL_REVISION (equals the Hugging Face LFS object id).
WEIGHTS_SHA256 = "5cf19eefa2d65686851b5f0ae81d22b5918ff6eb9479fa35f762669cca1eab5c"
MODEL_FILES = (
    "open_clip_config.json",
    WEIGHTS_FILE,
    "open_clip_tiktoken/r50k_base.json",
    "open_clip_tiktoken/r50k_base.tiktoken",
)
SAMPLE_RATE = 32000
EMBED_DIM = 512
# The model was trained and evaluated on clips of at most 30 s; cost grows quadratically.
MAX_SECONDS = 30
MAX_FRAMES = MAX_SECONDS * SAMPLE_RATE

# --- protocol limits ---------------------------------------------------------------
MAX_HEADER_BYTES = 4 * 1024 * 1024
MAX_PAYLOAD_BYTES = 512 * 1024 * 1024
MAX_ITEMS = 4096
MID_MESSAGE_TIMEOUT_S = 120.0

DEFAULT_SOCKET = (
    "~/Library/Caches/sound-library/worker.sock"
    if sys.platform == "darwin"
    else os.path.join(os.environ.get("XDG_CACHE_HOME") or "~/.cache", "sound-library", "worker.sock")
)
DEFAULT_IDLE_SECONDS = 900.0

EXIT_OK = 0
EXIT_USAGE = 2
EXIT_ALREADY_RUNNING = 3
EXIT_MODEL = 4


def log(msg: str) -> None:
    print(f"[sl-worker {time.strftime('%H:%M:%S')}] {msg}", file=sys.stderr, flush=True)


class RequestError(Exception):
    """A request the worker rejects; the connection stays usable."""


class ProtocolError(Exception):
    """Framing is broken or over a limit; the connection is closed after the reply."""


class Embedder(Protocol):
    model: str
    revision: str
    checkpoint_sha256: str
    device: str
    dim: int

    def embed_text(self, texts: list[str]) -> np.ndarray: ...
    def embed_audio(self, clips: list[np.ndarray]) -> np.ndarray: ...
    def stats(self) -> dict[str, Any]: ...


def _l2_normalise(x: np.ndarray) -> np.ndarray:
    x = np.ascontiguousarray(x, dtype=np.float32)
    norms = np.linalg.norm(x, axis=1, keepdims=True)
    if not np.all(np.isfinite(norms)) or np.any(norms == 0.0):
        raise RequestError("model produced a non-finite or zero embedding")
    return (x / norms).astype("<f4", copy=False)


def prepare_text(text: str) -> str:
    """Model-card text rule: a caption written entirely in capitals (3+ words) is lowercased.

    The tokenizer is case-sensitive and the training captions use sentence case, so
    all-caps text tokenises into rare pieces. Everything else is passed through unchanged.
    """
    stripped = text.strip()
    if stripped.isupper() and len(stripped.split()) >= 3:
        return stripped.lower()
    return stripped


# =====================================================================================
# Fake embedder: deterministic, numpy only. For protocol tests without the model.
# =====================================================================================
class FakeEmbedder:
    model = "fake/sl-worker-test"
    revision = "fake"
    checkpoint_sha256 = hashlib.sha256(b"sl-worker fake embedder v1").hexdigest()
    device = "cpu"
    dim = EMBED_DIM

    def embed_text(self, texts: list[str]) -> np.ndarray:
        out = np.empty((len(texts), self.dim), dtype=np.float32)
        for i, text in enumerate(texts):
            seed = int.from_bytes(hashlib.sha256(prepare_text(text).encode()).digest()[:8], "little")
            out[i] = np.random.default_rng(seed).standard_normal(self.dim)
        return _l2_normalise(out)

    def embed_audio(self, clips: list[np.ndarray]) -> np.ndarray:
        out = np.empty((len(clips), self.dim), dtype=np.float32)
        n_fft = 2 * self.dim
        for i, clip in enumerate(clips):
            x = clip.astype(np.float32)
            pad = (-len(x)) % n_fft
            if pad:
                x = np.concatenate([x, np.zeros(pad, dtype=np.float32)])
            spec = np.abs(np.fft.rfft(x.reshape(-1, n_fft), axis=1))[:, : self.dim].mean(axis=0)
            spec = np.log1p(spec) + 1e-3  # never the zero vector, even for digital silence
            out[i] = spec
        return _l2_normalise(out)

    def stats(self) -> dict[str, Any]:
        return {}


# =====================================================================================
# Real embedder: CLAP2-Small through OpenCLIP.
# =====================================================================================
def default_model_dir() -> Path | None:
    explicit = os.environ.get("SL_MODEL_DIR")
    if explicit:
        return Path(explicit).expanduser()
    hf_home = os.environ.get("HF_HOME")
    if not hf_home:
        return None
    return Path(hf_home).expanduser() / "sl-worker" / MODEL_ID.replace("/", "--") / MODEL_REVISION


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as fh:
        while chunk := fh.read(8 * 1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


def offline_requested() -> bool:
    return os.environ.get("HF_HUB_OFFLINE", "").strip().lower() in {"1", "true", "yes", "on"}


def ensure_checkpoint(model_dir: Path, *, offline: bool) -> str:
    """Make sure the pinned files are in ``model_dir`` and return the weights sha256.

    Downloads the pinned revision once (plain files via ``local_dir`` so external exFAT
    volumes without symlinks work cleanly). Raises if the weights hash differs
    from the pin, so a swapped file can never be served under the pinned name.
    """
    missing = [name for name in MODEL_FILES if not (model_dir / name).is_file()]
    if missing:
        if offline:
            raise RuntimeError(
                f"checkpoint files missing in {model_dir}: {missing}; offline mode is on "
                "(HF_HUB_OFFLINE=1 / --offline). Run once with network access to download."
            )
        log(f"downloading {MODEL_ID}@{MODEL_REVISION[:12]} -> {model_dir} ({len(missing)} files)")
        from huggingface_hub import hf_hub_download

        model_dir.mkdir(parents=True, exist_ok=True)
        for name in missing:
            hf_hub_download(MODEL_ID, name, revision=MODEL_REVISION, local_dir=str(model_dir))
    actual = sha256_file(model_dir / WEIGHTS_FILE)
    if actual != WEIGHTS_SHA256:
        raise RuntimeError(
            f"{model_dir / WEIGHTS_FILE} has sha256 {actual}, expected pinned {WEIGHTS_SHA256}. "
            "Delete the file and download again."
        )
    return actual


class Clap2Embedder:
    model = MODEL_ID
    revision = MODEL_REVISION
    dim = EMBED_DIM

    def __init__(self, model_dir: Path, *, device: str = "auto", offline: bool = False,
                 batch_clips: int = 16, threads: int | None = None) -> None:
        self.checkpoint_sha256 = ensure_checkpoint(model_dir, offline=offline)
        # Weights are verified on disk: nothing below may touch the network.
        os.environ["HF_HUB_OFFLINE"] = "1"
        os.environ.setdefault("TOKENIZERS_PARALLELISM", "false")

        import open_clip
        import torch

        self._torch = torch
        if threads:
            torch.set_num_threads(threads)
        self.batch_clips = max(1, int(batch_clips))

        source = f"local-dir:{model_dir}"
        model, preprocess = open_clip.create_model_from_pretrained(source, device="cpu")
        self._model = model.eval()
        self._tokenizer = open_clip.get_tokenizer(source)
        self._patchify = preprocess()  # variable-length log-mel patches, no cap; length is checked per request
        if int(self._patchify.target_sr) != SAMPLE_RATE:
            raise RuntimeError(f"checkpoint sample rate {self._patchify.target_sr} != {SAMPLE_RATE}")
        if int(model.embed_dim) != EMBED_DIM:
            raise RuntimeError(f"checkpoint embed dim {model.embed_dim} != {EMBED_DIM}")
        # Tokens for a 10 s clip; the unit of the audio batch budget.
        self._ref_tokens = self._token_count(10 * SAMPLE_RATE)

        self.device = "cpu"
        self.fallback_reason: str | None = None
        want_mps = device in ("auto", "mps")
        if want_mps:
            if torch.backends.mps.is_available():
                try:
                    self._model.to("mps")
                    self.device = "mps"
                    self._self_check()
                except Exception as exc:  # noqa: BLE001 - any MPS failure means CPU
                    self._to_cpu(f"MPS self-check failed: {exc!r}")
            else:
                self.fallback_reason = "MPS not available in this torch build / on this machine"
                if device == "mps":
                    log(f"requested --device mps but {self.fallback_reason}; using cpu")
        if self.device == "cpu":
            self._self_check()

    # -- helpers ----------------------------------------------------------------------
    def _token_count(self, frames: int) -> int:
        cfg = self._patchify.cfg
        mel_frames = frames // cfg.hop_size + 1
        return cfg.freq_tokens * max(1, math.ceil(mel_frames / cfg.patch_time))

    def _to_cpu(self, reason: str) -> None:
        log(f"falling back to cpu: {reason}")
        self.fallback_reason = reason
        self._model.to("cpu")
        self.device = "cpu"

    def _self_check(self) -> None:
        rng = np.random.default_rng(0)
        audio = self._encode_audio_batch([rng.standard_normal(SAMPLE_RATE).astype(np.float32) * 0.1])
        text = self._encode_text_batch(["Water splashes."])
        if not (np.all(np.isfinite(audio)) and np.all(np.isfinite(text))):
            raise RuntimeError("non-finite embedding in self-check")

    def _run(self, fn, *args):
        """Run an encode function; if MPS fails at runtime, move to CPU once and retry."""
        try:
            return fn(*args)
        except RequestError:
            raise
        except Exception as exc:  # noqa: BLE001
            if self.device != "mps":
                raise
            self._to_cpu(f"MPS runtime error: {exc!r}")
            return fn(*args)

    # -- text -------------------------------------------------------------------------
    def _encode_text_batch(self, texts: list[str]) -> np.ndarray:
        torch = self._torch
        tokens = self._tokenizer(texts).to(self.device)
        with torch.inference_mode():
            feats = self._model.encode_text(tokens, normalize=True)
        return feats.float().cpu().numpy()

    def embed_text(self, texts: list[str]) -> np.ndarray:
        prepared = [prepare_text(t) for t in texts]
        chunks = [self._run(self._encode_text_batch, prepared[i:i + 64]) for i in range(0, len(prepared), 64)]
        return _l2_normalise(np.concatenate(chunks, axis=0))

    # -- audio ------------------------------------------------------------------------
    def _encode_audio_batch(self, clips: list[np.ndarray]) -> np.ndarray:
        torch = self._torch
        from torch.nn.utils.rnn import pad_sequence

        items = [self._patchify((torch.from_numpy(c).unsqueeze(0), SAMPLE_RATE)) for c in clips]
        batch = {k: pad_sequence([it[k] for it in items], batch_first=True).to(self.device) for k in items[0]}
        with torch.inference_mode():
            feats = self._model.encode_audio(batch, normalize=True)
        return feats.float().cpu().numpy()

    def _plan_batches(self, lengths: list[int]) -> list[list[int]]:
        """Group clip indices, longest first, under a quadratic (attention) cost budget."""
        order = sorted(range(len(lengths)), key=lambda i: -lengths[i])
        budget_sq = self.batch_clips * self._ref_tokens ** 2
        budget_lin = 4 * self.batch_clips * self._ref_tokens
        batches: list[list[int]] = []
        current: list[int] = []
        t_max = 0
        for idx in order:
            tokens = self._token_count(lengths[idx])
            if not current:
                current, t_max = [idx], tokens
                continue
            n = len(current) + 1
            if n * t_max ** 2 <= budget_sq and n * t_max <= budget_lin:
                current.append(idx)
            else:
                batches.append(current)
                current, t_max = [idx], tokens
        if current:
            batches.append(current)
        return batches

    def embed_audio(self, clips: list[np.ndarray]) -> np.ndarray:
        out = np.empty((len(clips), self.dim), dtype=np.float32)
        for group in self._plan_batches([len(c) for c in clips]):
            out[group] = self._run(self._encode_audio_batch, [clips[i] for i in group])
        return _l2_normalise(out)

    def stats(self) -> dict[str, Any]:
        torch = self._torch
        extra: dict[str, Any] = {"batch_clips": self.batch_clips, "torch_threads": torch.get_num_threads()}
        if self.fallback_reason:
            extra["device_fallback_reason"] = self.fallback_reason
        if self.device == "mps":
            extra["mps_driver_bytes"] = int(torch.mps.driver_allocated_memory())
        return extra


# =====================================================================================
# Framing
# =====================================================================================
def recv_exact(conn: socket.socket, n: int) -> bytes | None:
    """Read exactly n bytes. Returns None on clean EOF before the first byte."""
    buf = bytearray(n)
    view = memoryview(buf)
    got = 0
    while got < n:
        read = conn.recv_into(view[got:], n - got)
        if read == 0:
            if got == 0:
                return None
            raise ProtocolError(f"connection closed mid-message ({got}/{n} bytes)")
        got += read
    return bytes(buf)


def send_message(conn: socket.socket, header: dict[str, Any], payload: bytes = b"") -> None:
    header = dict(header)
    header["payload_bytes"] = len(payload)
    raw = json.dumps(header, separators=(",", ":"), ensure_ascii=False).encode("utf-8")
    conn.sendall(struct.pack("<I", len(raw)) + raw)
    if payload:
        conn.sendall(payload)


def read_message(conn: socket.socket) -> tuple[dict[str, Any], bytes] | None:
    """Read one request. Returns None on clean EOF between messages."""
    conn.settimeout(None)
    prefix = recv_exact(conn, 4)
    if prefix is None:
        return None
    conn.settimeout(MID_MESSAGE_TIMEOUT_S)
    (header_len,) = struct.unpack("<I", prefix)
    if header_len == 0 or header_len > MAX_HEADER_BYTES:
        raise ProtocolError(f"header length {header_len} outside 1..{MAX_HEADER_BYTES}")
    raw = recv_exact(conn, header_len)
    if raw is None:
        raise ProtocolError("connection closed before header")
    try:
        header = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ProtocolError(f"header is not UTF-8 JSON: {exc}") from exc
    if not isinstance(header, dict):
        raise ProtocolError("header must be a JSON object")
    payload_bytes = header.get("payload_bytes", 0)
    if not isinstance(payload_bytes, int) or isinstance(payload_bytes, bool) or payload_bytes < 0:
        raise ProtocolError("payload_bytes must be a non-negative integer")
    if payload_bytes > MAX_PAYLOAD_BYTES:
        raise ProtocolError(f"payload_bytes {payload_bytes} exceeds limit {MAX_PAYLOAD_BYTES}")
    payload = b""
    if payload_bytes:
        got = recv_exact(conn, payload_bytes)
        if got is None:
            raise ProtocolError("connection closed before payload")
        payload = got
    return header, payload


# =====================================================================================
# Server
# =====================================================================================
class Server:
    def __init__(self, embedder: Embedder, socket_path: Path, idle_seconds: float) -> None:
        self.embedder = embedder
        self.socket_path = socket_path
        self.idle_seconds = idle_seconds
        self._infer_lock = threading.Lock()
        self._state_lock = threading.Lock()
        self._active = 0
        self._last_activity = time.monotonic()
        self._stop = threading.Event()
        self._stop_reason = ""
        self._conns: set[socket.socket] = set()
        self._listener: socket.socket | None = None
        self._lock_fh = None
        self._started = time.monotonic()
        self._requests = 0

    # -- lifecycle --------------------------------------------------------------------
    def bind(self) -> None:
        parent = self.socket_path.parent
        parent.mkdir(parents=True, exist_ok=True)
        if str(parent).startswith(str(Path.home())):
            try:
                os.chmod(parent, 0o700)
            except OSError:
                pass
        if len(os.fsencode(str(self.socket_path))) > 103:
            raise SystemExit(f"socket path too long for AF_UNIX (max 103 bytes): {self.socket_path}")

        # One worker per socket path: an exclusive lock held for the process lifetime.
        lock_path = self.socket_path.with_name(self.socket_path.name + ".lock")
        self._lock_fh = open(lock_path, "a+")
        os.chmod(lock_path, 0o600)
        try:
            fcntl.flock(self._lock_fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            log(f"another worker already owns {self.socket_path}")
            raise SystemExit(EXIT_ALREADY_RUNNING) from None

        if self.socket_path.exists() or self.socket_path.is_symlink():
            st = os.lstat(self.socket_path)
            if not stat.S_ISSOCK(st.st_mode):
                raise SystemExit(
                    f"refusing to remove non-socket path at --socket: {self.socket_path}"
                )
            self.socket_path.unlink()  # stale socket: we hold the lock, so nobody is serving it

        listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        old_umask = os.umask(0o177)
        try:
            listener.bind(str(self.socket_path))
        finally:
            os.umask(old_umask)
        os.chmod(self.socket_path, 0o600)
        listener.listen(16)
        listener.settimeout(0.25)
        self._listener = listener

    def stop(self, reason: str) -> None:
        if not self._stop.is_set():
            self._stop_reason = reason
            self._stop.set()

    def serve_forever(self) -> str:
        assert self._listener is not None
        try:
            while not self._stop.is_set():
                try:
                    conn, _ = self._listener.accept()
                except TimeoutError:
                    self._check_idle()
                    continue
                except OSError:
                    if self._stop.is_set():
                        break
                    raise
                with self._state_lock:
                    self._conns.add(conn)
                threading.Thread(target=self._handle_conn, args=(conn,), daemon=True).start()
        finally:
            self.close()
        return self._stop_reason

    def _check_idle(self) -> None:
        if self.idle_seconds <= 0:
            return
        with self._state_lock:
            idle = self._active == 0 and time.monotonic() - self._last_activity >= self.idle_seconds
        if idle:
            self.stop(f"idle for {self.idle_seconds:g} s")

    def close(self) -> None:
        if self._listener is not None:
            try:
                self._listener.close()
            except OSError:
                pass
            self._listener = None
            try:
                self.socket_path.unlink()
            except FileNotFoundError:
                pass
        with self._state_lock:
            conns = list(self._conns)
            self._conns.clear()
        for conn in conns:
            try:
                conn.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass
            conn.close()
        if self._lock_fh is not None:
            lock_path = self.socket_path.with_name(self.socket_path.name + ".lock")
            try:
                lock_path.unlink()
            except FileNotFoundError:
                pass
            self._lock_fh.close()
            self._lock_fh = None

    # -- per connection ---------------------------------------------------------------
    def _handle_conn(self, conn: socket.socket) -> None:
        try:
            while not self._stop.is_set():
                try:
                    message = read_message(conn)
                except ProtocolError as exc:
                    self._try_send(conn, {"ok": False, "error": f"protocol error: {exc}"})
                    return
                except (TimeoutError, OSError):
                    return
                if message is None:
                    return
                header, payload = message
                with self._state_lock:
                    self._active += 1
                    self._requests += 1
                try:
                    try:
                        reply, body, shutdown = self._dispatch(header, payload)
                    except RequestError as exc:
                        reply, body, shutdown = {"ok": False, "error": str(exc)}, b"", False
                    except Exception as exc:  # noqa: BLE001 - never kill the worker on one request
                        log(f"internal error on op={header.get('op')!r}: {exc!r}")
                        reply, body, shutdown = {"ok": False, "error": f"internal error: {exc!r}"}, b"", False
                    if not self._try_send(conn, reply, body):
                        return
                finally:
                    with self._state_lock:
                        self._active -= 1
                        self._last_activity = time.monotonic()
                if shutdown:
                    self.stop("shutdown request")
                    return
        finally:
            with self._state_lock:
                self._conns.discard(conn)
            try:
                conn.close()
            except OSError:
                pass

    @staticmethod
    def _try_send(conn: socket.socket, header: dict[str, Any], payload: bytes = b"") -> bool:
        try:
            conn.settimeout(MID_MESSAGE_TIMEOUT_S)
            send_message(conn, header, payload)
            return True
        except OSError:
            return False

    # -- ops --------------------------------------------------------------------------
    def _meta(self, count: int) -> dict[str, Any]:
        e = self.embedder
        return {
            "ok": True,
            "dim": e.dim,
            "count": count,
            "model": e.model,
            "checkpoint_sha256": e.checkpoint_sha256,
            "device": e.device,
            "sample_rate": SAMPLE_RATE,
            "max_seconds": MAX_SECONDS,
        }

    def _info(self) -> dict[str, Any]:
        meta = self._meta(0)
        meta.update({
            "protocol": PROTOCOL_VERSION,
            "worker_version": __version__,
            "revision": self.embedder.revision,
            "max_frames": MAX_FRAMES,
            "pid": os.getpid(),
            "idle_seconds": self.idle_seconds,
            "stats": {
                "uptime_seconds": round(time.monotonic() - self._started, 3),
                "requests": self._requests,
                # ru_maxrss is bytes on macOS and KiB on Linux.
                "rss_peak_bytes": int(resource.getrusage(resource.RUSAGE_SELF).ru_maxrss)
                * (1024 if sys.platform.startswith("linux") else 1),
                **self.embedder.stats(),
            },
        })
        return meta

    def _dispatch(self, header: dict[str, Any], payload: bytes) -> tuple[dict[str, Any], bytes, bool]:
        op = header.get("op")
        if op == "info":
            self._no_payload(op, payload)
            return self._info(), b"", False
        if op == "shutdown":
            self._no_payload(op, payload)
            return self._meta(0), b"", True
        if op == "embed_text":
            self._no_payload(op, payload)
            texts = header.get("texts")
            if not isinstance(texts, list) or not all(isinstance(t, str) for t in texts):
                raise RequestError("embed_text: 'texts' must be an array of strings")
            if len(texts) > MAX_ITEMS:
                raise RequestError(f"embed_text: at most {MAX_ITEMS} texts per request")
            for i, text in enumerate(texts):
                if not text.strip():
                    raise RequestError(f"embed_text: texts[{i}] is empty")
            if not texts:
                return self._meta(0), b"", False
            with self._infer_lock:
                vectors = self.embedder.embed_text(texts)
            return self._vector_reply(vectors, len(texts))
        if op == "embed_audio":
            clips = self._parse_audio(header, payload)
            if not clips:
                return self._meta(0), b"", False
            with self._infer_lock:
                vectors = self.embedder.embed_audio(clips)
            return self._vector_reply(vectors, len(clips))
        raise RequestError(f"unknown op {op!r} (expected info, embed_text, embed_audio, shutdown)")

    @staticmethod
    def _no_payload(op: str, payload: bytes) -> None:
        if payload:
            raise RequestError(f"{op}: unexpected payload ({len(payload)} bytes)")

    def _vector_reply(self, vectors: np.ndarray, count: int) -> tuple[dict[str, Any], bytes, bool]:
        if vectors.shape != (count, self.embedder.dim):
            raise RuntimeError(f"embedder returned shape {vectors.shape}, expected {(count, self.embedder.dim)}")
        return self._meta(count), vectors.astype("<f4", copy=False).tobytes(), False

    @staticmethod
    def _parse_audio(header: dict[str, Any], payload: bytes) -> list[np.ndarray]:
        rate = header.get("sample_rate")
        if rate != SAMPLE_RATE or isinstance(rate, bool):
            raise RequestError(f"embed_audio: sample_rate must be {SAMPLE_RATE}, got {rate!r}")
        lengths = header.get("lengths")
        if not isinstance(lengths, list) or not all(isinstance(n, int) and not isinstance(n, bool) for n in lengths):
            raise RequestError("embed_audio: 'lengths' must be an array of integers (frames per clip)")
        if len(lengths) > MAX_ITEMS:
            raise RequestError(f"embed_audio: at most {MAX_ITEMS} clips per request")
        for i, n in enumerate(lengths):
            if n < 1:
                raise RequestError(f"embed_audio: lengths[{i}] = {n}; every clip needs at least 1 frame")
            if n > MAX_FRAMES:
                raise RequestError(
                    f"embed_audio: lengths[{i}] = {n} frames exceeds {MAX_FRAMES} ({MAX_SECONDS} s at {SAMPLE_RATE} Hz)"
                )
        expected = 4 * sum(lengths)
        if expected != len(payload):
            raise RequestError(
                f"embed_audio: payload_bytes {len(payload)} != 4 * sum(lengths) = {expected}"
            )
        samples = np.frombuffer(payload, dtype="<f4")
        if not np.all(np.isfinite(samples)):
            raise RequestError("embed_audio: payload contains NaN or infinite samples")
        clips: list[np.ndarray] = []
        offset = 0
        for n in lengths:
            clips.append(samples[offset:offset + n].astype(np.float32, copy=True))
            offset += n
        return clips


# =====================================================================================
# CLI
# =====================================================================================
def build_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(prog="sl-worker", description=__doc__.split("\n\n")[0])
    p.add_argument("--socket", default=DEFAULT_SOCKET, help=f"Unix socket path (default {DEFAULT_SOCKET})")
    p.add_argument("--idle-seconds", type=float, default=DEFAULT_IDLE_SECONDS,
                   help="exit after this long without a request (0 disables; default 900)")
    p.add_argument("--device", choices=("auto", "mps", "cpu"), default=os.environ.get("SL_WORKER_DEVICE", "auto"),
                   help="auto = MPS when it works, else CPU")
    p.add_argument("--model-dir", default=None,
                   help="folder holding the pinned checkpoint (default $SL_MODEL_DIR or $HF_HOME/sl-worker/...)")
    p.add_argument("--offline", action="store_true", help="never download (same as HF_HUB_OFFLINE=1)")
    p.add_argument("--batch-clips", type=int, default=int(os.environ.get("SL_WORKER_BATCH_CLIPS", "16")),
                   help="audio batch budget in 10 s clips")
    p.add_argument("--threads", type=int, default=None, help="torch CPU threads (default: torch's choice)")
    p.add_argument("--download-only", action="store_true", help="fetch and verify the checkpoint, then exit")
    p.add_argument("--fake", action="store_true", help="deterministic numpy embedder, no model (tests)")
    return p


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    socket_path = Path(args.socket).expanduser()
    t0 = time.monotonic()

    embedder: Embedder
    if args.fake:
        embedder = FakeEmbedder()
    else:
        model_dir = Path(args.model_dir).expanduser() if args.model_dir else default_model_dir()
        if model_dir is None:
            log("no model folder: set HF_HOME or SL_MODEL_DIR, or pass --model-dir (run-worker.sh does this)")
            return EXIT_USAGE
        offline = args.offline or offline_requested()
        try:
            if args.download_only:
                digest = ensure_checkpoint(model_dir, offline=offline)
                print(json.dumps({"event": "downloaded", "model_dir": str(model_dir), "checkpoint_sha256": digest}),
                      flush=True)
                return EXIT_OK
            embedder = Clap2Embedder(model_dir, device=args.device, offline=offline,
                                     batch_clips=args.batch_clips, threads=args.threads)
        except Exception as exc:  # noqa: BLE001
            log(f"model load failed: {exc!r}")
            return EXIT_MODEL

    server = Server(embedder, socket_path, args.idle_seconds)
    server.bind()

    def on_signal(signum, _frame):
        server.stop(f"signal {signal.Signals(signum).name}")

    signal.signal(signal.SIGTERM, on_signal)
    signal.signal(signal.SIGINT, on_signal)

    ready = server._info()
    ready.update({"event": "ready", "socket": str(socket_path), "load_seconds": round(time.monotonic() - t0, 3)})
    del ready["ok"]
    print(json.dumps(ready), flush=True)
    log(f"ready on {socket_path} model={embedder.model} device={embedder.device} "
        f"load={ready['load_seconds']} s idle={args.idle_seconds:g} s")

    reason = server.serve_forever()
    log(f"exiting: {reason}")
    print(json.dumps({"event": "exit", "reason": reason}), flush=True)
    return EXIT_OK


if __name__ == "__main__":
    sys.exit(main())
