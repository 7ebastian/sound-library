# Acoustic map components

Contract for `acoustic-map-template.html` (schema `sound-design.acoustic-map/1`). To build `Outputs/<Scene> Acoustic Map.html`, clone the template and replace only the JSON inside `<script id="acoustic-map-data" type="application/json">`. The engine draws every primitive below from that JSON, so the new scene needs no HTML, CSS or SVG edits.

World coordinates use metres: `+x` east, `+y` north, `+z` up. Points are `[x, y]` or `[x, y, z]`. Colours are hex. Values marked *auto* have defaults you can leave out.

## Visual system: Obsidian + Geist Mono + hairline instrument

The map shares its look with the Sound Breakdown videos: matte obsidian ground, frosted dark glass, Geist Mono everywhere and 1px hairlines. The engine applies the system itself, so scene JSON never sets UI colours or fonts. Change the tokens in the template's `:root` block (and `INK` / `MATERIALS` in the engine) only when the whole system changes.

### Surface and ink tokens (`:root`)

| Token | Value | Use |
| --- | --- | --- |
| `--am-bg` | `#08090C` | Matte obsidian: page, Acoustic specs drawer, mobile bottom sheet |
| `--am-glass` | `rgba(14,17,23,.78)` + `backdrop-filter: blur(14px)` | Frosted stop card, legend, mobile title. Map badges use the SVG equivalent `rgba(14,17,23,.82)` |
| `--am-glass-strong` | `rgba(10,12,16,.88)` | Transport pill |
| `--am-hair` / `--am-hair-2` | `rgba(255,255,255,.10)` / `.16` | 1px hairline borders on glass, rows, switches, ear cards |
| `--am-divider` | `rgba(255,255,255,.08)` | Section dividers in the card and drawer |
| `--am-track` | `rgba(255,255,255,.12)` | 2px level, RT60, RTPC and split-bar tracks |
| `--am-ink` / `--am-ink-2` | `#E9EDF2` / `#B3BCC7` | Primary text and fills / body copy |
| `--am-muted` / `--am-faint` | `#7F8995` / `#59626E` | Labels, indexes, meta / footnotes |

No surface is ever opaque white. Bright white is reserved for hairlines, the travelled route, the playhead needle and the listener marker.

### Typography

- **Geist Mono only**, `400` Regular for text and `600` SemiBold for titles, active labels and section toggles (`500` for row names). Every number is tabular.
- Sizes: stop title 24 px (21 px in the drawer and on phones), body 12.5 px at 1.62 line height, rows 12.5 / 11 px, labels and meta 11–11.5 px, map badges 11.5 px.
- Loading: the Google Fonts `<link>` serves Geist Mono online. An embedded Latin subset of the bundled OFL `assets/fonts/GeistMono-VF.ttf` (`Geist Mono Embedded`, wght 100–900, about 32 KB as woff2) keeps `file://` and offline renders exact, then `ui-monospace` is the last resort. SVG badge widths are measured after `document.fonts.ready`.
- Geist Mono has no italic. `label.style: "italic"` is accepted for old scenes but renders upright.

### Casing

Sentence case everywhere: titles, section headers, buttons, chips, map labels and UI copy overrides (`Sound layers`, `What you hear`, `Acoustic specs`, `Reverb decay`, `Early reflections`, `Loudness`). Use no ALL CAPS headers, buttons or tags and no letter-spaced uppercase labels. Keep units and established acronyms as written (`dB`, `kHz`, `RT60`, `LPF`) and the compass `N` on the north arrow. Write scene copy (`name`, `summary`, sound names, `direction`, labels) in sentence case too; proper place names keep their capitals.

### Dark editorial cartography

| Element | Treatment |
| --- | --- |
| Terrain (`rock` background) | Basalt charcoal `#0D1016`–`#131820` radial field with a 3.5% matte grain |
| Water | Slate-blue floor `#16222E`, lightening to about `#1E3040` in the shoreline bands, with a 1px pale rim and automatic bathymetric contours (5 rings, spacing widening with depth) |
| Zone washes (`basin`) | Translucent luminous tint of the zone colour (34% at centre, fading by 80%) plus a 1px tinted rim. Keep zone colours muted: warm amber cliffs, cool violet caverns, sage coves |
| Point emitters | One razor-thin 1.25px ring in a luminous tint of the emitter colour, a hollow centre dot `○` and a slow single ripple. No concentric ring stacks |
| Line emitters | Soft blurred glow at 30% plus a 1.25px dotted luminous core |
| Stops | Hollow `○` markers. Frosted badges sit 32–40px away on a straight white hairline leader; the active badge is SemiBold with a brighter border |
| Route | Obsidian under-stroke, travelled path crisp white 1.6px, remaining path dashed white at 50% |
| Listener | Hollow white ring with a solid core, a soft stop-tint glow and tinted hearing arcs |
| Emitter index tags | In the default view, each sound row of the active stop that maps to a drawn emitter shows its `01`–`04` index in a tiny badge on a hairline leader from the ring. Hidden in specs view |
| Map annotations | Muted Geist Mono 11.5px. They hide automatically wherever a badge, tag, ray or chip lands on them |

