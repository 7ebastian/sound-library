"""Reference client for the worker protocol (used by the tests and the bench script).

The production client is the Rust CLI; this file is the smallest correct implementation
of ``PROTOCOL.md`` and can be read as an executable specification.
"""

from __future__ import annotations

import json
import socket
import struct
import time
from pathlib import Path
from typing import Any

import numpy as np


class WorkerError(RuntimeError):
    """The worker answered ``{"ok": false, "error": ...}``."""


def _recv_exact(sock: socket.socket, n: int) -> bytes:
    chunks = bytearray()
    while len(chunks) < n:
        part = sock.recv(min(n - len(chunks), 1 << 20))
        if not part:
            raise ConnectionError(f"worker closed the connection ({len(chunks)}/{n} bytes)")
        chunks += part
    return bytes(chunks)


class WorkerClient:
    def __init__(self, socket_path: str | Path, timeout: float | None = 600.0) -> None:
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(timeout)
        self.sock.connect(str(socket_path))

    def close(self) -> None:
        self.sock.close()

    def __enter__(self) -> "WorkerClient":
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    # -- raw ---------------------------------------------------------------------------
    def send_raw(self, header: dict[str, Any], payload: bytes = b"") -> None:
        raw = json.dumps(header).encode("utf-8")
        self.sock.sendall(struct.pack("<I", len(raw)) + raw + payload)

    def recv_raw(self) -> tuple[dict[str, Any], bytes]:
        (header_len,) = struct.unpack("<I", _recv_exact(self.sock, 4))
        header = json.loads(_recv_exact(self.sock, header_len).decode("utf-8"))
        payload = _recv_exact(self.sock, header.get("payload_bytes", 0))
        return header, payload

    def request(self, header: dict[str, Any], payload: bytes = b"") -> tuple[dict[str, Any], bytes]:
        header = dict(header)
        if payload:
            header["payload_bytes"] = len(payload)
        self.send_raw(header, payload)
        return self.recv_raw()

    # -- typed -------------------------------------------------------------------------
    def _vectors(self, header: dict[str, Any], payload: bytes = b"") -> tuple[np.ndarray, dict[str, Any]]:
        reply, body = self.request(header, payload)
        if not reply.get("ok"):
            raise WorkerError(reply.get("error", "unknown worker error"))
        vectors = np.frombuffer(body, dtype="<f4").reshape(reply["count"], reply["dim"])
        return vectors, reply

    def info(self) -> dict[str, Any]:
        reply, _ = self.request({"op": "info"})
        if not reply.get("ok"):
            raise WorkerError(reply.get("error", "unknown worker error"))
        return reply

    def embed_text(self, texts: list[str]) -> tuple[np.ndarray, dict[str, Any]]:
        return self._vectors({"op": "embed_text", "texts": texts})

    def embed_audio(self, clips: list[np.ndarray], sample_rate: int) -> tuple[np.ndarray, dict[str, Any]]:
        payload = b"".join(np.ascontiguousarray(c, dtype="<f4").tobytes() for c in clips)
        header = {"op": "embed_audio", "sample_rate": sample_rate, "lengths": [int(len(c)) for c in clips]}
        return self._vectors(header, payload)

    def shutdown(self) -> dict[str, Any]:
        reply, _ = self.request({"op": "shutdown"})
        return reply


def wait_for_socket(socket_path: str | Path, timeout: float, proc: Any = None) -> WorkerClient:
    """Connect as soon as the worker listens. The socket appears only after the model is loaded."""
    deadline = time.monotonic() + timeout
    last: Exception | None = None
    while time.monotonic() < deadline:
        if proc is not None and proc.poll() is not None:
            raise RuntimeError(f"worker exited with code {proc.returncode} before listening")
        try:
            return WorkerClient(socket_path)
        except OSError as exc:  # not there yet, refused, or a stale non-socket file
            last = exc
            time.sleep(0.02)
    raise TimeoutError(f"worker did not listen on {socket_path} within {timeout} s ({last!r})")
