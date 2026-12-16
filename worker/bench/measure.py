"""Measure the embedding worker on this machine with real library audio.

Reads WAVs from a library folder (read-only: every file is decoded by ffmpeg to a pipe,
nothing is written next to the sources), starts the worker through ``run-worker.sh`` for
each device, and writes one JSON result file.

    ./run-bench.sh --library "/path/to/sound-libraries/example-water" \
        --out /tmp/sound-library-bench/worker-bench.json
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from importlib import metadata
from pathlib import Path

import numpy as np
import soundfile as sf

WORKER_DIR = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(WORKER_DIR))

from sl_worker.client import WorkerClient, wait_for_socket  # noqa: E402

RATE = 32000

PROMPTS = [
    "A big water splash.", "Bubbles rising underwater.", "Acid sizzling and hissing.",
    "Thick wet mud squelching.", "A wave crashes on rocks.", "Water drips slowly.",
    "A fast whoosh passes by.", "A deep underwater rumble.", "Something heavy plunges into water.",
    "A magical water spell is cast.", "Water pours into a glass.", "A stream flows gently.",
    "Rain falls on a tin roof.", "A submarine passes underwater.", "Boiling liquid bubbles.",
    "A wet slimy splat.", "An explosion under water.", "A ship creaks and sinks.",
    "Steam hisses from a pipe.", "A whirlpool swirls.", "A swimmer dives in.",
    "Small waves lap at the shore.", "A bucket of water is thrown.", "Liquid gurgles down a drain.",
    "A watery impact with a low boom.", "Fizzing bubbles pop.", "A short wet swish.",
    "A granular shimmering texture.", "A dark low drone.", "A creature moves through water.",
    "Mud bubbles in a hot pool.", "Lava bubbles slowly.", "A bright sparkling whoosh.",
    "A heavy object surfaces from water.", "Water sprays under pressure.", "A projectile flies past quickly.",
    "A long rising swell.", "A sharp splash followed by drips.", "Underwater bullets streak past.",
    "A gurgling corrosive liquid.", "A slow underwater movement.", "A tentacle slaps the water.",
    "Water rushes through a tunnel.", "Ice cracks on a lake.", "A fountain trickles.",
    "A kettle boils.", "A wet cloth is wrung out.", "A waterfall roars.",
    "A drop falls into a still pond.", "A boat engine idles.",
]

# Generic case-insensitive filename tokens used to group library recordings for retrieval checks.
RETRIEVAL_GROUPS = {
    "splash": ["splash", "plunge"],
    "underwater_bubbles": ["bubble", "underwater"],
    "sizzle": ["sizzle", "fizz", "hiss"],
    "mud": ["mud", "squelch", "sludge"],
}
RETRIEVAL_QUERIES = {
    "A big water splash.": "splash",
    "water splash": "splash",
    "Bubbles rising underwater.": "underwater_bubbles",
    "underwater bubbles": "underwater_bubbles",
    "Liquid sizzling and hissing.": "sizzle",
    "Thick wet mud squelching and bubbling.": "mud",
}


def list_wavs(library: Path) -> list[Path]:
    return sorted(p for p in library.rglob("*.wav") if not p.name.startswith("._"))


def decode(path: Path, start: float = 0.0, seconds: float | None = None) -> np.ndarray:
    """Decode to mono 32 kHz float32 through an ffmpeg pipe. The source is opened read-only."""
    cmd = ["ffmpeg", "-nostdin", "-v", "error"]
    if start:
        cmd += ["-ss", f"{start:.3f}"]
    if seconds is not None:
        cmd += ["-t", f"{seconds:.3f}"]
    cmd += ["-i", str(path), "-map", "0:a:0", "-ac", "1", "-ar", str(RATE), "-f", "f32le", "-"]
    raw = subprocess.run(cmd, check=True, capture_output=True).stdout
    return np.frombuffer(raw, dtype="<f4").copy()


def pct(values: list[float], q: float) -> float:
    return float(np.percentile(np.asarray(values), q))


class Worker:
    """Start the worker through run-worker.sh under /usr/bin/time -l and time the cold start."""

    def __init__(self, device: str, batch_clips: int | None = None, extra: list[str] | None = None) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="slb-", dir="/tmp"))
        self.socket = self.tmp / "w.sock"
        base_cmd = [str(WORKER_DIR / "run-worker.sh"), "--socket", str(self.socket),
                    "--idle-seconds", "0", "--device", device]
        cmd = (["/usr/bin/time", "-l"] + base_cmd) if (sys.platform == "darwin" and Path("/usr/bin/time").exists()) else base_cmd
        if batch_clips:
            cmd += ["--batch-clips", str(batch_clips)]
        cmd += extra or []
        self.stderr_path = self.tmp / "stderr.log"
        self._stderr = open(self.stderr_path, "w")
        t0 = time.perf_counter()
        self.proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=self._stderr, text=True)
        self.client: WorkerClient = wait_for_socket(self.socket, 900.0, self.proc)
        self.info = self.client.info()
        self.cold_start_s = time.perf_counter() - t0
        self.ready = json.loads(self.proc.stdout.readline())

    def stop(self) -> dict:
        final_info = self.client.info()
        self.client.shutdown()
        self.client.close()
        self.proc.wait(timeout=60)
        self._stderr.close()
        text = self.stderr_path.read_text()
        out = {"exit_code": self.proc.returncode, "info_stats": final_info["stats"]}
        m = re.search(r"(\d+)\s+maximum resident set size", text)
        if m:
            out["time_max_rss_bytes"] = int(m.group(1))
        m = re.search(r"(\d+)\s+peak memory footprint", text)
        if m:
            out["time_peak_footprint_bytes"] = int(m.group(1))
        out["socket_removed"] = not self.socket.exists()
        shutil.rmtree(self.tmp, ignore_errors=True)
        return out


def pick_ten_second_clips(wavs: list[Path], count: int) -> tuple[list[np.ndarray], list[dict]]:
    """10 s windows with a 5 s hop from the longest files, round-robin across files."""
    long_files = []
    for path in wavs:
        info = sf.info(str(path))
        if info.duration >= 10.0:
            long_files.append((path, info.duration))
    long_files.sort(key=lambda x: -x[1])
    windows: list[tuple[Path, float]] = []
    offset = 0.0
    while len(windows) < count and long_files:
        added = False
        for path, duration in long_files:
            if offset + 10.0 <= duration:
                windows.append((path, offset))
                added = True
                if len(windows) == count:
                    break
        if not added:
            break
        offset += 5.0
    clips, meta = [], []
    for path, start in windows:
        clip = decode(path, start, 10.0)[: 10 * RATE]
        if len(clip) < 10 * RATE:
            continue
        clips.append(clip)
        meta.append({"file": path.name, "start_s": start})
    return clips, meta


def pick_retrieval_files(wavs: list[Path], per_group: int = 10) -> list[tuple[Path, str]]:
    picked: list[tuple[Path, str]] = []
    seen: set[str] = set()
    for group, fragments in RETRIEVAL_GROUPS.items():
        candidates = [p for p in wavs if any(f in p.name.lower() for f in fragments) and p.name not in seen]
        unique: list[Path] = []
        for p in candidates:
            if p.name not in {u.name for u in unique}:
                unique.append(p)
        # spread across the name fragments
        chosen: list[Path] = []
        buckets = [[p for p in unique if f in p.name.lower()] for f in fragments]
        while len(chosen) < per_group and any(buckets):
            for bucket in buckets:
                if bucket and len(chosen) < per_group:
                    chosen.append(bucket.pop(0))
        for p in chosen:
            seen.add(p.name)
            picked.append((p, group))
    return picked


def time_audio(client: WorkerClient, clips: list[np.ndarray], request_size: int, passes: int = 3) -> dict:
    """One uncounted warm-up pass, then timed passes over all clips."""
    runs = []
    for i in range(passes + 1):
        t0 = time.perf_counter()
        for j in range(0, len(clips), request_size):
            client.embed_audio(clips[j:j + request_size], RATE)
        if i:
            runs.append(time.perf_counter() - t0)
    best, median = min(runs), statistics.median(runs)
    return {"clips": len(clips), "request_size": request_size, "seconds_per_pass": [round(r, 3) for r in runs],
            "clips_per_second_best": round(len(clips) / best, 2),
            "clips_per_second_median": round(len(clips) / median, 2),
            "clips_per_second_worst": round(len(clips) / max(runs), 2),
            "realtime_factor_median": round(len(clips) * 10.0 / median, 1)}


def run_device(device: str, clips10: list[np.ndarray], retrieval_audio: list[np.ndarray], queries: list[str],
               batch_sizes: list[int], cold_starts: int, passes: int) -> tuple[dict, dict]:
    result: dict = {"requested_device": device, "load_average_start": [round(x, 2) for x in os.getloadavg()],
                    "cold_start_seconds": [], "batch_sweep": []}
    vectors: dict = {}

    # cold starts (process spawn -> first info reply), default settings
    for i in range(cold_starts):
        worker = Worker(device)
        result["cold_start_seconds"].append(round(worker.cold_start_s, 3))
        result.setdefault("ready_load_seconds", []).append(worker.ready["load_seconds"])
        result.setdefault("rss_peak_at_ready_bytes", []).append(worker.ready["stats"]["rss_peak_bytes"])
        result["device"] = worker.info["device"]
        if i < cold_starts - 1:
            worker.stop()
    result["info"] = {k: worker.info[k] for k in ("model", "revision", "checkpoint_sha256", "dim", "device",
                                                   "sample_rate", "max_seconds", "protocol")}
    client = worker.client

    # first request after load, then warm text latency
    t0 = time.perf_counter()
    client.embed_text(["Water splashes."])
    result["first_text_ms"] = round((time.perf_counter() - t0) * 1000, 2)
    for prompt in PROMPTS[:5]:
        client.embed_text([prompt])
    lat = []
    for prompt in PROMPTS:
        t0 = time.perf_counter()
        client.embed_text([prompt])
        lat.append((time.perf_counter() - t0) * 1000)
    result["text_warm_ms"] = {"n": len(lat), "p50": round(pct(lat, 50), 2), "p95": round(pct(lat, 95), 2),
                              "mean": round(statistics.fmean(lat), 2), "max": round(max(lat), 2)}
    t0 = time.perf_counter()
    client.embed_text(PROMPTS)
    result["text_batch_of_50_ms"] = round((time.perf_counter() - t0) * 1000, 2)

    # audio: first request, then throughput with the default batch budget
    t0 = time.perf_counter()
    client.embed_audio(clips10[:1], RATE)
    result["first_audio_10s_ms"] = round((time.perf_counter() - t0) * 1000, 2)
    single = []
    for clip in clips10[:10]:
        t0 = time.perf_counter()
        client.embed_audio([clip], RATE)
        single.append((time.perf_counter() - t0) * 1000)
    result["audio_single_10s_ms"] = {"n": len(single), "p50": round(pct(single, 50), 2),
                                      "p95": round(pct(single, 95), 2)}
    result["audio_default"] = {"batch_clips": worker.info["stats"]["batch_clips"],
                               **time_audio(client, clips10, request_size=len(clips10), passes=passes)}

    # vectors for the cross-device comparison and the retrieval check
    vectors["clips10"], _ = client.embed_audio(clips10, RATE)
    again, _ = client.embed_audio(clips10, RATE)
    result["repeat_cosine_min"] = float(np.min(np.sum(vectors["clips10"] * again, axis=1)))
    t0 = time.perf_counter()
    vectors["retrieval"], _ = client.embed_audio(retrieval_audio, RATE)
    result["retrieval_files_seconds"] = round(time.perf_counter() - t0, 3)
    vectors["queries"], _ = client.embed_text(queries)
    vectors["prompts"], _ = client.embed_text(PROMPTS)
    result["default_run_exit"] = worker.stop()

    # batch budget sweep, one fresh worker per setting
    for batch in batch_sizes:
        worker = Worker(device, batch_clips=batch)
        entry = {"batch_clips": batch, **time_audio(worker.client, clips10, request_size=len(clips10), passes=passes)}
        entry.update(worker.stop())
        result["batch_sweep"].append(entry)
        print(f"  {device} batch_clips={batch}: {entry['clips_per_second_median']} clips/s (median)", flush=True)
    result["load_average_end"] = [round(x, 2) for x in os.getloadavg()]
    return result, vectors


def rank_agreement(a_audio: np.ndarray, a_text: np.ndarray, b_audio: np.ndarray, b_text: np.ndarray, k: int = 10) -> dict:
    sa, sb = a_text @ a_audio.T, b_text @ b_audio.T
    overlaps, spearman, top1_same = [], [], 0
    for qa, qb in zip(sa, sb):
        ra, rb = np.argsort(-qa), np.argsort(-qb)
        overlaps.append(len(set(ra[:k]) & set(rb[:k])) / k)
        top1_same += int(ra[0] == rb[0])
        rank_a, rank_b = np.argsort(ra), np.argsort(rb)
        spearman.append(float(np.corrcoef(rank_a, rank_b)[0, 1]))
    return {"queries": int(len(sa)), "items": int(sa.shape[1]), f"top{k}_overlap_mean": round(float(np.mean(overlaps)), 4),
            f"top{k}_overlap_min": round(float(np.min(overlaps)), 4), "top1_same": top1_same,
            "spearman_mean": round(float(np.mean(spearman)), 6), "spearman_min": round(float(np.min(spearman)), 6),
            "max_abs_score_diff": round(float(np.max(np.abs(sa - sb))), 6)}


def retrieval_report(audio: np.ndarray, text: np.ndarray, files: list[tuple[Path, str]], queries: dict[str, str]) -> list[dict]:
    """Rank the files for each query by cosine and compare with the group named in the file name."""
    if len(files) == 0 or audio.size == 0:
        return []
    scores = text @ audio.T
    groups = [g for _, g in files]
    out = []
    for qi, (query, want) in enumerate(queries.items()):
        size = groups.count(want)
        if size == 0:
            continue
        order = np.argsort(-scores[qi])
        hits = [groups[i] == want for i in order]
        in_ranks = [r + 1 for r, h in enumerate(hits) if h]
        other_scores = [s for s, g in zip(scores[qi], groups) if g != want]
        out.append({
            "query": query,
            "expected_group": want,
            "group_size": size,
            "files": len(files),
            "precision_at_5": round(sum(hits[:5]) / min(5, len(hits)), 2),
            "precision_at_10": round(sum(hits[:10]) / min(10, len(hits)), 2),
            "mean_rank_of_expected": round(float(np.mean(in_ranks)), 1),
            "ideal_mean_rank": (size + 1) / 2,
            "chance_mean_rank": (len(files) + 1) / 2,
            "mean_score_expected_group": round(float(np.mean([s for s, g in zip(scores[qi], groups) if g == want])), 4),
            "mean_score_other_groups": round(float(np.mean(other_scores)), 4) if other_scores else None,
            "top10": [{"file": files[i][0].name, "group": groups[i], "score": round(float(scores[qi, i]), 4)}
                      for i in order[:10]],
        })
    return out


def _machine_info() -> dict:
    if sys.platform == "darwin":
        def _sysctl(key: str) -> str:
            r = subprocess.run(["sysctl", "-n", key], capture_output=True, text=True)
            return r.stdout.strip() if r.returncode == 0 else ""
        mem_s = _sysctl("hw.memsize")
        return {
            "platform": "darwin",
            "model": _sysctl("hw.model"),
            "cpu": _sysctl("machdep.cpu.brand_string"),
            "ram_bytes": int(mem_s) if mem_s.isdigit() else None,
            "macos": platform.mac_ver()[0],
        }
    return {
        "platform": sys.platform,
        "machine": platform.machine(),
        "processor": platform.processor(),
        "release": platform.release(),
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--library", required=True, type=Path)
    ap.add_argument("--out", required=True, type=Path)
    ap.add_argument("--clips", type=int, default=64, help="number of 10 s clips for throughput")
    ap.add_argument("--devices", default="mps,cpu" if sys.platform == "darwin" else "cpu")
    ap.add_argument("--batch-sizes", default="1,4,8,16,32")
    ap.add_argument("--cold-starts", type=int, default=3)
    ap.add_argument("--passes", type=int, default=3, help="timed passes per throughput figure (after one warm-up)")
    args = ap.parse_args()

    wavs = list_wavs(args.library)
    print(f"{len(wavs)} wav files in {args.library}", flush=True)

    t0 = time.perf_counter()
    clips10, clip_meta = pick_ten_second_clips(wavs, args.clips)
    decode_10s_s = time.perf_counter() - t0
    print(f"{len(clips10)} ten-second clips decoded in {decode_10s_s:.1f} s", flush=True)
    if not clips10:
        print("No WAV files >= 10 s found in library; cannot run 10 s throughput benchmark.", file=sys.stderr)
        return 2

    files = pick_retrieval_files(wavs)
    t0 = time.perf_counter()
    retrieval_audio = [decode(p, 0.0, 30.0)[: 30 * RATE] for p, _ in files]
    decode_files_s = time.perf_counter() - t0
    queries = list(RETRIEVAL_QUERIES)

    results: dict = {
        "date": time.strftime("%Y-%m-%d %H:%M:%S %Z"),
        "machine": _machine_info(),
        "packages": {name: metadata.version(name) for name in ("torch", "open_clip_torch", "timm", "numpy")},
        "python": platform.python_version(),
        "library": str(args.library),
        "wav_files": len(wavs),
        "throughput_clips": {"count": len(clips10), "seconds_each": 10, "sources": sorted({m["file"] for m in clip_meta}),
                             "ffmpeg_decode_seconds_total": round(decode_10s_s, 2)},
        "retrieval_files": [{"file": p.name, "group": g, "seconds": round(len(a) / RATE, 2)}
                            for (p, g), a in zip(files, retrieval_audio)],
        "retrieval_decode_seconds_total": round(decode_files_s, 2),
        "devices": {},
    }

    vectors: dict[str, dict] = {}
    for device in args.devices.split(","):
        print(f"== {device}", flush=True)
        results["devices"][device], vectors[device] = run_device(
            device, clips10, retrieval_audio, queries, [int(b) for b in args.batch_sizes.split(",") if b], args.cold_starts, args.passes)
        results["devices"][device]["retrieval"] = retrieval_report(
            vectors[device]["retrieval"], vectors[device]["queries"], files, RETRIEVAL_QUERIES)
        args.out.parent.mkdir(parents=True, exist_ok=True)
        args.out.write_text(json.dumps(results, indent=2))

    if {"mps", "cpu"} <= set(vectors) and results["devices"]["mps"]["device"] == "mps":
        m, c = vectors["mps"], vectors["cpu"]
        all_audio_m = np.concatenate([m["clips10"], m["retrieval"]])
        all_audio_c = np.concatenate([c["clips10"], c["retrieval"]])
        all_text_m = np.concatenate([m["queries"], m["prompts"]])
        all_text_c = np.concatenate([c["queries"], c["prompts"]])
        audio_cos = np.sum(all_audio_m * all_audio_c, axis=1)
        text_cos = np.sum(all_text_m * all_text_c, axis=1)
        results["cpu_vs_mps"] = {
            "audio_items": int(len(audio_cos)), "audio_cosine_min": float(audio_cos.min()),
            "audio_cosine_mean": float(audio_cos.mean()),
            "text_items": int(len(text_cos)), "text_cosine_min": float(text_cos.min()),
            "text_cosine_mean": float(text_cos.mean()),
            "ranking": rank_agreement(all_audio_m, all_text_m, all_audio_c, all_text_c),
            # mixed use: MPS text query against CPU audio vectors, as happens after a fallback
            "ranking_mps_text_on_cpu_audio": rank_agreement(all_audio_c, all_text_m, all_audio_c, all_text_c),
        }
    args.out.write_text(json.dumps(results, indent=2))
    print(f"wrote {args.out}", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
