"""Worker tests.

Fast tests drive a subprocess started with ``--fake`` (numpy only, no model).
Tests marked ``model`` load the real pinned CLAP2-Small checkpoint.

    ./run-tests.sh                 # everything
    ./run-tests.sh -m "not model"  # fast protocol tests only
"""

from __future__ import annotations

import json
import os
import signal
import stat
import struct
import socket
import subprocess
import sys
import time
from pathlib import Path

import numpy as np
import pytest

from sl_worker import server
from sl_worker.client import WorkerError

WORKER_DIR = Path(__file__).resolve().parents[1]

RATE = server.SAMPLE_RATE
DIM = server.EMBED_DIM
META_KEYS = {"ok", "dim", "count", "model", "checkpoint_sha256", "device", "sample_rate", "max_seconds",
             "payload_bytes"}


def noise(seconds: float, seed: int = 0, amp: float = 0.2) -> np.ndarray:
    return (np.random.default_rng(seed).standard_normal(int(seconds * RATE)) * amp).astype(np.float32)


def sine(seconds: float, hz: float = 440.0, amp: float = 0.3) -> np.ndarray:
    t = np.arange(int(seconds * RATE), dtype=np.float32) / RATE
    return (np.sin(2 * np.pi * hz * t) * amp).astype(np.float32)


def cosine(a: np.ndarray, b: np.ndarray) -> float:
    return float(np.dot(a, b) / (np.linalg.norm(a) * np.linalg.norm(b)))


def wait_exit(proc, timeout: float) -> int:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        code = proc.poll()
        if code is not None:
            return code
        time.sleep(0.05)
    raise AssertionError(f"worker still running after {timeout} s")


# ------------------------------------------------------------------------------------
# Protocol, fake embedder
# ------------------------------------------------------------------------------------
def test_info_round_trip(fake_worker):
    with fake_worker.client() as c:
        reply, payload = c.request({"op": "info"})
    assert payload == b""
    assert META_KEYS <= set(reply)
    assert reply["ok"] is True
    assert reply["count"] == 0 and reply["payload_bytes"] == 0
    assert reply["dim"] == DIM
    assert reply["sample_rate"] == RATE
    assert reply["max_seconds"] == server.MAX_SECONDS
    assert reply["device"] in ("mps", "cpu")
    assert len(reply["checkpoint_sha256"]) == 64
    assert reply["protocol"] == server.PROTOCOL_VERSION


def test_text_round_trip(fake_worker):
    texts = ["Water splashes.", "Bubbles rise underwater.", "Water splashes."]
    with fake_worker.client() as c:
        reply, payload = c.request({"op": "embed_text", "texts": texts})
        assert reply["ok"] is True and reply["count"] == 3
        assert reply["payload_bytes"] == len(payload) == 3 * DIM * 4
        vectors = np.frombuffer(payload, dtype="<f4").reshape(3, DIM)
        np.testing.assert_allclose(np.linalg.norm(vectors, axis=1), 1.0, atol=1e-5)
        np.testing.assert_array_equal(vectors[0], vectors[2])
        assert cosine(vectors[0], vectors[1]) < 0.999
        # empty list is valid and returns no vectors
        reply, payload = c.request({"op": "embed_text", "texts": []})
        assert reply["ok"] is True and reply["count"] == 0 and payload == b""


def test_audio_round_trip_and_repeatability(fake_worker):
    clips = [noise(1.0, 1), sine(0.5), noise(2.0, 2)]
    with fake_worker.client() as c:
        first, reply = c.embed_audio(clips, RATE)
        assert reply["count"] == 3 and reply["payload_bytes"] == 3 * DIM * 4
        assert first.shape == (3, DIM)
        np.testing.assert_allclose(np.linalg.norm(first, axis=1), 1.0, atol=1e-5)
        # several requests on one connection; same audio twice
        second, _ = c.embed_audio(clips, RATE)
        for a, b in zip(first, second):
            assert cosine(a, b) > 0.999
        assert cosine(first[0], first[1]) < 0.999


def test_wrong_sample_rate_is_an_error_and_connection_survives(fake_worker):
    clip = noise(0.5)
    with fake_worker.client() as c:
        reply, payload = c.request(
            {"op": "embed_audio", "sample_rate": 48000, "lengths": [len(clip)]}, clip.tobytes())
        assert reply["ok"] is False and payload == b""
        assert "sample_rate" in reply["error"] and str(RATE) in reply["error"]
        with pytest.raises(WorkerError, match="sample_rate"):
            c.embed_audio([clip], 44100)
        # the stream is still in sync
        vectors, _ = c.embed_audio([clip], RATE)
        assert vectors.shape == (1, DIM)


