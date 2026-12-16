# Composition preview components

Contract for `composition-preview-template.html` (schema `sound-design.composition-preview/1`). The page is the interactive browser companion to [sound_breakdown.py](sound_breakdown.py): the same object-locked overlays over unobscured picture and the same obsidian sound deck underneath, but live, scrubbable and soloable. To build `<Scene> Composition Preview.html`, clone the template and replace only the JSON inside `<script type="application/json" id="composition-preview-data">`. The engine draws everything from that JSON, so a new scene needs no HTML, CSS or JS edits.

The template ships with a generic built-in sample scene (an inline SVG still with synthetic envelopes) so it opens cleanly from `file://` with no media files and makes zero network requests.

## Visual system: Obsidian + Geist Mono + hairline instrument

Shared with [acoustic-map-components.md](acoustic-map-components.md) and the Sound Breakdown videos. Scene JSON never sets UI colours or fonts.

### Surface and ink tokens (`:root`)

| Token | Value | Use |
| --- | --- | --- |
| `--am-bg` | `#08090C` | Matte obsidian: page, letterbox, sound deck |
| `--am-glass` | `rgba(14,17,23,.78)` + `backdrop-filter: blur(14px)` | Overlay pill, play hint |
| `--am-hair` / `--am-hair-2` | `rgba(255,255,255,.10)` / `.16` | 1px hairlines on S / M buttons, pill, solo row outline |
| `--am-divider` | `rgba(255,255,255,.08)` | Spectrum baselines region, deck dividers |
| `--am-track` | `rgba(255,255,255,.12)` | 2px RMS meter tracks |
| `--am-ink` / `--am-ink-2` | `#E9EDF2` / `#B3BCC7` | Primary text, solo fill / secondary text |
| `--am-muted` / `--am-faint` | `#7F8995` / `#59626E` | Labels, shot index / shortcuts, inactive glyphs |
| `--cp-deck-h` | `clamp(300px, 38vh, 388px)` | Desktop deck height; the picture takes the rest and letterboxes |
| `--cp-seam` | `rgba(255,255,255,.14)` | 1px seam between picture and deck |

Bright white is reserved for leaders, hollow anchors, the active spectrum stroke, the Arc playhead needle and solo fills.

### Typography

- Geist Mono only: `400` Regular for body text, `600` SemiBold for the card object label, `500` for S / M glyphs. Every number is tabular.
- Fonts load offline from the embedded `Geist Mono Embedded` WOFF2 subset (copied verbatim, with the Geist Project Authors copyright and the full SIL OFL 1.1 text, from `acoustic-map-template.html`). The template has no Google Fonts link and no other external request.
- Card text scales with the displayed picture width (`U = pictureWidth / 1280`): about 12.4 px × U, clamped 11.5–14.5 px (10 px compact), line height 1.62.
- Sentence case everywhere (`Sound layers`, `Live spectrum by layer`, `Arc`, `Overlays`). Units and acronyms keep their case (`kHz`, `LPF`).

### Picture stage

| Element | Treatment |
| --- | --- |
| Media | `<video>` or `<img>`, contained (never cropped) and letterboxed on obsidian |
| Ring | One 1.25 px circle per sounding layer, scene-tinted (pixel sample at the anchor, lifted toward white), over a 2.4 px dark under-stroke; radius `radius × U × (0.94 + 0.14 × rms)` so it breathes with the interpolated RMS |
| Anchor | Hollow centre dot `○`, 1.5 px white stroke over a translucent obsidian fill |
| Leader | One straight 1.4 px white line from the anchor edge to the nearest flat edge of the card, with a 1 px dark drop line |
| Card | Frosted, scene-tinted rounded glass (`mix(scene, #0B0E14, .74)` at 72%, `blur(12px)`), 7 px radius, `600` label + `:` + `400` inline body. Text types in at 68 characters per second from the layer's entrance; the full text is laid out invisibly first so the card never reflows |
| Fade | Card, ring and leader opacity = `smoothstep((rms − 0.045) / 0.14)` |
| Collision guard | Port of `sound_breakdown._resolve_card_overlaps`: cards are pushed out of every live ring, separated from each other, clamped inside the stage and kept clear of the overlay pill; positions ease while playing and snap on seek |
| Compact (picture narrower than 600 px) | Cards show the object label only; ring radius × 1.35 |
| Overlay pill | Top-right glass pill with a switch and `O` key hint; hides rings, leaders and cards to inspect clean footage |

### Sound deck