## Top level

| Key | Type | Purpose |
| --- | --- | --- |
| `schema` | string | `"sound-design.acoustic-map/1"` |
| `meta` | object | `title`, `routeLabel` (subtitle prefix, e.g. "Kayak route"), `disclaimer`, `source` |
| `world` | object | Frame, view and height slices (see below) |
| `materials` | object | Optional overrides or new presets: `{ name: { floor, dark, walkable, wobble } }` |
| `features[]` | array | Environment primitives: `area`, `scatter`, `prop`, `label` |
| `zones[]` | array | Acoustic zones with polygon, material, wash style and RT60 |
| `portals[]` | array | Openings between zones, with crossfade markers |
| `surfaces[]` | array | Reflective, occluding or absorptive faces |
| `emitters[]` | array | Point, line and area sources (drawn and used by the heat map) |
| `rtpcs[]` | array | `{ name, range: [min, max], units }` for bar scaling |
| `route` | object | Listener path: `approach[]` (drawn lead-in) and `points[]` |
| `stops[]` | array | Named stops: stop card, sounds and `specs` |
| `heat` | object | Loudness overlay settings |
| `defaultStop` | int | Index of the stop selected on load (default 0) |
| `playbackRate` | number | Route playback speed (default 1 = real time) |
| `ui` | object | Optional overrides for interface copy (keys in `T` inside the engine) |

## `world`

```json
{ "revision": "v1.0", "units": "m", "axes": {"x": "East", "y": "North", "z": "Up"},
  "view": { "bounds": [xmin, ymin, xmax, ymax], "rotate": 90, "background": "rock" },
  "earHeight": 1.15, "wallThickness": 2.4, "cornerRadius": 2.5, "wobble": 1, "scaleBar": 20,
  "elevationSlices": [ {"id": "ear", "label": "1.15 m", "z": 1.15, "title": "Seated ear", "default": true} ] }
```

- `view.bounds` sets the world area that fits the free map area. On desktop the free area is the space left of the stop card.
- `view.rotate` turns the map clockwise on screen, in degrees. Use 90 so a northbound route reads left to right; the listener's left then sits at the top of the screen.
- `view.background` is the material drawn outside every walkable area (its `dark` colour).
- `wallThickness` insets walkable floors so neighbouring basins show a rock gap. Portals open a neck through that gap.
- `elevationSlices` with 2 or more entries adds the **Listening height** selector. The heat map uses the slice height, and cells above a zone's `height[1]` show as *No data*.

## Environment primitives

### Material presets

`water`, `rock`, `cavern`, `forest`, `kelp`, `interior`, `sand`, `metal`, `open_air`, all tuned for the obsidian palette (dark floors, darker surrounds). A walkable material draws its `floor` colour and joins the shoreline-band union. A non-walkable material draws a solid `dark` block with a faint hairline edge. `wobble` scales the organic edge noise; `interior` and `metal` stay nearly straight. A preset may set `contours` (water defaults to 5). Overrides in `DATA.materials` should stay dark: floors between `#121820` and `#1E2430`.

### `features[]`

| `type` | Fields | Renders |
| --- | --- | --- |
| `area` | `id`, `material`, `polygon`, `contours?` (ring count, default from the material: water 5, others 0), `contourStep?` (m; omit for spacing that widens with depth), `wobble?`, `fill?` | Floor or block with organic edges. Walkable areas get soft slate shoreline bands, a pale 1px rim and a dark outer edge. `contours` draws bathymetry or terrain rings. |
| `scatter` | `kind`, `polygon` or `zone` or `area`, `count`, `size: [min, max]` (m), `seed`, `avoidRoute?` (m clearance), `avoid?: [areaOrZoneId]`, `color?` | Seeded, non-overlapping props |
| `prop` | `kind`, `at`, `size` (m, or `[w, h]` for ellipses), `rotate?`, `color?`, `opacity?` | One prop |
| `label` | `text`, `at`, `size?` (default 11.5), `color?` | Quiet sentence-case map annotation in muted Geist Mono. Hidden automatically under badges. |

Prop `kind`s: `tree` (canopy with shadow), `rock` (irregular stone), `pillar` (round column), `lantern` (warm glow), `kelp` and `patch` (soft ellipses clipped to walkable ground).

### `zones[]`