@pytest.mark.parametrize("header, payload, needle", [
    ({"op": "embed_audio", "sample_rate": RATE, "lengths": [100]}, b"\x00" * 396, "payload_bytes"),
    ({"op": "embed_audio", "sample_rate": RATE, "lengths": [0]}, b"", "at least 1 frame"),
    ({"op": "embed_audio", "sample_rate": RATE, "lengths": "x"}, b"", "lengths"),
    ({"op": "embed_audio", "sample_rate": RATE, "lengths": [server.MAX_FRAMES + 1]},
     b"\x00" * (4 * (server.MAX_FRAMES + 1)), "exceeds"),
    ({"op": "embed_audio", "sample_rate": RATE, "lengths": [1]}, struct.pack("<f", float("nan")), "NaN"),
    ({"op": "embed_text", "texts": "water"}, b"", "array of strings"),
    ({"op": "embed_text", "texts": ["ok", "  "]}, b"", "empty"),
    ({"op": "info"}, b"\x00" * 4, "unexpected payload"),
    ({"op": "explode"}, b"", "unknown op"),
    ({}, b"", "unknown op"),
])
def test_request_errors(fake_worker, header, payload, needle):
    with fake_worker.client() as c:
        reply, body = c.request(header, payload)
        assert reply["ok"] is False and body == b""
        assert needle in reply["error"]
        assert c.info()["ok"] is True  # connection still usable


def test_broken_framing_gets_an_error_then_the_connection_closes(fake_worker):
    with fake_worker.client() as c:
        c.sock.sendall(struct.pack("<I", server.MAX_HEADER_BYTES + 1))
        reply, _ = c.recv_raw()
        assert reply["ok"] is False and "protocol error" in reply["error"]
        assert c.sock.recv(1) == b""
    with fake_worker.client() as c:
        raw = b"not json"
        c.sock.sendall(struct.pack("<I", len(raw)) + raw)
        reply, _ = c.recv_raw()
        assert reply["ok"] is False and "JSON" in reply["error"]
    with fake_worker.client() as c:  # worker is still serving
        assert c.info()["ok"] is True


def test_socket_is_private(fake_worker):
    mode = stat.S_IMODE(os.stat(fake_worker.socket_path).st_mode)
    assert mode == 0o600


def test_idle_shutdown_removes_socket(start_worker):
    worker = start_worker("--fake", "--idle-seconds", "1")
    assert worker.socket_path.exists()
    with worker.client() as c:
        assert c.info()["idle_seconds"] == 1
    assert wait_exit(worker.proc, 10) == 0
    assert not worker.socket_path.exists()
    assert not worker.socket_path.with_name(worker.socket_path.name + ".lock").exists()
    events = [json.loads(line) for line in worker.proc.stdout.read().splitlines()]
    assert events[0]["event"] == "ready"
    assert events[-1]["event"] == "exit" and "idle" in events[-1]["reason"]


def test_requests_postpone_idle_shutdown(start_worker):
    worker = start_worker("--fake", "--idle-seconds", "1.5")
    with worker.client() as c:
        for _ in range(4):
            time.sleep(0.6)
            assert c.info()["ok"] is True
    assert worker.proc.poll() is None  # 2.4 s after start, still alive because of activity
    assert wait_exit(worker.proc, 10) == 0


def test_shutdown_op_removes_socket(start_worker):
    worker = start_worker("--fake", "--idle-seconds", "0")
    with worker.client() as c:
        reply = c.shutdown()
    assert reply["ok"] is True and reply["count"] == 0
    assert wait_exit(worker.proc, 10) == 0
    assert not worker.socket_path.exists()


def test_sigterm_removes_socket(start_worker):
    worker = start_worker("--fake", "--idle-seconds", "0")
    worker.proc.send_signal(signal.SIGTERM)
    assert wait_exit(worker.proc, 10) == 0
    assert not worker.socket_path.exists()


def test_second_worker_on_same_socket_refuses(start_worker):
    first = start_worker("--fake", "--idle-seconds", "0")
    second = subprocess.run(
        [sys.executable, "-m", "sl_worker.server", "--fake", "--socket", str(first.socket_path)],
        cwd=WORKER_DIR, capture_output=True, text=True, timeout=30)
    assert second.returncode == server.EXIT_ALREADY_RUNNING
    assert "already owns" in second.stderr
    with first.client() as c:  # the first one is untouched, and so is its socket
        assert c.info()["ok"] is True