| Element | Treatment |
| --- | --- |
| Header | `Sound layers · <title>` left; play / pause, `‹ 07 · Shot label ›` shot stepper, `00.00s / 30.00s · N / M active` right (`active` counts audible layers with RMS > 0.08) |
| Roster row | `01` index, status dot (filled with the ring tint when sounding), filename, right-aligned tag, 2 px live RMS meter, `S` and `M` buttons. Active rows get a faint tile; silent rows dim to 42%; layers silenced by solo or mute dim to 38% |
| Spectrum | HiDPI canvas of stacked white wireframe ridges (36 log bins, 34 Hz – 14.5 kHz), interpolated between 10 Hz frames at 60 fps, each over an opaque occlusion fill so lower ridges hide upper ones. Soloed ridges brighten and thicken; other layers drop to 22% (muted layers 26%) |
| Arc | Per-layer activity strips (bright before the playhead, 36% after), shot tick marks (current shot brighter), white playhead needle with a dot. Click or drag anywhere to scrub; it is also a focusable `role="slider"` |
| Phones (≤ 760 px) | Picture on top at its own aspect ratio, then header (two lines), two-line roster rows (filename over tag), spectrum (230 px) and Arc, in one scrolling column |

## Top level

| Key | Type | Purpose |
| --- | --- | --- |
| `schema` | string | `"sound-design.composition-preview/1"` |
| `title` | string | Scene name in the deck header and document title |
| `subtitle` | string | Optional; shown as the header tooltip |
| `duration` | number | Seconds. Defaults to the longest `rms10hz` array |
| `startTime` | number | Optional initial playhead (seconds). A URL hash `#t=` wins |
| `rate` | number | Frame rate of the dense arrays, default `10` |
| `loop` | boolean | Optional; restart at the end |
| `syncHash` | boolean | Optional; keep `#t=…&solo=…` in the URL as you work |
| `spectrumLabel` | string | Optional override for `Live spectrum by layer · 34 Hz – 14.5 kHz` |
| `media` | object | See below |
| `shots[]` | array | `{ "t": seconds, "label": "Shot name" }`, any order |
| `layers[]` | array | One per sound layer, in roster order (keys `1`–`9` solo the first nine) |

### `media`

| Key | Purpose |
| --- | --- |
| `kind` | `"video"` (a `<video>` is the master clock and its own soundtrack is the full mix) or `"image"` (an `<img>` still for soundscapes) |
| `src` | URL relative to the HTML file, percent-encoded (`../../05%20Working/...`), or a `data:` URI |
| `width`, `height` | Native pixel size; sets the aspect ratio and overlay scale |
| `audio` | Image mode only: optional master mix. It becomes the clock; without it a free-running timer drives playback |
| `hasAudio` | Video mode: set `false` for a silent video so stems carry the sound |
| `poster`, `crossOrigin` | Optional `<video>` attributes |

### `layers[]`

| Key | Required | Meaning |
| --- | --- | --- |
| `key` | yes | Unique id; usable in `soloLayer("blade")` and `#solo=blade` |
| `idx` | no | Two-digit index (`"01"`); auto-numbered |
| `objectLabel` | yes | SemiBold card lead-in (`"Obsidian blade"`) |
| `cardText` | yes | Inline card body naming source and treatment |
| `filename` | yes | Roster filename |
| `tag` | no | Right-aligned processing readout (`"16–24 kHz"`, `"445 Hz LPF"`) |
| `radius` | no | Ring radius in 1280-wide picture pixels (default `46`) |
| `cardPos` | no | Normalised `[x, y]` top-left of the card within the picture; else `cardOffset` |
| `cardOffset` | no | Normalised card-centre offset from the anchor, default `[0.14, -0.09]` |
| `ringColor` | no | `[r, g, b]` override for the scene-sampled ring tint |
| `stemAudio` | no | Aligned per-layer stem (M4A/AAC, MP3 or WAV) that starts at `t = 0` |
| `track10hz` | one of | Dense `[[x, y], ...]` at `rate` Hz, normalised picture coordinates |
| `track` | one of | Sparse keyframes `[[t, x, y], ...]`, smoothstep-eased; one entry locks a still landmark |
| `rms10hz` | one of | Dense normalised RMS `0–1` at `rate` Hz (from `sound_breakdown.analyze_stems`) |
| `envelope` | one of | Sparse `[[t, level], ...]`, linear, with `flutter` (default `0.1`) for a little life |
| `ridge10hz` | no | Dense `[[36 bins], ...]` ridge heights (`0–~1.3`) at `rate` Hz |
| `spectrum` | no | Any-length profile used to synthesise ridges (scaled by RMS) when `ridge10hz` is absent |

