# Spatial acoustics and blocking

## Acoustic Blocking & Path Heat Map

For a game or 3D world, read the geometry, listener transform and audio controls. Establish whether the ears follow the camera, avatar or a blend. Label inferred geometry, speculative paths and authored acoustic values. Keep measured traces distinct.

Build `Outputs/<Scene> Acoustic Map.html` as a self-contained top-down HTML/SVG view. Drive both drawing and inspector from one dataset, applying **80/20 progressive disclosure**:
- **Default human view:** let the map fill the viewport cleanly (oriented left-to-right when the route permits), pair it with one calm stop card (plain-English place name, one sensory sentence on how it sounds, 3–4 human-named sound layers with direction and play controls), and place a clean named stop scrubber along the bottom.
- **Expanded `Acoustic specs` drawer (closed by default):** reveal RT60 decay, L/R reflection ms rays on the map, loudness heat-map overlay, filter cutoffs, RTPC values, listening-height slices, and source clip IDs only when opened.

**Viewer template.** Clone `assets/acoustic-map-template.html` to `Outputs/<Scene> Acoustic Map.html` and replace only the `#acoustic-map-data` JSON block; leave the engine untouched.
Compose zones, portals, surfaces, emitters, props, route, stops and RTPCs from the primitives in `assets/acoustic-map-components.md`, then take muted screenshots at 1440×900 and 390×844.

| Record | Minimum fields |
| --- | --- |
| World | Revision, origin, axes, metres per unit, scale bar, elevation convention, floor selector, legend and data source |
| Zone | ID, polygon and height range, material, bed, early pattern, late return and decay by band where meaningful |
| Portal | ID, connected zone IDs, opening segment and height, open fraction, direction, transition width, entry/exit thresholds |
| Surface | Segment or mesh ID, height, reflective or blocking faces, material, per-band loss and usable edges |
| Emitter | ID, role, point/polyline/area geometry, height, directivity, distance curve, reference gain, sends and activation state |
| Path | Ordered waypoint IDs, seconds, position including height, yaw/pitch, speed, state and control inputs |
| Control | Input name and units, range, breakpoints, output units, smoothing times and reset behavior for each real-time parameter (RTPC) |

**Heat layer.** Pick a quantity, such as direct gain in dB relative to one emitter's reference at fixed ear height. Use the runtime attenuation and occlusion rules at each grid cell. Label the scale, range, grid spacing, state and orientation. Show unavailable cells separately. Keep predicted gain distinct from calibrated SPL. Show line sources along their audible length and shadows behind obstacles. Use separate toggles for direct, reflected and late paths.

**Path inspector.** Scrub or select waypoints to show the listener's facing, active emitters, zone weights, portal route, dry level, cutoff, early arrival direction/delay/gain, late send and smoothed controls. Draw valid bounce points, blocked rays and the route around an edge. Include approach, threshold, interior, turnaround and exit. At a fixed position rotate 180° and check that world sources stay put while listener-relative bearings change. Compare sampled waypoints with runtime logs when available and mark discrepancies.

## Derive the first arrivals

In air near 20 °C, approximate relative arrival time as `1000 × (reflected path metres − direct path metres) / 343` ms. For a flat wall, mirror the source, trace to the listener and check that the intersection falls on the actual face with both legs clear. Include height. Use a common time origin for every path.

- **Cliff left, open water right.** A 17 m bounce against a 10 m direct path arrives about 20.4 ms later. Pan or spatialize from the bounce point. Both ears can hear it. Use the renderer’s elevation cues for height and the direct-to-reflected balance for distance. In plain stereo, reinforce height with visible motion and local landmarks. Leave the open side free of an invented wall tap. Evaluate water-surface reflection separately from the side wall. Walk parallel, turn and recede. The bounce should track geometry and lose strength with distance and surface loss.
- **Canyon or enclosure.** Derive each wall separately. A 1 m excess path yields about 2.9 ms. Very short returns can color the source. A repeated regular pattern can produce flutter. Distinguish those arrivals from sustained room modes. Use discrete echoes for exposed distant faces when a diffuse decay sounds implausible.
- **Obstruction.** Trace direct visibility, transmission through the barrier and diffraction around edges or openings separately. Reduce the blocked contribution by band. Preserve audible indirect routes and point the dominant arrival toward its last opening.

**Comb test.** With a coherent positive delayed copy, dips fall at `(2k+1)/(2Δt)` Hz for integer `k ≥ 0` and delay in seconds. Equal amplitudes give ideal nulls. At 5 ms check 100, 300 and 500 Hz. Listen to dry, wet and combined in each channel and in `(L+R)/2` while moving. If the body hollows or pitch sweeps, reduce the coherent tap, filter it by material or distribute energy into weaker irregular arrivals. Recheck the centered source and the side cue. [Comb filter response](https://www.dsprelated.com/freebooks/pasp/Comb_Filters.html)

## Cross Rooms and Portals

1. Keep emitters running across an opening. Change route, apparent direction, transmission and room sends with visibility and signed distance. For half-width `w > 0` and distance `d` positive inside B, try `u = clamp((d+w)/(2w), 0, 1)` and `b = u²(3−2u)`. Weights are `1−b` and `b` for aligned copies of one signal. For decorrelated beds try their square roots. Check midpoint loudness in both cases.
2. Smooth continuous gain, filter and direction targets on the audio clock. Try 30–100 ms for gain and 150–400 ms for late sends, then shorten for fast crossings. Give discrete entries and exits separate thresholds to suppress chatter. Start a reversal from the current value. Allow the outgoing tail to decay.
3. Test a slow crossing, hesitation, fast reversal, closed opening and teleport. Check for doubled dry paths, level holes, stuck filters, tail cuts and pitch bends from abrupt delay changes. Crossfade independent delay taps when a changing delay creates unwanted pitch motion.

## Build and test a convolution space

Separate the direct sound, early taps and late field. In a captured impulse response (IR), locate the direct spike and retain it exactly once across dry and wet routes. Preserve relative timing when removing the spike. Account for existing IR silence before adding predelay. Match sample rate, channel order, gain normalization and engine latency. One mono input to stereo needs two responses. A full stereo-to-stereo matrix has four paths. Test each input alone.

For a synthetic tail, use seeded, progressively dense reflections or filtered noise. For a nominal 60 dB decay in `T` seconds, multiply amplitude by `10^(−3t/T)` from tail onset. Tune decay per band, verify the rendered energy decay and fade the end. Record seed, routing, normalization and wet gain.

- **Metallic ringing** — excite with a click and a short broadband burst. Break repeated tap spacing, increase late density or shorten the ringing band.
- **Low-mid buildup** — repeat the actual gesture at its fastest cadence. Shorten overlapping low-mid tails or filter the return until successive attacks separate.
- **Mono collapse** — retain directional early cues and a stable dry anchor. Vary late paths with independent seeds, check polarity and compare folded level and timbre. Repair disappearing details before widening further.
- **Recall** — send an impulse through the actual host. Verify onset, channel routing and full decay. In Web Audio set [IR normalization](https://developer.mozilla.org/en-US/docs/Web/API/ConvolverNode/normalize) before assigning the buffer. Print a wet return and save settings for any plug-in whose state or output varies between renders.
