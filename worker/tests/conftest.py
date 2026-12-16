"""Shared fixtures: start the worker as a real subprocess on a short temp socket path."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

import pytest

from sl_worker.client import WorkerClient, wait_for_socket

WORKER_DIR = Path(__file__).resolve().parents[1]


class WorkerProc:
    def __init__(self, args: list[str], socket_path: Path, startup_timeout: float) -> None:
        self.socket_path = socket_path
        self.proc = subprocess.Popen(
            [sys.executable, "-m", "sl_worker.server", "--socket", str(socket_path), *args],
            cwd=WORKER_DIR,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            wait_for_socket(socket_path, startup_timeout, self.proc).close()
        except Exception:
            self.kill()
            raise RuntimeError(f"worker failed to start:\n{self.stderr_text()}") from None

    def client(self) -> WorkerClient:
        return WorkerClient(self.socket_path, timeout=300.0)

    def stderr_text(self) -> str:
        if self.proc.poll() is None:
            return "(still running)"
        return self.proc.stderr.read() if self.proc.stderr else ""

    def kill(self) -> None:
        if self.proc.poll() is None:
            self.proc.kill()
        self.proc.wait(timeout=10)
        for stream in (self.proc.stdout, self.proc.stderr):
            if stream:
                stream.close()


@pytest.fixture
def sock_dir():
    # AF_UNIX paths are limited to 103 bytes on macOS; pytest's tmp_path is too deep.
    path = Path(tempfile.mkdtemp(prefix="slw-", dir="/tmp"))
    yield path
    shutil.rmtree(path, ignore_errors=True)


@pytest.fixture
def start_worker(sock_dir):
    started: list[WorkerProc] = []

    def _start(*args: str, name: str = "w.sock", startup_timeout: float = 20.0) -> WorkerProc:
        worker = WorkerProc(list(args), sock_dir / name, startup_timeout)
        started.append(worker)
        return worker

    yield _start
    for worker in started:
        worker.kill()


@pytest.fixture
def fake_worker(start_worker):
    return start_worker("--fake", "--idle-seconds", "0")


@pytest.fixture(scope="session")
def real_worker():
    """One warm real-model worker for the whole session (model tests only)."""
    if not (os.environ.get("SL_MODEL_DIR") or os.environ.get("HF_HOME")):
        pytest.fail("real-model tests need HF_HOME or SL_MODEL_DIR; run through ./run-tests.sh")
    path = Path(tempfile.mkdtemp(prefix="slw-", dir="/tmp"))
    args = ["--idle-seconds", "0", "--device", os.environ.get("SL_TEST_DEVICE", "auto")]
    worker = WorkerProc(args, path / "real.sock", startup_timeout=600.0)
    yield worker
    worker.kill()
    shutil.rmtree(path, ignore_errors=True)