def test_stale_socket_file_is_replaced(start_worker, sock_dir):
    stale = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    stale.bind(str(sock_dir / "w.sock"))
    stale.close()
    worker = start_worker("--fake", "--idle-seconds", "0")
    with worker.client() as c:
        assert c.info()["ok"] is True


def test_regular_file_at_socket_path_is_refused(sock_dir):
    reg = sock_dir / "not-a-socket.txt"
    reg.write_bytes(b"keep-me")
    proc = subprocess.run(
        [sys.executable, "-m", "sl_worker.server", "--fake", "--socket", str(reg)],
        cwd=WORKER_DIR,
        capture_output=True,
        text=True,
    )
    assert proc.returncode != 0
    assert "non-socket" in proc.stderr
    assert reg.read_bytes() == b"keep-me"


def test_all_caps_text_rule():
    assert server.prepare_text("LOUD WATER SPLASH") == "loud water splash"
    assert server.prepare_text("WATER SPLASH") == "WATER SPLASH"
    assert server.prepare_text(" Water splashes. ") == "Water splashes."


# ------------------------------------------------------------------------------------
# Real model
# ------------------------------------------------------------------------------------
@pytest.mark.model
def test_real_info_reports_pinned_checkpoint(real_worker):
    with real_worker.client() as c:
        info = c.info()
    assert info["model"] == server.MODEL_ID
    assert info["revision"] == server.MODEL_REVISION
    assert info["checkpoint_sha256"] == server.WEIGHTS_SHA256
    assert info["dim"] == 512 and info["sample_rate"] == 32000 and info["max_seconds"] == 30
    assert info["device"] in ("mps", "cpu")


@pytest.mark.model
def test_real_same_audio_twice_cosine(real_worker):
    clips = [noise(3.0, 7), sine(1.5, 880.0), noise(10.0, 8, amp=0.05)]
    with real_worker.client() as c:
        first, reply = c.embed_audio(clips, RATE)
        second, _ = c.embed_audio(clips, RATE)
        alone = np.concatenate([c.embed_audio([clip], RATE)[0] for clip in clips])
    assert reply["count"] == 3 and first.shape == (3, 512)
    np.testing.assert_allclose(np.linalg.norm(first, axis=1), 1.0, atol=1e-4)
    for a, b in zip(first, second):
        assert cosine(a, b) > 0.999
    # padding inside a mixed-length batch must not change a clip's vector
    for a, b in zip(first, alone):
        assert cosine(a, b) > 0.999
    assert cosine(first[0], first[1]) < 0.99  # different sounds are different vectors


@pytest.mark.model
def test_real_text_round_trip(real_worker):
    texts = ["Water splashes.", "Bubbles rise underwater.", "Water splashes."]
    with real_worker.client() as c:
        vectors, reply = c.embed_text(texts)
    assert reply["count"] == 3 and reply["payload_bytes"] == 3 * 512 * 4
    np.testing.assert_allclose(np.linalg.norm(vectors, axis=1), 1.0, atol=1e-4)
    assert cosine(vectors[0], vectors[2]) > 0.9999
    assert cosine(vectors[0], vectors[1]) < 0.99


@pytest.mark.model
def test_real_text_and_audio_share_one_space(real_worker):
    """Both towers come from the same checkpoint: text must rank the matching synthetic sound first."""
    with real_worker.client() as c:
        audio, _ = c.embed_audio([sine(3.0, 440.0), noise(3.0, 3)], RATE)
        text, _ = c.embed_text(["A steady pure sine tone beep.", "Loud white noise static hiss."])
    scores = text @ audio.T  # rows: text, cols: [sine, noise]
    assert scores[0, 0] > scores[0, 1], scores
    assert scores[1, 1] > scores[1, 0], scores


@pytest.mark.model
def test_real_wrong_sample_rate(real_worker):
    clip = noise(1.0)
    with real_worker.client() as c:
        with pytest.raises(WorkerError, match="sample_rate must be 32000"):
            c.embed_audio([clip], 48000)
        vectors, _ = c.embed_audio([clip], RATE)
    assert vectors.shape == (1, 512)


@pytest.mark.model
def test_real_short_and_max_length_clips(real_worker):
    with real_worker.client() as c:
        vectors, _ = c.embed_audio([noise(0.005, 1), noise(30.0, 2)], RATE)  # 160 frames and exactly 30 s
        assert vectors.shape == (2, 512) and np.all(np.isfinite(vectors))
        with pytest.raises(WorkerError, match="exceeds"):
            c.embed_audio([np.zeros(server.MAX_FRAMES + 1, dtype=np.float32)], RATE)
