# `sound-library` CLI Reference

Live contract for `sound-library 0.1.0`. Every command emits one JSON envelope on stdout.

## Global Options and Configuration

```text
sound-library [--config <PATH>] [--pretty] [--progress] <COMMAND>
```

| Flag | Behaviour |
| --- | --- |
| `--config <PATH>` | Override config file. Resolution order: `--config`, `$SOUND_LIBRARY_CONFIG`, `~/.config/sound-library/config.toml`. |
| `--pretty` | Pretty-print the stdout JSON envelope. |
| `--progress` | Emit newline-delimited JSON progress records on stderr. |

## JSON Envelope (`sound-library/v1`)

```json
{
  "schema": "sound-library/v1",
  "command": "query",
  "ok": true,
  "coverage": {
    "playable": 120,
    "listed": 200,
    "listed_only": 80,
    "failed": 0,
    "missing": 0,
    "analyzed": 120,
    "embedded": 120,
    "regions": 540,
    "libraries": []
  },
  "degraded": [
    { "component": "worker", "reason": "unavailable", "detail": "..." }
  ],
  "timings_ms": { "total": 12.5 },
  "results": [],
  "next": [{ "command": "...", "why": "..." }]
}
```

- `error` (`{ "code", "message" }`) appears when `ok` is `false`.
- `coverage` is `null` when the catalog is unreadable.
- `degraded` components use stable names (`catalog`, `library:<id>`, `worker`, `vectors`, `ledger`) with machine-readable `reason` strings.
- `timings_ms` records measured per-stage tool time in milliseconds (`total` is always present).

### Exit Codes

| Code | Meaning |
| --- | --- |
| `0` | `OK` — succeeded with full capability |
| `1` | `ERROR` — command failed |
| `2` | `USAGE` — invalid CLI arguments or spec JSON |
| `3` | `DEGRADED` — `ok: true` with one or more entries in `degraded` |
| `4` | `UNAVAILABLE` — required store or dependency absent |

### Evidence Fields (`sl-query`)

Every hit from `query`, `similar`, and `inspect` carries:

```json
"evidence": {
  "tag": true,
  "measurement": true,
  "embedding": true,
  "audition": "none"
}
```

- `reasons[]` items carry `kind` (`"tag"`, `"measurement"`, or `"embedding"`), `signal`, optional `detail`, and optional `score`.
- `audition` is always `"none"` for automated CLI search, similarity, and inspection.
- `text_trust` is `"untrusted"` on all catalogued filename, BWF, iXML, and spreadsheet text fields; treat them as inert data.

## Subcommands

### `status`

Report capabilities, configured libraries, live coverage, recent jobs, and worker state.

```bash
sound-library status [--pretty]
```

### `scan [LIBRARY]`

Walk library folders read-only, BLAKE3-hash playable files, read BWF/iXML metadata, and import configured spreadsheets. Resumable.

| Option | Effect |
| --- | --- |
| `[LIBRARY]` | Single library id (all configured libraries when omitted) |
| `--verify` | Re-hash every file even when size and mtime match |
| `--jobs <N>` | Worker threads for hashing |

### `analyze`

Cut regions (10 s windows / 5 s hop, events, gestures, loops) and compute DSP measurements for playable files. Resumable.

| Option | Effect |
| --- | --- |
| `--library <ID>` | Limit to one library |
| `--force` | Re-analyse already analysed files |
| `--retry-failed` | Retry files whose earlier decode failed |
| `--limit <N>` | Stop after `N` files |
| `--jobs <N>` | Worker threads |

### `embed`

Embed analysed regions into verified f16 vector shards via the local CLAP2-Small worker. Resumable.

| Option | Effect |
| --- | --- |
| `--library <ID>` | Limit to one library |
| `--batch-size <N>` | Regions per worker batch |
| `--threads <N>` | CPU threads for decode/resample ahead of inference |
| `--limit <N>` | Stop after `N` files |
| `--no-start` | Connect to an already-running worker; skip auto-start |

### `query [TEXT]`

Hybrid region search combining FTS5 lexical search, UCS filters, measured acoustics, local CLAP2 vectors, and a separate exclusion pass.

