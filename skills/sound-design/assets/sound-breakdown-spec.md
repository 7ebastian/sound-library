# Real-Time Sound Breakdown Renderer (`sound_breakdown.py`)

Reusable, local-only (NumPy + Pillow + FFmpeg) video breakdown template that turns any finished video or still-image sound design into a shareable real-time annotated MP4.

## Visual Architecture

1. **Object-locked overlays directly on the picture:**
   - Single razor-thin circle locked to each sounding object, subtly tinted from the local scene pixels and breathing gently with that layer's live audio RMS.
   - Crisp hollow center anchor dot (`○`) with one straight white leader line to a translucent frosted, scene-tinted rounded monospace card (bundled OFL `Geist Mono` default, with `DM Mono` and `IBM Plex Mono` options, sentence case with minimal ALL CAPS).
   - Real-time typewriter reveal triggered when each sound layer enters the mix, fading out cleanly when silent, with automatic circle-aware and card-aware repulsion so cards stay clear of every active circle and frame edge.
   - Built-in `track_bright_object(...)` helper for smooth frame-by-frame pixel locking on luminous moving subjects (plus smoothstep keyframe tracks for environmental landmarks).
2. **Extended obsidian sound deck directly underneath the picture (zero picture obfuscation):**
   - Left column: active real `.wav` file roster with matching ring-tint activity dots, pitch/processing tags, and live per-stem RMS meters.
   - Right column: live stacked white wireframe spectral ridges (`34 Hz – 14.5 kHz`) computed from the actual rendered per-layer audio stems, above a full-duration composition `ARC` playhead strip.

## Requirements

- Python 3.10+ with `numpy` and `pillow` (for example `uv venv .breakdown-venv && uv pip install --python .breakdown-venv/bin/python numpy pillow`)
- `ffmpeg` and `ffprobe` on `PATH` with `libx264` and `aac` encoders

## CLI Usage (JSON Spec)

```bash
python3 path/to/skills/sound-design/assets/sound_breakdown.py \
  --spec Workflow/breakdown.json [--preview]
```

Use `--preview` first to render representative PNG frames in a few seconds and visually inspect every circle lock, leader line, and card margin before running the full 24 fps H.264 + 256k AAC encode.

## JSON Spec Schema

```json
{
  "title": "SCENE TITLE",
  "media": "../Inputs/scene.mp4",
  "audio_master": "../Outputs/master.wav",
  "output": "../Outputs/Scene Sound Breakdown.mp4",
  "fps": 24,
  "deck_height": 320,
  "font_family": "geist-mono",
  "duration": null,
  "previews": [
    { "frame": 36, "path": "preview-early.png" },
    { "frame": 144, "path": "preview-mid.png" }
  ],
  "layers": [
    {
      "key": "tower",
      "idx": "01",
      "object_label": "Tower resonance",
      "card_text": "Bowed metal cymbal (0.40×) · Bowed Metal Cymbal 01.wav",
      "filename": "Bowed Metal Cymbal 01.wav",
      "tag": "0.40×",
      "stem_audio": "../Outputs/Stems/01 Tower Resonance.wav",
      "radius": 52,
      "track": [[0.0, 0.503, 0.153]],
      "card_pos": [0.68, 0.08],
      "ring_color": null
    }
  ]
}
```

### Layer Fields

| Field | Required | Meaning |
| --- | --- | --- |
| `key` | yes | Unique layer key matching `stems[key]` in Python API or stem WAV in JSON. |
| `idx` | no | Two-digit roster/spectrum index (`"01"`, `"02"`, …). Auto-numbered if omitted. |
| `object_label` | yes | Bold lead-in object name on the floating card (`"Tower resonance"`). |
| `card_text` | yes | Concise inline monospace copy naming the sound source and treatment (`"Bowed metal cymbal (0.40×) · Bowed Metal Cymbal 01.wav"`). |
| `filename` | yes | Real `.wav` source filename displayed in the bottom sound roster. |
| `tag` | no | Right-aligned varispeed / EQ / gain readout (`"0.40×"`, `"0.81× + 396 Hz"`). |
| `stem_audio` | JSON only | Path to the aligned rendered stereo stem audio (WAV/FLAC/M4A) driving real RMS & FFT ridges. |
| `radius` | no | Base object-locked circle radius in pixels (`32`–`56`, default `46`). |
| `track` | yes | Keyframe list `[[time_s, norm_x, norm_y], ...]` in normalized `[0, 1]` picture coordinates. Single-element list locks to a fixed still-image landmark. |
| `card_pos` | no | Normalized `[x, y]` top-left anchor for the floating frosted card (keeps cards in clean disjoint zones around subjects). Falls back to `card_offset` if omitted. |
| `ring_color` | no | Optional `[r, g, b]` ring color override; leave `null` for automatic scene-pixel color harmonization. |

## Python Module Usage (In-Memory Stems & Pixel Tracking)

When your composition script already produces per-layer NumPy `(N, 2)` float arrays at `48000 Hz`, import `sound_breakdown` directly to skip writing intermediate stem WAVs and attach frame-by-frame object tracking via `per_frame_tracks`:

```python
import sys
from pathlib import Path
sys.path.insert(0, str(Path("path/to/skills/sound-design/assets").resolve()))
import sound_breakdown as sb

# Optional: auto-lock a bright moving subject across video frames
# vessel_xy = sb.track_bright_object(frames_rgb, init_xy=(0.50, 0.47))

sb.render_breakdown(
    scene_title="MY SCENE",
    media_path="Inputs/clip.mp4",          # or .jpg/.png still
    audio_master_path="Outputs/master.wav",
    output_mp4_path="Outputs/My Scene Sound Breakdown.mp4",
    stems={"layer_a": stem_a_f64, ...},    # (N, 2) float64 @ 48 kHz
    layers_meta=[...],
    fps=24,
    deck_h=320,
    per_frame_tracks={"layer_a": tracked_xy},  # optional frame-exact overrides
    preview_frames=[(36, "Workflow/preview.png")],
    preview_only=False,
)
```

## Visual QA Checklist Before Delivery

1. Run `--preview` on early, peak, and late frames and visually inspect every PNG.
2. Confirm every object-locked circle and center `○` sits directly on its physical visual cause.
3. Confirm zero leader lines cross another circle and zero floating cards overlap or clip frame edges.
4. Confirm the extended obsidian sound deck sits cleanly below the picture with legible dark-mode contrast and headroom above ridge `01`.
5. Verify the final MP4 via `ffprobe`: `h264`, `yuv420p`, exact duration match, `aac` `48000 Hz` stereo, `+faststart`.