```json
{ "id": "Z3", "name": "Flooded Basalt Cavern", "short": "Cavern", "color": "#6a4fc8",
  "material": "cavern", "wash": "basin", "polygon": [[2,104],[30,104],[34,158],[6,158]],
  "height": [0, 9], "rt60": [3.4, 2.9, 1.9], "strength": 0.9, "washCenter": [18, 131] }
```

`wash` takes one of three values:

- `basin`: the zone draws its own floor, tinted by `color`, with a radial colour wash and rim. Use it for caves, rooms and coves set into rock.
- `soft`: a blurred tint over the existing floor.
- `none`: no zone drawing. Emitters carry the character instead.

`short` labels the zone in portal chips. `rt60` is `[125 Hz, 1 kHz, 4 kHz]` seconds and is the drawer fallback when a stop has no `specs.reverb`.

## Acoustic layer primitives

### `emitters[]`

| `type` | Geometry | Renders |
| --- | --- | --- |
| `point` | `at` | One 1.25px ring (radius from `ringRadius` m × `rings` spread: 1 → r, 2 → 1.55r, 3 → 2.1r, clamped to 9–64 px), a hollow centre `dot` (default on), one slow ripple and an optional radial `glow` (m) |
| `line` | `polyline` | Soft glow (`glow` = half-width in m) with a dotted 1.25px luminous core. Use it for cliff surf, rivers, traffic lanes and vents. |
| `area` | `polygon` or `area: zoneId` | Soft blurred bed wash (`strength`). Set `render: false` to keep it in the heat map only. |

Every drawn point or line emitter is wrapped in `<g data-emitter="id">`. While a sound row linked to it plays, the group gets `.is-live` and the ring brightens with a soft glow.

Heat fields: `zone`, `z`, `refGainDb` at `refDistance` m, `rolloffDb` per decade (default 20, inverse-distance), `occlusionDb` (default 12, applied in other zones), `occlusion: { zoneId: dB, outside: dB }` overrides and `heat: false` to exclude the emitter. Area emitters are flat inside their polygon.

### `portals[]`

```json
{ "id": "PT-23", "name": "Sea Arch", "zones": ["Z2", "Z3"], "segment": [[12,104],[20,104]],
  "height": 5.5, "openFraction": 1, "halfWidth": 6, "hysteresis": [1.5, -1.5],
  "connector": true, "chipAnchor": "end", "chipOffset": [-8, 46] }
```

In specs view each portal shows a translucent transition band of width `2 × halfWidth` and a dashed hairline opening. The next portal on the route also gets a frosted chip on desktop (phones rely on the drawer list), `Sea Arch · Channel 100% · Cavern 0%`, with a 2px split weight bar. The weights use the skill's smoothstep law, `b = u²(3−2u)`, at the live listener position. The drawer lists every portal's weights. `chipAnchor` (`start`, `middle` or `end`) and `chipOffset` (`[dx, dy]` px from the screen-lower end of the segment) move the chip clear of labels.

### `surfaces[]`

`{ id, kind, polyline, material, height, show?, color? }` where `kind` is one of:

- `reflective`: bright 1.25px hairline with face ticks. Shown in specs view by default.
- `occluding`: obsidian wall with a soft 1.25px light edge. Always shown by default.
- `absorptive`: soft dotted sage line. Shown in specs view by default.

### Stop overlays (in `stops[].specs`, drawn only while the listener is at that stop)

- `reflections.rays[]`: `{ to: [x, y], ms, label?, labelSide?: "left" | "right", color? }`. Draws a dashed tinted bounce ray from the listener to a hollow bounce point, with a frosted timing badge such as `+20.4 ms` in the tint.
- `paths[]`: `{ kind: "diffracted" | "occluded", points: [[x, y] | "listener", ...], label }`. Diffracted paths draw a white dotted route with a hollow diamond at each bend. Occluded paths draw a coral dashed line with an ×.

### Loudness heat map (`heat`)

`{ "quantity": "Predicted direct gain", "rangeDb": [-42, 0], "cellPx": 5, "emitters": "all" | [ids] }`. The overlay is off by default and toggles from **Acoustic specs → Map layers**. Each cell sums emitter energy in dB, after distance loss in 3D at the selected listening height and zone occlusion. The overlay uses a luminous slate → teal → amber → coral ramp at 18–60% opacity, is clipped to walkable ground, and has a frosted legend showing scale, height and grid spacing. Cells above a zone's height show as obsidian *No data*. Always label it as predicted gain, distinct from calibrated SPL.

## UI components

### `route`

```json
{ "approach": [[47.6, -14]],
  "points": [ {"id": "P1", "at": [42, 18, 1.15], "t": 0, "yaw": 335, "speed": 1.4},
              {"at": [10.4, 85]},
              {"id": "P2", "at": [12, 68, 1.15], "t": 24, "yaw": 0} ] }
```

