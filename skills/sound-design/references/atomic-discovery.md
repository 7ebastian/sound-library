# Atomic discovery and fusion

## Match one property at a time

Isolate the useful fragment of a local reference. A mouth sketch can supply rhythm, a paper drag can supply grain, and a cupboard thump can supply weight. Cut the sketch tight enough that room tone and silence have little influence. Keep a literal take as a control.

Read the [CLI contract](../../sound-library/references/cli.md) before searching. With `--no-semantic`, similarity ranks measured acoustics. Leave category, library and text filters open. Run one focus per pass on the same target. Substitute the actual local file path.

```bash
sound-library similar --file "Inputs/Sketch.wav" --no-semantic --focus texture
sound-library similar --file "Inputs/Sketch.wav" --no-semantic --focus rhythm
sound-library similar --file "Inputs/Sketch.wav" --no-semantic --focus spectral-balance
```

For a catalog target, replace `--file <PATH>` with `--region <KEY>`. Each focus weights a family of measurements. Test texture hits for grain, rhythm hits for spacing and spectral hits for weight by ear. A match can still have the wrong contour, pitch or perspective.

Compare across unrelated source families with labels hidden. Try ice for a latch, a slowed mud vent for mass, dry leaves for spray, or a bowed string for a lingering voice. Reveal provenance after listening. Keep the surprising take only if its useful property survives the edit and the original object recedes.

## Fuse a hard contact

Try this four-part edit for a heavy panel seating in a groove. Times are starting offsets relative to the perceived contact at `t = 0`. Set them after pitch, rate and latency changes.

| Atom | Cut and align | Test |
| --- | --- | --- |
| Attack | Place the first audible ice snap at zero. Keep one sharp front edge. | One readable contact at low level |
| Body | Fade past the vent's own click. Start its pressure under the snap and try a broad crest 10–35 ms later. | Weight follows the snap without a second hit |
| Friction | Run a leaf drag into the contact from about −80 ms. Bend its gain with resistance and close it just after the stop. | Motion ends where the panel seats |
| Resonance | Fade in the string after its bow attack, under the body. Feed the group to the same room and let one audible decay remain. | The panel rings in the scene's space |

Trim conflicting baked rooms. Give the atoms a shared position, motion and force envelope while retaining their different decays. For a soft event, lead with the rise of the body and feather the transient. Check in mono and against picture. If two causes emerge, mute atoms in turn, trim the competing onset and nudge by a few milliseconds. For correlated low layers compare polarity, timing and each layer alone. Give one layer the bass if the weight fluctuates. Keep the smallest combination that reads as one object.

## Change the clock before resampling

Use original frames. For a shift of `s` semitones, speed `r = 2^(s/12)`. Interpret the frames at `source rate × r` in memory, then band-limit and resample once to the mix rate as needed. Duration becomes `original duration / r`. Re-mark the audible onset and loop points on the result.

- 96 kHz at half speed (−12 st) and 192 kHz at quarter speed (−24 st) both yield a 48 kHz clock. A 96 kHz take at quarter speed yields 24 kHz, with a 12 kHz Nyquist limit. Filter directly with `--min-sample-rate 96000` or `--min-sample-rate 192000` on `sound-library query` or `similar`.
- Resolve full-rate original paths by joining `rel_path` from `sound-library inspect` onto the matching library `root` in `~/.config/sound-library/config.toml`. For offline Python DSP, the worker virtual environment (`$UV_PROJECT_ENVIRONMENT/bin/python`, defaulting to `~/Library/Caches/sound-library/worker-venv/bin/python` on macOS or `~/.cache/sound-library/worker-venv/bin/python` on Linux) ships `numpy`, `soundfile` and `torch` (use pure NumPy or FFmpeg filters without `scipy`).
- Inspect the actual source spectrum. A mic chain rolling off at 20 kHz leaves roughly 5 kHz of useful top at quarter speed. Listen for shifted noise, whistles and weak attacks. Compare at matched level with a less extreme shift or a clean attack added back.

## Disperse a partial into a reflection

Take a sustained vowel or whistle. Keep the dry onset intact. On a parallel send, window overlapping frames, retain each bin's magnitude and vary phase with a recorded seed. Use real inverse transforms with real DC and Nyquist bins. Start with a Hann window and quarter-window hop, apply a synthesis window and normalize overlap by the summed window products. Pad the edges and trim back to the timeline.

With phase changes disabled, subtract the dry source from the reconstructed signal and check for numerical noise alone. Then try a short window for motion and a longer one for pitch detail. Longer windows can smear energy ahead of the cue. Gate the return to the intended entrance, listen for flutter or metallic grain, and compare stereo and mono. Start with shared phase offsets across channels to preserve interchannel differences per bin. Document window, hop, seed and wet level. Use dispersion in an offline render when the recipe lacks that operation.

## Hand off the crate

For a separate collector and composer, put listening copies in `Inputs/Crate/`. In `Inputs/Crate Manifest.json` map each ID to role, original path and hash, region key where available, source rate and channels, source frame bounds, heard interval, candidate edit and reason. Keep observed properties separate from proposed treatments. Include a clean control and a contrasting substitution where available. Attach bed stability evidence and flag unheard intervals. Treat an excerpt verdict as evidence for that interval alone. Render from the identified originals.

```json
{
  "title": "Scene or Cue Crate",
  "target_duration_s": 180.0,
  "candidates": [
    {
      "id": "01",
      "family": "canopy",
      "role": "background_bed",
      "library": "wind-in-trees",
      "rel_path": "relative/path.wav",
      "abs_source_path": "/path/to/sound-libraries/wind-in-trees/source.wav",
      "content_hash": "blake3-hex",
      "region_key": "hash:w:0-960000",
      "source_sample_rate": 96000,
      "source_channels": 2,
      "source_frames": [0, 960000],
      "audition_excerpt_path": "Inputs/Crate/01 Canopy - Source.wav",
      "heard_interval_s": [30.0, 38.0],
      "stationarity": { "score": 0.98, "peak_to_median_db": 2.4, "salient_spike_count": 0 },
      "observed": "Steady dry leaf rustle, wide stereo.",
      "proposed_treatment": "Uninterrupted 180 s span, HPF 120 Hz.",
      "unheard_intervals_flagged": true
    }
  ]
}
```