Production scenes use the dense arrays computed from the real stems (`sound_breakdown.analyze_stems` at 10 Hz). Sparse keys exist for quick drafts and the built-in sample.

## Playback, solo and mute

- **Clock.** Video mode follows `video.currentTime`; image mode follows `media.audio` or a timer. Overlays, spectrum and Arc interpolate between 10 Hz frames on every `requestAnimationFrame`, so motion stays smooth at 60 fps.
- **Default mix.** With nothing soloed or muted the master plays (the video's own soundtrack, or `media.audio`) and every stem stays muted, so you hear the exact delivered mix.
- **Solo / mute.** As soon as any layer is soloed or muted, and at least one `stemAudio` exists, the master is muted and the stem `<audio>` elements play: soloed layers only when any solo is set, otherwise every layer that is not muted. Stems follow the master clock and are re-seeked when they drift more than 120 ms. Muting uses the `muted` property, which also works on iOS.
- **Rules.** Several layers can be soloed together. Soloing a layer clears its mute and muting clears its solo. `0` clears everything. Clicking a roster row toggles its solo; `S` and `M` act on the row's buttons, or as keys on the last hovered or clicked row.
- **Visuals follow audibility.** Cards and rings of silenced layers hide; their ridges and Arc strips dim; the header counts only audible active layers.
- **Without stems** solo and mute are visual only and the master keeps playing.
- Serve review pages over HTTP/1.1 with `206 Partial Content` (for example the Round 01 `serve.py`) so video and stem seeking stay exact. Under `file://` everything works except scene-tinted sampling, which falls back to neutral glass.

## Keyboard and URL

| Key | Action |
| --- | --- |
| `Space` | Play / pause (also clicking the picture) |
| `←` / `→` | Previous / next shot (`←` first returns to the current shot's start after 0.6 s); `±2 s` with `Shift` or when there are no shots |
| `1`–`9` | Toggle solo on layer 1–9 |
| `0` | Clear solo and mute |
| `S` / `M` | Solo / mute the last hovered or clicked layer |
| `O` | Toggle overlays |
| `Home` / `End` | Jump to start / end |

URL hash state for links and scripted captures: `#t=19.2&solo=1,3&mute=5&overlays=0` (layers by 1-based number or `key`).

## Script API

`window.CompositionPreview`:

| Member | Behaviour |
| --- | --- |
| `ready` | Promise: fonts loaded, media decoded, playhead seeked and first frame drawn |
| `setTime(s)` | Seek; returns a Promise that resolves after the video `seeked` event and two frames |
| `togglePlay(force?)`, `play()`, `pause()` | Transport |
| `soloLayer(n \| key, on?)` | Toggle (or force) solo; `soloLayer(null)` clears solos. Returns the soloed 1-based list |
| `muteLayer(n \| key, on?)`, `clear()` | Mute toggle; clear all |
| `toggleOverlays(force?)`, `jumpShot(±1)` | Overlay visibility; step shots |
| `getState()` | `{ t, playing, overlays, solo, mute, duration, layers: [{ idx, key, rms, audible, stem }] }` |

Muted headless capture (no audible playback):

```bash
AGENT_BROWSER_EXECUTABLE_PATH="/Applications/Google Chrome.app/Contents/MacOS/Google Chrome" \
AGENT_BROWSER_ARGS="--mute-audio" agent-browser open "http://127.0.0.1:8765/<path>/Scene%20Composition%20Preview.html#t=19.2"
agent-browser eval 'CompositionPreview.ready.then(() => CompositionPreview.soloLayer(1))'
agent-browser screenshot "Workflow/Scene Composition Preview Solo.png"
```

Use Google Chrome (H.264 and AAC) for captures; open-source Chromium builds cannot decode MP4 or M4A.

## Build checklist

1. Run `sound_breakdown.py` analysis (or its `analyze_stems`) to get 10 Hz `rms10hz` and `ridge10hz` from the real stems, and export the tracks you verified in `--preview` frames as `track10hz`.
2. Export each stem as AAC `.m4a` aligned to `t = 0`, plus the picture as H.264 `.mp4` (or a still).
3. Paste the JSON, set paths relative to the HTML file, and run `node --check` on the extracted engine script and `JSON.parse` on the data block.
4. Serve over HTTP/1.1 with Range support, capture desktop (`1440×960`), a soloed state and phone (`390×844`) with `--mute-audio`, and inspect every capture.
