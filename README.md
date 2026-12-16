# sound-library

Local-first semantic sound library engine, acoustic analyzer, A/B review server, deterministic mix renderer, and agent skills for sound design.

Built in Rust (`9` crates) with a local Python **LAION CLAP2-Small** (`laion/clap2-small-audioxl-s1B`) embedding worker and two reusable agent skills (`sound-library` and `sound-design`) that include an offline interactive **Acoustic Map** HTML template and an object-locked real-time **Sound Breakdown** video renderer.

All audio indexing, DSP analysis, vector search, mixing, and export run locally on your machine. Source libraries stay strictly read-only.

---

## Architecture

```text
sound-library/
├── Cargo.toml                 # Rust workspace (9 crates)
├── crates/
│   ├── sl-core/               # Config, volume mount guards, read-only boundary checks, JSON envelopes
│   ├── sl-dsp/                # WAV decode, onset/region slicing, LUFS/dBTP, loop seam & bed stationarity
│   ├── sl-catalog/            # SQLite catalog, BWF/iXML/UCS RIFF parsing, spreadsheet ingest, FTS5, prune
│   ├── sl-vector/             # Local f16 vector shards + usearch HNSW index + Unix socket client
│   ├── sl-query/              # Hybrid lexical + DSP + CLAP2 semantic search & similarity ranking
│   ├── sl-ledger/             # Durable SQLite ledger for A/B comparisons, choices, and recipe history
│   ├── sl-review/             # Localhost HTTP A/B/C listening comparison server (WAV/M4A/WebM/OGG)
│   ├── sl-mix/                # Immutable deterministic mix recipes, post-splice/post-gain QA, export & validation
│   └── sl-cli/                # `sound-library` CLI entrypoint (JSON-first output)
├── worker/                    # Warm local CLAP2-Small (`laion/clap2-small-audioxl-s1B`) Unix socket worker
└── skills/
    ├── sound-library/         # Agent skill for indexing, searching, auditioning, comparing, mixing & exporting
    └── sound-design/          # Agent skill for spotting, non-literal substitution, spatial blocking, sonic grading,
                               # interactive Acoustic Map HTML template, and real-time Sound Breakdown renderer
```

---

## Requirements

