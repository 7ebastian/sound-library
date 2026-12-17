<img src="docs/media/soundings.png" width="104" height="104" alt="">

# Soundings

Give your coding agent a photograph, a video or a game scene and ask what it should sound like. Soundings helps it search your own recordings, pick out useful moments and layer them into a scene you can hear and revise. Ask for the waves to feel farther away, or the water at your feet to come closer. You can listen to the whole mix or solo a layer in the browser. Search runs locally and leaves your original files untouched.

The command is `sound-library`. The two agent skills are `$sound-library` for finding recordings and `$sound-design` for composing with them.

## From one photograph to a soundscape

What does a concrete lighthouse sound like from the rocks below?

**[Find the sounds](https://github.com/7ebastian/sound-library/releases/download/v0.1.0/Soundings.Find.the.Sounds.mp4)** · 50 seconds. Watch the agent search for water at your feet, distant breakers and something that could make the tower sound hollow. It saves six recordings and their edit points.

https://github.com/user-attachments/assets/113201e8-1ed7-4593-abac-73087b1ea71c

**[Compose the scene](https://github.com/7ebastian/sound-library/releases/download/v0.1.0/Soundings.Compose.the.Scene.mp4)** · 1 minute 12 seconds. Hear how a bowed cymbal slowed to 40% becomes the voice of the tower. The full mix plays without narration from 0:42.

https://github.com/user-attachments/assets/fbc2a595-4454-47b4-a1de-7f05a082f6b0

Both downloads include optional English captions.

---

## Install with a coding agent

Copy and paste this prompt into Claude Code, Codex, Cursor, or any coding agent to install and configure `sound-library` on your computer:

```text
Clone https://github.com/7ebastian/sound-library into ~/Developer/sound-library and set it up on this machine:

1. Check that Rust (1.89+), a C/C++ compiler, ffmpeg, ffprobe, Python 3.13, and uv are installed. Tell me if any prerequisite is missing.
2. Build the release CLI (`cargo build --release -p sl-cli`) and install the binary at ~/.local/bin/sound-library (ensure ~/.local/bin is on PATH).
3. Set up the local LAION CLAP2-Small embedding worker (`cd worker && ./sync-env.sh`, then `SL_WORKER_ONLINE=1 ./run-worker.sh --download-only`) so semantic search runs offline.
4. Ask me for the folder path where I keep my local WAV sound libraries (and whether I want caches on an external drive), then create ~/.config/sound-library/config.toml from config.example.toml with `worker_program` set to the full path of `worker/run-worker.sh`.
5. Install both agent skills (`sound-library` and `sound-design`) by running `npx skills add 7ebastian/sound-library -g -y` (or copy `skills/sound-library` and `skills/sound-design` into ~/.agents/skills/ and ~/.claude/skills/ if offline).
6. Run `sound-library status --pretty` and verify everything reports healthy before finishing.
```

---

## What it builds

### Real-time sound breakdowns and interactive composition previews

Watch every sound layer light up in sync with the picture, locked to the object making the sound, with real source filenames and live frequency spectra underneath. Export shareable MP4 videos (`sound_breakdown.py`) or open an interactive HTML composition preview (`composition-preview-template.html`) to scrub and solo individual stems in your browser.

[![Halocline real-time sound breakdown](docs/media/halocline-sound-breakdown.jpg)](https://github.com/7ebastian/sound-library/releases/download/v0.1.0/Halocline.Sound.Breakdown.mp4)

*Game capture — **Halocline** (7 layers locked to the foil blade, wake, stone arch, and submerged wall). [Download and watch the 30 s MP4 with audio](https://github.com/7ebastian/sound-library/releases/download/v0.1.0/Halocline.Sound.Breakdown.mp4).*

| Still image to 30 s soundscape | Silent video to synced sound design |
| --- | --- |
| [![Brutalist Lighthouse sound breakdown](docs/media/brutalist-lighthouse-breakdown.jpg)](https://github.com/7ebastian/sound-library/releases/download/v0.1.0/Brutalist.Lighthouse.Sound.Breakdown.mp4) | [![Through the Sea sound breakdown](docs/media/through-the-sea-breakdown.jpg)](https://github.com/7ebastian/sound-library/releases/download/v0.1.0/Through.the.Sea.Sound.Breakdown.mp4) |
| [Watch 30 s MP4 with audio](https://github.com/7ebastian/sound-library/releases/download/v0.1.0/Brutalist.Lighthouse.Sound.Breakdown.mp4) | [Watch 12 s MP4 with audio](https://github.com/7ebastian/sound-library/releases/download/v0.1.0/Through.the.Sea.Sound.Breakdown.mp4) |

### Interactive acoustic blocking maps

Plan how a game world sounds before writing audio code. Copy `skills/sound-design/assets/acoustic-map-template.html`, swap one JSON block, and open a zero-network interactive map with clickable stops, playable sound layers, early-reflection timings, and a switchable loudness heat map.

| Default view (80/20 listener card) | Acoustic specs drawer + Loudness heat map |
| --- | --- |
| ![Halocline interactive acoustic map default view](docs/media/halocline-acoustic-map.jpg) | ![Halocline interactive acoustic map with specs drawer and loudness overlay](docs/media/halocline-acoustic-map-specs.jpg) |

---

## How the system works

`sound-library` connects three local components:

1. **The Rust CLI (`crates/`, 9 crates):** scans your WAV folders without modifying them, reads BWF/iXML/UCS tags and spreadsheets, splits long files into searchable regions, measures loudness (`LUFS`), peak, spectral shape, loop seam continuity, and bed stability, serves a local A/B listening page, and renders deterministic mixes with post-gain QA checks.
2. **The local AI search worker (`worker/`):** runs LAION's **CLAP2-Small** (`laion/clap2-small-audioxl-s1B`) model on your computer over a local Unix socket. It maps both audio regions and plain-English descriptions into the same vector space. You can search by words (`"short hollow metal clank"`) or by an existing sound file. After the first verified weight download (~416 MB), the worker locks offline mode (`HF_HUB_OFFLINE=1`).
3. **The two agent skills (`skills/`):**
   - `skills/sound-library` teaches your coding agent how to index libraries, search, inspect numeric metrics, audition clips, run A/B comparisons, and export validated assets.
   - `skills/sound-design` adds sound-design craft, non-literal substitution, spatial blocking, sonic grading, the offline **Acoustic Map** HTML template, the interactive **Composition Preview** HTML template, and the **Sound Breakdown** video renderer.

---

## Requirements

- **Rust** `1.89+` (`cargo`) and a **C/C++ compiler** (needed to build `usearch` and bundled SQLite)
- **FFmpeg** (`ffmpeg` and `ffprobe` on `PATH`, with `aac`, `libopus`, and `libx264` encoders)
- **Python 3.13** and **[uv](https://docs.astral.sh/uv/)** for the local CLAP2-Small search worker (optional if you only use keyword and acoustic-metric search)
- **Supported platforms:** tested on macOS Apple Silicon (MPS and CPU, macOS 14+ for locked PyTorch wheels). Linux runs on CPU (`--device cpu`); CUDA inference is unimplemented in the worker.
- **Audio input format:** `scan` indexes uncompressed **WAV / WAVE** files. Other formats in a library folder are counted as unsupported.

---

## Manual setup

Run these commands from the repository root (`REPO_ROOT="$(pwd)"`).

### 1. Build and install the CLI

```bash
REPO_ROOT="$(pwd)"
cargo build --release -p sl-cli
mkdir -p ~/.local/bin
cp target/release/sound-library ~/.local/bin/sound-library
```

Confirm `~/.local/bin` is on your `PATH`.

### 2. Set up the local search worker

```bash
(cd "$REPO_ROOT/worker" && ./sync-env.sh)
(cd "$REPO_ROOT/worker" && SL_WORKER_ONLINE=1 ./run-worker.sh --download-only)
```

The first `--download-only` command downloads the pinned `laion/clap2-small-audioxl-s1B` files (~416 MB) and verifies the SHA-256 digest. Later runs use local files only.

### 3. Create your configuration file

```bash
mkdir -p ~/.config/sound-library
cp "$REPO_ROOT/config.example.toml" ~/.config/sound-library/config.toml
```

Edit `~/.config/sound-library/config.toml` and set:
- `data_root`: folder for the rebuildable catalog, vector shards, and preview cache
- `ledger_path`: path to the SQLite file that stores comparisons, choices, and mix history
- `worker_program`: full path to `"$REPO_ROOT/worker/run-worker.sh"` (or export `SOUND_LIBRARY_WORKER` in your shell)
- `[[libraries]]`: one block per read-only WAV folder, each with a short lowercase `id` such as `water`

### 4. Index and search your audio

Replace `water` with the library `id` in your `config.toml`:

```bash
sound-library status --pretty
sound-library scan water
sound-library analyze
sound-library embed --library water
sound-library query "short hollow metal clank" --max-duration 3 --start-worker --pretty
```

`embed` starts the worker automatically unless you pass `--no-start`. `query` falls back cleanly to keyword and metric search unless you pass `--start-worker` or the worker is already running.

### 5. Install the agent skills

The fastest way uses [skills.sh](https://skills.sh) to install both `sound-library` and `sound-design` for your coding agents in one command:

```bash
npx skills add 7ebastian/sound-library
```

To install globally without interactive prompts:

```bash
npx skills add 7ebastian/sound-library -g -y
```

To install offline from your local clone:

```bash
mkdir -p ~/.agents/skills
cp -R "$REPO_ROOT/skills/sound-library" ~/.agents/skills/sound-library
cp -R "$REPO_ROOT/skills/sound-design" ~/.agents/skills/sound-design
```

To run the standalone MP4 breakdown renderer (`skills/sound-design/assets/sound_breakdown.py`), install `numpy` and `pillow` into a Python environment:

```bash
uv venv .breakdown-venv && uv pip install --python .breakdown-venv/bin/python numpy pillow
```

---

## Repository layout

```text
sound-library/
├── Cargo.toml                 # Rust workspace (9 crates)
├── config.example.toml        # Starter configuration template
├── crates/
│   ├── sl-core/               # Config, external volume guards, read-only boundary checks, JSON envelopes
│   ├── sl-dsp/                # WAV decode, region slicing, LUFS/dBTP, loop seam, bed stationarity
│   ├── sl-catalog/            # SQLite catalog, BWF/iXML/UCS parsing, spreadsheet ingest, FTS5, prune
│   ├── sl-vector/             # Local f16 vector shards, usearch HNSW index, Unix socket worker client
│   ├── sl-query/              # Hybrid lexical, DSP, and CLAP2 semantic search and similarity ranking
│   ├── sl-ledger/             # Durable SQLite ledger for A/B comparisons, choices, and recipes
│   ├── sl-review/             # Loopback HTTP A/B/C listening comparison server
│   ├── sl-mix/                # Immutable deterministic mix recipes, post-splice/post-gain QA, export
│   └── sl-cli/                # `sound-library` CLI entrypoint (JSON-first output)
├── docs/media/                # Showcase screenshots for this README
├── worker/                    # Warm local CLAP2-Small (`laion/clap2-small-audioxl-s1B`) socket worker
└── skills/
    ├── sound-library/         # Agent skill for indexing, searching, auditioning, comparing, and exporting
    └── sound-design/          # Agent skill for spotting, spatial blocking, sonic grading,
                               # Acoustic Map HTML, Composition Preview HTML, and Sound Breakdown renderer
```

---

## Storage and safety rules

- **Read-only source libraries:** write commands (`excerpt`, `export`, `recipe`, `render`, and `compare --ledger`) refuse destinations inside any configured `[[libraries]]` root after resolving symlinks.
- **External drives and exFAT:** keep the Python virtual environment (`UV_PROJECT_ENVIRONMENT`) on your internal disk, because macOS writes `._*` AppleDouble files on exFAT volumes that break Python environments. Store large caches, catalogs, vector shards, and model weights on an external drive by setting `data_root` in `config.toml` and `SL_CACHE_ROOT=/Volumes/YourDrive/Caches/sound-library`.
- **Mount checks:** when `data_root` or a library root lives under `/Volumes/<Name>`, both the CLI and `worker/env.sh` confirm that the volume is mounted and refuse to create stub folders on your internal disk.
- **Local review server:** `sound-library compare open` listens only on `127.0.0.1` with Host, Origin, and CSP checks. On shared computers, other local processes can reach loopback ports.

---

## Running tests

```bash
# Rust workspace tests
# sl-mix integration tests require FFmpeg and a Chromium-family browser
# (override the browser path with SOUND_LIBRARY_TEST_BROWSER=/path/to/chrome).
cargo test --workspace

# Worker protocol tests (fast, no model weights needed)
(cd worker && ./run-tests.sh -m "not model")

# Full worker tests (loads pinned CLAP2-Small checkpoint)
(cd worker && ./run-tests.sh)
```

---

## Licenses and third-party notices

- **Code and skills:** [MIT License](LICENSE)
- **LAION CLAP2-Small weights (`laion/clap2-small-audioxl-s1B`):** downloaded at runtime from Hugging Face under the **Apache 2.0 License**. Review the [model card](https://huggingface.co/laion/clap2-small-audioxl-s1B) and [LAION-Audio-XL dataset](https://huggingface.co/datasets/laion/laion-audio-xl) for upstream dataset terms. Your own local recordings keep their original rights.
- **Bundled font (`skills/sound-design/assets/fonts/GeistMono-VF.ttf` and embedded subsets in HTML templates):** `Geist Mono` is included under the **SIL Open Font License 1.1**. See [OFL.txt](skills/sound-design/assets/fonts/OFL.txt) and [PROVENANCE.md](skills/sound-design/assets/fonts/PROVENANCE.md).
- **Third-party crates and packages:** `Cargo.lock` and `worker/uv.lock` reference upstream packages including `symphonia` (**MPL-2.0**), `usearch` (**Apache-2.0**), and `soundfile` (BSD wrapper around **LGPL** `libsndfile`). Review those upstream licenses before distributing compiled binaries or bundled environments.
