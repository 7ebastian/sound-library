# Water Sound Design Reference

Actionable sound design reference for composing water beds, motion layers, surface transitions, and interactive stems from local library recordings. Keep project-specific taste rules in each consumer project.

## 1. Frequency Roles and Layer Budgets

Assign each water layer one primary frequency band so transients remain legible and broadband energy stays controlled.

| Role | Function | Primary Band | Typical Sources | UCS CatIDs |
| --- | --- | --- | --- | --- |
| Sub | Water mass, hydrostatic swell, low hull thump | 20–80 Hz | Pitched-down 96–192 kHz waves, low-passed rumble, hydrophone swells | `WATRSurf`, `WATRUndwtr`, `LIQBubl` |
| Body / Weight | Water scale, wave roll, heavy displacement | 80–400 Hz | Surf roll, pitched-down large splashes, deep agitation | `WATRSurf`, `WATRWave`, `WATRTurb`, `LIQMvmt` |
| Movement / Wash | Continuous hull, swimmer, or river surface travel | 250 Hz–2.5 kHz | Steady bow wash, wake churn, paddling, river flow | `WATRMvmt`, `WATRFlow`, `WATRTurb` |
| Contact / Impact | Hull slap, wave break, plunge, paddle entry | 120 Hz–4 kHz (sharp attack) | Dry close-miked slaps, dives, heavy drops, object entries | `WATRLap`, `WATRSplsh`, `WATRImpt`, `LIQImpt` |
| Spray / Fizz / Detail | Surface aeration, foam dissipation, bubbles, trickles | 2–12 kHz | Fine spray, foam hiss, close bubbles, small rock-pool trickles | `WATRSpray`, `WATRFizz`, `WATRBubl`, `WATRDrip` |
| Air / Space | Coastal scale, shore reflections, brief gusts | 300 Hz–6 kHz (band-limited returns) | Distant coastal beds, cove reflections, short transition gusts | `WATRSurf`, `AMBUndwtr` |

### Layer Count and Channel Rules