- **Rust** toolchain (`1.89+`, `cargo`) plus a **C/C++ compiler** (required to compile `usearch` and bundled SQLite)
- **FFmpeg** (`ffmpeg` and `ffprobe` on `PATH`, with `aac` / `libopus` / `libx264` support as needed for compressed exports and video breakdowns)
- **Python 3.13** and **[uv](https://docs.astral.sh/uv/)** for the local CLAP2-Small embedding worker (optional if you only use lexical + DSP search)
- **Platforms:** tested on macOS Apple Silicon (MPS + CPU; macOS 14+ for locked PyTorch wheels). Linux CPU inference is supported (`--device cpu`); CUDA inference is currently unimplemented in the worker.
- **Audio input formats:** the catalog scanner indexes uncompressed **WAV / WAVE** files (other formats in a library folder are counted as unsupported during `scan`).

---

## Quick Start

Run the commands below from the repository root (`REPO_ROOT=$(pwd)`).

### 1. Build and install the Rust CLI

```bash
REPO_ROOT="$(pwd)"
cargo build --release -p sl-cli
mkdir -p ~/.local/bin
cp target/release/sound-library ~/.local/bin/sound-library
```

Ensure `~/.local/bin` is on your `PATH`.

### 2. Set up the local CLAP2-Small embedding worker

```bash
(cd "$REPO_ROOT/worker" && ./sync-env.sh)
(cd "$REPO_ROOT/worker" && SL_WORKER_ONLINE=1 ./run-worker.sh --download-only)
```

The first `--download-only` run fetches the pinned `laion/clap2-small-audioxl-s1B` checkpoint (~416 MB, verified by SHA-256) into your local cache directory (or `$SL_CACHE_ROOT` if you keep large caches on an external drive). Every subsequent run enforces `HF_HUB_OFFLINE=1` automatically.

### 3. Configure your libraries and worker launcher

```bash
mkdir -p ~/.config/sound-library
cp "$REPO_ROOT/config.example.toml" ~/.config/sound-library/config.toml
```

Edit `~/.config/sound-library/config.toml` to set:
- `data_root` — rebuildable cache/index directory
- `ledger_path` — durable SQLite ledger file
- `worker_program` — absolute path to `"$REPO_ROOT/worker/run-worker.sh"` (required when the `sound-library` binary is installed in `~/.local/bin`, or export `SOUND_LIBRARY_WORKER` in your shell)
- One or more `[[libraries]]` blocks pointing at your local WAV library folders (note the `id` you choose, such as `water`).

### 4. Index and search your audio

Replace `water` with the library `id` from your `config.toml`:

```bash
sound-library status --pretty
sound-library scan water
sound-library analyze
sound-library embed --library water
sound-library query "short hollow metal clank" --max-duration 3 --start-worker --pretty
```

(`embed` starts the worker automatically unless `--no-start` is passed; `query` degrades cleanly to lexical + DSP search unless `--start-worker` is passed or the worker is already warm.)

---

## Installing the Agent Skills

From the repository root, copy or symlink both skills into your agent skills directory (for example `~/.agents/skills/` or `~/.claude/skills/`):

```bash
mkdir -p ~/.agents/skills
cp -R "$REPO_ROOT/skills/sound-library" ~/.agents/skills/sound-library
cp -R "$REPO_ROOT/skills/sound-design" ~/.agents/skills/sound-design
```

### Included in `skills/sound-design/assets/`

- **`acoustic-map-template.html` + `acoustic-map-components.md`** — Self-contained, zero-network offline interactive top-down acoustic blocking map (80/20 default view, collapsible **Acoustic specs** drawer, toggleable **Loudness** heat map, playable sound layers, and route timeline). Swap the `#acoustic-map-data` JSON block to render any game or spatial scene.
- **`sound_breakdown.py` + `sound-breakdown-spec.md`** — Local renderer that turns any finished video or still-image soundscape into an object-locked, real-time annotated breakdown MP4 with an extended bottom spectrum and file-roster deck.
  - Standalone Python dependencies: `numpy` and `pillow` (plus `ffmpeg`/`ffprobe` with `libx264` and `aac` on `PATH`), e.g.:
    ```bash
    uv venv .breakdown-venv && uv pip install --python .breakdown-venv/bin/python numpy pillow
    ```
- **`fonts/`** — Bundled offline SIL OFL 1.1 monospaced fonts (`Geist Mono`, `DM Mono`, `IBM Plex Mono`).

---

## Storage & Security Notes

- **External drives & exFAT:** Keep the Python virtual environment (`UV_PROJECT_ENVIRONMENT`) on your internal filesystem. macOS writes `._*` AppleDouble sidecars on exFAT volumes that can break Python virtual environments. Large caches, catalogs, vector shards, and model weights can live on an external drive by setting `data_root` in `config.toml` and `SL_CACHE_ROOT=/Volumes/YourDrive/Caches/sound-library`.
- **Volume mount safety:** When `data_root` or a library root sits under `/Volumes/<Name>`, both the CLI and `worker/env.sh` verify that the volume is genuinely mounted and refuse to create stub directories on the internal disk.
- **Read-only source libraries:** Write commands (`excerpt`, `export`, `recipe`, `render`, `compare --ledger`) refuse destinations inside any configured `[[libraries]]` root after resolving symlinks.
- **Local review server:** `sound-library compare open` binds exclusively to `127.0.0.1` with Host/Origin checks and CSP headers; note that other local processes on a shared workstation can reach loopback ports.

---

## Running Tests

```bash
# Rust workspace tests
# Note: sl-mix integration tests require FFmpeg plus a Chromium-family browser
# (override browser binary via SOUND_LIBRARY_TEST_BROWSER=/path/to/chrome).
cargo test --workspace

# Worker protocol tests (fast, no model weights required)
(cd worker && ./run-tests.sh -m "not model")

# Full worker tests (loads pinned CLAP2-Small checkpoint)
(cd worker && ./run-tests.sh)
```

---

## Licensing & Third-Party Notices

- **Code & Skills:** [MIT License](LICENSE)
- **LAION CLAP2-Small weights (`laion/clap2-small-audioxl-s1B`):** Downloaded at runtime from Hugging Face; weights are released by LAION under the **Apache 2.0 License**. See the [model card](https://huggingface.co/laion/clap2-small-audioxl-s1B) and [LAION-Audio-XL dataset](https://huggingface.co/datasets/laion/laion-audio-xl) for upstream dataset terms; your own indexed audio recordings retain their respective rights.
- **Bundled Fonts (`skills/sound-design/assets/fonts/` and embedded subset in `acoustic-map-template.html`):** `Geist Mono`, `DM Mono`, and `IBM Plex Mono` are redistributed under the **SIL Open Font License 1.1** — see [OFL.txt](skills/sound-design/assets/fonts/OFL.txt) and [PROVENANCE.md](skills/sound-design/assets/fonts/PROVENANCE.md).
- **Third-Party Crate & Package Notices:** This source repository references dependencies via `Cargo.lock` and `worker/uv.lock`, including `symphonia` (**MPL-2.0**), `usearch` (**Apache-2.0**), and `soundfile` (BSD wrapper around **LGPL** `libsndfile`). If you distribute compiled binaries or bundled environments, review and comply with those upstream licenses.