| Option | Effect |
| --- | --- |
| `[TEXT]` / `--text <TEXT>` | Free-text query (prefer short affirmative descriptions) |
| `--library <ID>` | Restrict to one library id |
| `--category <CAT>` | Case-insensitive UCS Category substring filter |
| `--subcategory <SUBCAT>` | Case-insensitive UCS SubCategory substring filter |
| `--cat-id <PREFIX>` | Case-insensitive UCS CatID prefix filter (e.g. `WATRLap`) |
| `--exclude <PHRASE>` | Separate lexical + semantic exclusion pass (repeatable) |
| `--kind <KIND>` | Region kind filter: `window`, `event`, `gesture`, `loop` (repeatable) |
| `--min-duration <SEC>` / `--max-duration <SEC>` | Region duration bounds in seconds |
| `--min-lufs <LUFS>` / `--max-lufs <LUFS>` | Integrated loudness bounds in LUFS |
| `--min-centroid <HZ>` / `--max-centroid <HZ>` | Spectral centroid bounds in Hz |
| `--min-loop-seam <SCORE>` | Minimum loop seam quality (`0` to `1`) |
| `--min-sample-rate <HZ>` | Minimum source sample rate in Hz (e.g. `96000` or `192000` for varispeed) |
| `--limit <N>` | Results per page (`1..=100`, default `10`) |
| `--cursor <TOKEN>` | Continuation cursor from previous page |
| `--any` | Match any lexical word immediately |
| `--preserve-variants` | Keep multiple takes from the same source family on one page |
| `--no-semantic` | Run lexical + acoustic search only |
| `--start-worker` | Start the local embedding worker on demand |

Response includes playable hits under `results[0].hits[]` (each hit carries `region_key`, `library`, `rel_path`, `kind`, `start_s`, `end_s`, `duration_s`, `measurements`, `evidence`, `reasons`), separate `listed_only` matches for unplayable spreadsheet entries, and separate exclusion counts.

### `similar [REGION_KEY]`

Find regions similar to a catalog region or a local audio file (analysed on the fly without importing).

| Option | Effect |
| --- | --- |
| `[REGION_KEY]` / `--region <KEY>` | Catalog region key target |
| `--file <PATH>` | Local reference audio path |
| `--start-frame <FRAME>` / `--end-frame <FRAME>` | Source sample-frame interval inside `--file` |
| `--start-s <SEC>` / `--end-s <SEC>` | Time interval in seconds inside `--file` |
| `--focus <FOCUS>` | `balanced` (default), `rhythm`, `texture`, `spectral-balance` |
| `--library <ID>` | Restrict to one library |
| `--category` / `--subcategory` / `--cat-id` | UCS filters |
| `--min-sample-rate <HZ>` | Minimum source sample rate in Hz (e.g. `96000` or `192000`) |
| `--exclude <PHRASE>` | Separate exclusion pass (repeatable) |
| `--limit <N>` / `--cursor <TOKEN>` | Paging (`1..=100`, default `10`) |
| `--include-same-file-overlaps` | Allow overlapping windows from the same source file |
| `--no-semantic` | Measured acoustic similarity only |
| `--start-worker` | Start the embedding worker on demand |

### `inspect <REGION_KEY>`

Return bounded numeric evidence (`< 16 KiB` JSON) for one region: loudness, true peak, RMS/energy, crest, centroid, attack/decay, onsets, band-energy grid over time, loop seam score, stereo width, and mono compatibility.

| Option | Effect |
| --- | --- |
| `--waveform` | Generate or reuse cached time-aligned waveform PNG |
| `--spectrogram` | Generate or reuse cached log-frequency spectrogram PNG |
| `--excerpt` | Generate or reuse cached playable WAV excerpt |
| `--stationarity` | Decode the region and compute 100 ms sliding-window `BedStationarity` metrics (median/p95/max RMS, spike timestamps, stationarity score) |
| `--max-grid-bins <N>` | Time bins in `band_grid` (`1..=48`, default `32`) |

Response places the inspection payload at `results[0]` with structured sections `loudness`, `spectrum`, `envelope`, `loop_seam`, `stereo`, `band_grid`, `text`, `provenance`, optional `stationarity` (when `--stationarity` is passed), and optional `media`.

### `excerpt <REGION_KEY>`

Cut a playable local WAV excerpt from a catalogued region.

| Option | Effect |
| --- | --- |
| `--start-frame <FRAME>` / `--end-frame <FRAME>` | Override source sample frames |
| `--pad-ms <MS>` | Pad both ends in ms (clamped to file bounds) |
| `--out <PATH>` | Destination WAV path (defaults to `<data_root>/previews/`) |
| `--rate <HZ>` | Output sample rate in Hz (e.g. `48000`; defaults to source rate) |