A Catmull-Rom curve runs through `approach` and `points`. Points without `t` only shape the curve. Timed points set the playback clock, which is arc-length interpolated between them. `yaw` is a compass bearing (0 = north, clockwise) and is interpolated for the listener heading and the left and right cues. The duration is the last `t`, or `route.duration` if set.

### `stops[]` → stop card, sound rows, drawer and pill

```json
{ "id": "cliff-channel", "waypoint": "P2", "name": "Cliff Channel", "zone": "Z2",
  "color": "#e08a3c", "cue": "left", "labelSide": "below", "labelDx": 0,
  "summary": "One sensory sentence on how it sounds.",
  "sounds": [ {"name": "Waves slapping the cliff", "direction": "From your left", "level": 0.88,
               "clip": "C04", "emitter": "C04", "audio": "http://127.0.0.1:8765/.../04 Cliff Lap.wav"} ],
  "specs": {
    "reverb": {"low": 0.85, "mid": 0.65, "high": 0.35},
    "reflections": { "left":  {"title": "Basalt wall, 12 m", "lines": ["+20.4 ms rock lap"]},
                     "right": {"title": "Open sea", "lines": ["No wall echo"]},
                     "rays": [{"to": [0.6, 60], "ms": 20.4}] },
    "paths": [],
    "filters": [{"label": "Dry signal low-pass", "value": "16.0 kHz"}],
    "rtpc": {"PaddleSpeed": 0.60},
    "clips": [{"id": "C04", "name": "Wet Basalt Cliff Rock Lap", "role": "Left wall line emitter", "gainDb": -10}],
    "voices": "4 of 10" } }
```

- **Stop card (default view).** A frosted glass card: `Stop X of N` with a glowing dot in the stop colour, the name, the `summary`, then **What you hear** with a live count (`4 layers`, `1 of 4 playing`). Each `sounds[]` entry is one indexed row tile, `01`–`04`: a tinted activity dot (hollow when idle, filled and glowing while playing), name, direction, a 2px white `level` bar (0–1) and a play glyph. The dot takes the colour of the sound's emitter, found by `emitter`, then `clip` as an emitter id, then an emitter whose name contains the clip id; sounds without an emitter use neutral slate. While a row plays, a live hairline waveform draws above its level bar and the linked map emitter brightens. A row with an `audio` URL plays as a loop; one without is dimmed, disabled and reads *No clip*. Leave `audio` out for unauditioned or mismatched clips. The card ends with the collapsed **Acoustic specs** toggle.
- **Audio and waveform.** Clips load with `crossOrigin="anonymous"` and route through a Web Audio analyser for the waveform. Serve the HTML and its audio folder from the same origin (for example `python3 -m http.server 8765 --bind 127.0.0.1` from the project directory) so both audio playback and live waveforms work without CORS headers; if a cross-origin server sends no CORS headers, playback still falls back to a plain audio element with an idle waveform.
- **Acoustic specs drawer.** Matte obsidian with 1px dividers (a bottom sheet on phones). Sections in order: Map layers (Loudness switch and Listening height), Reverb decay (square-root scaled 2px bars), Early reflections (left and right hairline cards), Portal crossfade, Filters, Game parameters (live bars scaled by `rtpcs[].range` and interpolated between stops during playback), Source clips and the footer: disclaimer, listener position and heading, heat height and world revision.
- **Route pill.** A frosted obsidian pill: hairline play button, 1px rail with the travelled part in white, tinted stop dots (the active one glows), clickable named stops, a white vertical playhead needle, a draggable scrubber and elapsed / total time. Labels that would collide are hidden; on mobile only the active stop label shows.
- **Map.** `labelSide` (`below`, `above`, `left`, `right`) and `labelDx` place the stop badge on its leader. `cue` (`left`, `right`, `ahead` or `behind`, relative to `yaw`) draws hearing arcs around the listener. `color` overrides the zone colour, for example a lighter tint for a portal stop.

**Keyboard.** `←` and `→` move between stops, `Space` plays or pauses the route and `Esc` closes Acoustic specs. The window exposes `window.AcousticMap` (`goStop`, `setSpecs`, `setHeat`, `setSlice`, `setTime`, `togglePlay`) for scripted screenshots.

## Build checklist

1. Copy the template to `Outputs/<Scene> Acoustic Map.html` and replace only the data block. Escape any `</` as `<\/` inside JSON strings. Write all scene copy in sentence case.
2. Extract the engine script and run `node --check` on it.
3. Take muted screenshots (`--mute-audio`) of the default view at 1440×900, Acoustic specs with Loudness on, and mobile at 390×844 (default and specs), then inspect them. Check that the embedded Geist Mono font loaded (`document.fonts.check('600 16px "Geist Mono Embedded"')`), there are no console errors and no white surfaces. Tune `labelSide`, `labelDx`, `chipAnchor` and `chipOffset` to clear any overlaps.