- **Broadband cap:** keep simultaneous continuous broadband water layers to 2–3 (Murch's Law of Two-and-a-half). Beyond three overlapping broadband beds, textures collapse into undifferentiated static.
- **Total active budget:**
  - **Web interactive scenes:** 2–3 simultaneous layers max (1 wide bed + 1 motion-reactive wash + 1 sparse randomized one-shot pool).
  - **Game scenes:** 3–4 simultaneous active water layers across 2D beds and prioritized 3D emitters; automate which layer leads.
- **Wind discipline:** omit heavy continuous wind beds over active open surf where wind and surf collide in the same broadband region; reserve heavy gusts for land transitions and use a soft, restrained air/wind layer to balance smooth water ribbon during airborne foiling or high-speed glide.
- **Scale pairing:** layer small-scale recordings (small waves, light streams, close trickles) beside large surf or waterfall beds so distinct liquid transients stay readable.
- **Pitching down:** choose 96–192 kHz recordings when pitching down for large-scale mass so upper liquid detail survives the shift.
- **Vessel separation:** keep hull creaks, wood groans, and mechanical rattles on separate tracks from water beds.
- **Channel format:** use 2D stereo for non-directional open-sea and enveloping underwater beds; use mono for 3D localized splashes, hull laps, bow wakes, and point waterfalls.

## 2. Perspective and Surface Transitions

Differentiate close contact, wider sea, and submerged audio explicitly across bandwidth, transients, stereo width, and space (following Tormod Ringnes's multi-perspective separation on *Young Woman and the Sea*).

| Parameter | Close Contact (0–1.5 m) | Wider Sea (5 m to horizon) | Submerged (underwater) |
| --- | --- | --- | --- |
| High frequencies | Full detail above 5 kHz; crisp droplets and foam crackle | Progressive air-absorption roll-off with distance | Heavy LPF on surface bus: 250–800 Hz for world SFX, 500–1500 Hz for music/hybrid snapshots |
| Transients | Sharp, dry, isolated onsets (laps, drips, entries) | Blurred transients merging into steady wash | Rounded low-frequency thumps for distant impacts; crisp close bubbles from wide-band hydrophones |
| Stereo width | Mono or tight stereo for precise localization | Wide 2D stereo bed with opposite-side shore/rock reflections | Narrowed center image for muffled surface bus; wide enveloping submerged bed and close bubbles |
| Space / reverb | Minimal dry room; exclude indoor pool decay outdoors | Pre-fader band-limited reverb and early coastal slap | Dense, dark reverb with strong high-frequency damping |

### Above-Water Distance and Underwater Routing

- **Distance scaling:** couple level attenuation (~6 dB per doubling of distance), air-absorption LPF, and wet reverb send under one distance rule. Crossfade close-miked assets into genuinely distant recordings when memory permits.
- **Two-bus underwater routing:** route above-water diegetic SFX through a parent surface bus (`World_Surface`) modulated by `Depth`/`Underwater` (24 dB/oct LPF at 300–800 Hz, Q 1.0–3.0). Route `Underwater_Bed` and UI buses around that filter so pressure rumble and close bubbles stay alive.
- **Depth scaling:** keep shallow zones brighter with active bubbles; shift deeper zones toward low pressure rumble and sparse, pitched-down bubbles.
- **Full-range sources:** keep source files full-range on disk and apply underwater low-pass filtering live on the bus so mix balance stays recoverable.
- **Hydrophones:** sound travels ~4x faster in water, making single-hydrophone pass-bys brief. Blend thin piezo hydrophones with pitched-down high-rate air recordings for body; use wide-band hydrophones for crisp bubble texture over a deep bed.

### Crossing the Surface Plane (4 Steps)

Anchor the surface trigger to camera or listener head height:

1. Trigger a dry, wide-stereo entry crack or splash just before head submersion.
2. Sweep the surface bus LPF down to 300–800 Hz over `0.2–0.5 s` (longer for a slow sink) and attenuate the surface bus by `4–6 dB`.
3. Fade in a stereo submerged rush plus rising bubble-fizz tail that decays as turbulence settles.
4. On surfacing, sweep the LPF open faster than entry (`0.15–0.3 s`), trigger an exit splash with water-runoff drips (`WATRDrip`), and restore above-water ambience.

## 3. Motion, RTPCs, and Hydrofoiling

Drive vessel, board, and swimmer layers from four core normalized telemetry parameters: `Speed` (`0–1`), `Acceleration`/`WaveImpact` (impulse), `Heel`/`TurnRate` (`-1..+1`), and `WaveHeight` (`0–1`).

| Layer | Playback | Gain vs `Speed` | Filter vs `Speed` | Pitch vs `Speed` |
| --- | --- | --- | --- | --- |
| Idle hull lap | Blend Track 1 + random one-shots | Full at `0.0`; sine fade-out `0.1–0.35` | Flat or gentle LPF 4–6 kHz | `0` cents (keep discrete slaps unpitched) |
| Low-speed displacement wash | Blend Track 2 (steady loop) | Constant-power fade-in `0.05–0.25`; fade-out `0.45–0.75` | Log LPF opening ~600 Hz to 3 kHz | `-100` to `+150` cents max |
| High-speed bow wash / wake | Blend Track 3 (dense churn) | Exponential or S-curve rise `0.35–1.0` | HPF rises 60 to 140 Hz across overlap; LPF opens to 10–14 kHz | `-150` to `+200` cents max |
| Bow spray / hiss | Blend Track 4 (HPF >1.5 kHz) | Exponential rise above `0.5`, scaled by `TurnRate` | HPF/BPF 1.5–2 kHz opening upward | `0` to `+100` cents or slow random filter drift |
| Hull slap / wave slam | Random one-shots gated by impact | Velocity-scaled log gain; silent below threshold | LPF opens with impact velocity | Random `+/-100` cents; lower on heavier hits |

### RTPC Discipline

- Use **Sine (Constant Power)** curves on blend crossfades to keep midpoint loudness flat.
- Use **Logarithmic** curves for low-speed wash (immediate departure feel) and **Exponential** curves for high-speed spray (emerges near top speed).
- Smooth raw physics RTPCs with slew-rate or time-filtered interpolation and distinct per-layer attack/release rates to prevent zipper noise.
- Gate moving-water loops off at rest so idle craft consume zero moving voices.
- **Acceleration surge:** briefly boost bow wash (`+2` to `+4 dB`) and open its LPF faster on positive acceleration.
- **Deceleration release:** drop high-frequency spray quickly while holding a longer release tail on mid/low stern wake so momentum settles naturally.
- **Cruise headroom:** keep steady cruise wash quiet and stationary so directional carve and turn dynamics read clearly above it; exclude continuous waterfall-like broadband masking and repeating foreground gulps from the cruise bed.
- **Turning, bank change, and heading settle:** tie stronger cutting, rail-load, and pressure gestures to **change of bank or direction** (turn initiation, edge swap, and reversal) while letting a **sustained heading settle** smoothly back into the steady glide bed once bank angle stabilizes.

### Hydrofoiling Acoustics (`RideHeight` / `FoilState`)

1. **Displacement (hull wetted):** full hull slap, low-frequency bow wash, and broadband wake.
2. **Transition / lift-off:** surface-drag noise peaks right before hull clearance while tonal foil harmonics climb in pitch.
3. **Foiling (hull airborne):** fade hull slap, heavy bow wash, and broad hull spray out abruptly as wetted hull area drops to zero. Balance the smooth water-cutting ribbon with a soft air/wind layer, keep steady cruise wash quiet so carve and bank-change pressure gestures stand out, let sustained headings settle, and exclude continuous waterfall masking or repeating foreground gulps. Foreground three elements:
   - Narrow-band foil hum or singing whistle rising in pitch and level with speed.
   - Tight, high-frequency cutting ribbon and strut spray confined to thin struts and rudder, surging on bank/direction changes and settling on steady headings.
   - Soft apparent air/wind across hull and rig balanced cleanly against the water ribbon.
4. **Ventilation / touchdown:** sudden aeration hiss as air draws down the strut, followed by a heavy hull impact slap and immediate return of displacement wash.

## 4. Seamless Looping and Repetition Control

- **Loop length:** `20–30 s` minimum for standalone beds (`1–3 min` for static beds without scattering); restrict `8–12 s` loops to multi-layer asynchronous systems.
- **Source preparation:** choose the most spectrally homogeneous stretch. Excise every distinct splash, heavy wave crash, resonant gurgle, or voice/bird before looping; move usable excised events into a randomized one-shot scatter pool.
- **Split-and-swap construction:** take a steady segment several seconds longer than target duration, cut at a quiet midpoint, swap halves so the original start and end overlap in the center, and apply an **equal-power (sine/cosine) crossfade** (`0.5–1.5 s` for steady foam/flow; `2–5 s` for rolling surf/swells). Avoid linear fades (3 dB midpoint dip) and raw zero-crossing cuts (slope clicks and texture jumps).
- **Seam verification:** check `loop_seam` via `sound-library inspect` and verify boundary sample jump sits well below `1.0x` the 99th-percentile internal step (target `<=0.25x`). Avoid double-crossfading: leave `--bake-loops` off when the consumer engine applies its own equal-power crossfade on load.
- **State alignment:** derive switched variants (open surface vs muffled/underwater) from identical source lengths and loop points so swells remain sample-aligned across transitions.
- **Long-term variety:** stack 2–3 band-separated loops of coprime lengths (e.g. `35 s` low + `25 s` mid + `19 s` high), randomize start offsets, apply light detuning (`+/-50..150` cents) on stacked voices, scatter one-shots with randomized delay/pitch/gain/pan, and use non-periodic modulation drift.

## 5. Mixing Around Music and Dialogue

- **Low-end clearance:** high-pass continuous water beds at `100–200 Hz` whenever bass instruments, percussion, or low SFX carry the bottom end.
- **Score-led moments:** carve conflicting mid/high bands out of water during dense score passages while keeping one clear liquid signature (low swell, isolated laps, or clean bubbles). Strip flat white-noise layers under dense orchestral score.
- **Stereo center:** widen continuous surf and coastal reflections across L/R to leave the center open for dialogue and mono bass. High-pass and damp reverb returns after the reverb processor.
- **Multiband sidechaining:** duck only the overlapping band (e.g. `500 Hz–4 kHz` for speech, `40–150 Hz` for bass) with dynamic EQ or multiband compression to prevent wideband pumping.
- **Dynamic contrast:** dip continuous beds ahead of major wave crashes or dives so impacts land with headroom.
- **Prevent motor/engine artifacts:** keep loops `>=20 s` (never `<6 s`), randomize LFO and grain intervals, cap upward pitch-shifting on cyclic wakes near `+200` cents, and pick engine-free source takes.

## 6. Automated Triage Proxies and Failure Fixes

Use `sound-library inspect` measurements to shortlist before native audio auditioning:

| Metric | Triage Rule |
| --- | --- |
| True Peak | Reject above `-1.0 dBTP` or clipped transients |
| Stereo Correlation / Mono Compat | Accept `+0.2..+1.0` for stereo beds, `+0.6..+1.0` for point impacts; reject sustained negative correlation or `>3 dB` L/R skew |
| Sub-80 Hz Rumble | Apply 20 Hz HPF; permit heavy `<80 Hz` energy in Sub, Underwater, and Surf; flag `>15%` sub-80 Hz energy in Spray/Lap/Brook takes as wind, traffic, or handling noise |

| Role | Spectral Centroid | Crest Factor | LRA (`>=60 s`) | Onset Density |
| --- | --- | --- | --- | --- |
| Sub / Deep Underwater | 60–300 Hz | 8–14 dB | 1–4 LU | `<0.5 / s` |
| Body / Surf Roll | 250–900 Hz | 10–16 dB | 4–10 LU (surging), 1–3 LU (steady) | 0.2–1.5 / s |
| Movement / Steady Wash | 600–2200 Hz | 10–15 dB | 0.5–3 LU | 1–4 / s |
| Contact / Impact / Splash | 800–3500 Hz | 16–26 dB | N/A | Single peak |
| Spray / Fizz / Bubbles | 2500–7000 Hz | 12–20 dB | 1–4 LU | 5–20+ / s |

### Quick Failure-Mode Fixes

| Symptom | Fix |
| --- | --- |
| Flat white noise | Mute redundant broadband beds (max 2–3); separate by frequency band; add close-miked bubbles, laps, or smaller-scale waves |
| Motor or engine chug | Extend loop to `>=20 s` or stack coprime lengths; randomize modulation rates; keep upward pitch `<= +200` cents; swap out engine bleed |
| Masks music or speech | HPF bed at `100–200 Hz`; duck only the conflicting band via multiband/dynamic EQ; widen surf out of center |
| Loop click or pulse | Rebuild via split-and-swap with equal-power `2–5 s` crossfade; excise protruding splashes into a one-shot scatterer; verify no doubled crossfade |
| Empty underwater | Restore full-range surface sources; LPF surface bus at `300–800 Hz`; add dedicated submerged rumble + bubble bed |
| Indoor pool ring outdoors | Replace with open-air exterior recordings or tight dry foley |
| Foiling craft sounds stuck in water | Crossfade hull wash/slap out via `RideHeight`; bring in foil hum, tight strut ribbon, and a soft air/wind layer |
| Cruise wash masks carves or repeats foreground gulps | Lower steady cruise wash; pick a stationary bed with low `BedStationarity` spread; move gulps to sparse one-shots; drive cut/pressure bursts from change of bank/direction so sustained headings settle |