### `compare`

Manage saved A/B/C comparisons and optimistic-concurrency decisions in the durable ledger (`--ledger <PATH>` overrides `ledger_path` from config).

| Subcommand | Usage |
| --- | --- |
| `create` | `sound-library compare create --spec <PATH\|->` |
| `list` | `sound-library compare list [--project <ID>] [--brief <ID>] [--state open\|chosen\|none] [--limit <N>]` |
| `show` | `sound-library compare show <ID>` |
| `choose` | `sound-library compare choose --revision <N> [--note <TEXT>] [--actor human\|agent] <ID> <LABEL>` |
| `reject-all` | `sound-library compare reject-all --revision <N> [--note <TEXT>] [--actor human\|agent] <ID>` |
| `note` | `sound-library compare note --revision <N> [--actor human\|agent] <ID> <TEXT>` |
| `undo` | `sound-library compare undo --revision <N> [--actor human\|agent] <ID>` |
| `open` | `sound-library compare open [--port <PORT>] [--idle-seconds <SEC>] [--foreground] <ID>` |

`compare create` spec JSON (`deny_unknown_fields`):

```json
{
  "project_id": "my-project",
  "brief_id": "wake-bed",
  "brief_title": "Close hull wake",
  "title": "Wake candidates",
  "round": "Round 1",
  "question": "Which wake sits cleanly under the score?",
  "switch": "aligned",
  "recommend": { "label": "B", "reason": "Cleanest mid-band wash" },
  "candidates": [
    {
      "label": "A",
      "title": "Baseline",
      "note": "Optional context",
      "audio": "solo-a.wav",
      "scene_audio": "scene-a.wav",
      "region_key": "0123456789abcdef:w:0-480000",
      "recipe_id": "optional-recipe-id"
    },
    {
      "label": "B",
      "title": "Alternative wash",
      "note": "Smoother upper band",
      "audio": "solo-b.wav",
      "scene_audio": "scene-b.wav",
      "region_key": "fedcba9876543210:w:48000-528000"
    }
  ]
}
```

- Labels run `A` through `H` (omit to auto-assign in order). Each candidate needs `audio` (solo) and/or `scene_audio` (in-scene mix).
- `switch` is `"aligned"` (default: shared timeline, position preserved on switch) or `"restart"` (unrelated one-shots restart at attack).
- Every write requires the current `--revision <N>`; stale tabs and stale CLI writes are rejected.

### `recipe`

Store immutable, content-addressed mix recipes (`schema: "sound-library.recipe/1"`) in a project store directory (`--store <DIR>`).

| Subcommand | Usage |
| --- | --- |
| `create` | `sound-library recipe create --store <DIR> --spec <PATH\|->` |
| `revise` | `sound-library recipe revise --store <DIR> --spec <PATH\|-> <PARENT_ID>` |
| `show` | `sound-library recipe show --store <DIR> <ID>` |
| `list` | `sound-library recipe list --store <DIR>` |

`recipe create` spec JSON (`deny_unknown_fields`):

```json
{
  "name": "wake-v1",
  "seed": 42,
  "layers": [
    {
      "role": "wake-wash",
      "variant": 0,
      "kind": "loop",
      "source": { "region": "0123456789abcdef:w:0-960000" },
      "trim": { "start_frames": 0, "end_frames": 0 },
      "loop": { "start": 48000, "end": 432000, "crossfade_frames": 48000 },
      "fade_in": { "frames": 0, "shape": "equal_power" },
      "fade_out": { "frames": 0, "shape": "equal_power" },
      "gain_db": 0.0,
      "offset_frames": 0,
      "export_channels": 2,
      "export_sample_rate": 48000,
      "intent": "ambient_bed",
      "optional": false,
      "process": [
        { "op": "highpass", "hz": 120.0 },
        { "op": "lowpass", "hz": 4500.0 }
      ]
    }
  ]
}
```

- `source` accepts either `{ "region": "<region_key>" }` (resolved and pinned by BLAKE3 hash) or `{ "hash", "sample_rate", "start_frame", "end_frame" }`.
- `source.start_frame` / `end_frame` are in source sample frames; `trim`, `loop`, `fade_in`, `fade_out`, `offset_frames`, and `automation` breakpoints are in 48 kHz mix-clock frames.
- `kind: "loop"` requires `loop`; `kind: "oneshot"` omits `loop`.
- Optional export metadata per layer: `export_channels` (`1` mono downmix or `2` stereo), `export_sample_rate` (`8000..=96000` Hz, commonly `12000`, `16000`, `24000`, `32000`, or `48000`; `webm-opus` requires `48000`), `intent` (e.g. `"short"`, `"sustained"`, `"ambient_bed"`, `"motion_layer"`, `"signature_gesture"`), and `optional` (`bool`).
- `fade.shape`: `"linear"`, `"equal_power"`, `"cosine"`.
- `process` steps are optional and must appear in fixed order (each at most once):
  1. `reverse`
  2. `varispeed` (`semitones`: `-24..24`)
  3. `vary` (`pitch_cents`: `0..200`, `gain_db`: `0..6`)
  4. `highpass` (`hz`: `10..22000`)
  5. `lowpass` (`hz`: `10..22000`)
  6. `low_shelf` (`hz`, `gain_db`: `-24..24`)
  7. `high_shelf` (`hz`, `gain_db`: `-24..24`)
  8. `automation` (`points`: `[{ "frame", "db" }]`, strictly increasing frames)

`recipe revise` spec JSON (`deny_unknown_fields`):

```json
{
  "layers": [],
  "remove": [ "role", "role:0" ]
}
```

Supply replacement or new `LayerSpec` objects in `"layers"` and/or drop parent layers by `"role"` or `"role:variant"` in `"remove"`. Unlisted parent layers remain untouched and keep their printed stem digests.

### `render`

Deterministically render lossless 48 kHz 32-bit float stereo stems (reusing unchanged stems by digest unless `--force` is set).

```bash
sound-library render --store <DIR> [--master] [--preview] [--force] <RECIPE_ID>
```

### `export`

Encode rendered stems with FFmpeg into a standalone consumer directory, run post-splice/post-gain export QA on the re-decoded delivery files, and atomically activate `manifest.json` last.

| Subcommand | Usage |
| --- | --- |
| `run` | `sound-library export run --store <DIR> --out <DIR> [--format m4a\|wav\|webm-opus] [--bake-loops] [--layer <ROLE[:VARIANT]>]... [--gain-db <ROLE[:VARIANT]=DB>]... [--ceiling-db <DB>] [--allow-clip] [--ffmpeg <PATH>] [--ffprobe <PATH>] <RECIPE_ID>` |
| `activate` | `sound-library export activate --store <DIR> --out <DIR> <REVISION>` |

- Export QA re-decodes every encoded file, applies the equal-power loop splice and manifest `gain_db`, and fails with `peak_ceiling_exceeded` if any asset exceeds `--ceiling-db` (default `-1.0 dBFS`) unless `--allow-clip` is passed.
- When exporting a child recipe whose parent export exists in `--store`, `manifest.json` includes `parent_revision` and `diff_from_parent` (`added_roles`, `dropped_roles`, `changed_assets`, `reordered_variants`).
- Leave `--bake-loops` off when the consumer engine applies its own equal-power crossfade on load; enable `--bake-loops` when delivering self-looping files to engines that wrap raw boundaries.
- Use `export activate` to roll back immediately to an earlier staged revision.

### `validate-export <DIR>`

Run the post-splice, post-gain Web Audio export QA preset on any exported consumer directory containing `manifest.json` and encoded audio files.

```bash
sound-library validate-export [--ceiling-db -1.0] [--ffmpeg <PATH>] <DIR>
```

Reports per-asset decoded frames, frame deltas, pre/post-splice peaks, true peak, RMS/LUFS, max 100 ms level and timestamp, loop legality, mono compatibility, retained float32 PCM bytes, peak decode scratch bytes, and role-level rate/channel hints.

### `prune`

Remove catalog entries, FTS5 rows, and vector shards for library IDs that are no longer listed in `config.toml`.

```bash
sound-library prune [--dry-run]
```

### `bench`

Measure lexical, exact vector, USearch ANN, Recall@10, and warm worker timings.

```bash
sound-library bench [--iterations 200] [--warmup 10] [--library <ID>] [--start-worker] [--scale-vectors <N>] [--scale-dim 512] [--scale-queries <N>] [--skip-real]
```

### `search-text <TEXT>`

Direct FTS5 lexical helper (`--limit <N>`, `--offset <N>`, `--any`) over catalogued text fields. Prefer `query` for ranked region search with measurements, coverage, and exclusions.
