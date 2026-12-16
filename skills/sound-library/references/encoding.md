# Game Audio Encoding Reference

Practical encoding guide for `sound-library` exports across web games and native game engines.

## 1. Web Games (`decodeAudioData` vs. Streaming)

`AudioContext.decodeAudioData()` always expands compressed audio into uncompressed 32-bit float PCM in RAM (`seconds × channels × sampleRate × 4` bytes). Codec compression shrinks download size; decoded RAM depends strictly on duration, channel count, and sample rate. Track **retained float32 PCM** (decoded `AudioBuffer` residency held for live playback) separately from **temporary decode scratch memory** (short-lived encoded bytes and decoder buffers released after `decodeAudioData()` completes).

Verified Web Audio field budget: combining mono localized one-shots with 12/16/24 kHz filtered or submerged beds keeps 25+ live assets under **19 MiB** of retained float32 PCM.

| Role | Format | Bitrate | Sample Rate & Channels | Playback Path |
|---|---|---|---|---|
| **Modern web (best size/quality)** | Opus in `.webm` (`--format webm-opus`; Safari 17.4+, Chrome, Firefox) | 128 kbps stereo / 80 kbps mono (`sl-mix` default) | 48 kHz required by `webm-opus`; stereo beds, mono localized SFX | `decodeAudioData` (loops ≤ 20 s & one-shots) or `<audio>` stream (long beds) |
| **Universal web baseline** | AAC-LC in `.m4a` (`-movflags +faststart`) | 160–256 kbps (up to 384 kbps for dense broadband water) | 48 kHz bright layers; 12/16/24 kHz deep submerged/swell | `decodeAudioData` (every browser incl. older Safari/iOS) |
| **Ultra-short UI / zero-delay SFX (< 1 s)** | 24-bit PCM `.wav` (`--format wav`; or transcode to 16-bit if needed) | Uncompressed | 48 kHz mono | `decodeAudioData` (zero encoder priming delay) |
| **Multi-minute unlooped ambience / music** | Opus `.webm` or AAC `.m4a` | 96–160 kbps | 48 kHz stereo | `<audio>` → `MediaElementAudioSourceNode` (flat ~2–4 MiB RAM) |

### Web Looping, Resampling & Budget Rules
- Never wrap a lossy file (AAC/Opus/MP3) at file EOF; encoder priming/trailing padding causes clicks or hiccups across Safari and Chrome. Export unbaked lead-in loops with explicit `loop_start`, `loop_end`, and `crossfade_frames` so the engine applies one equal-power crossfade inside decoded sample bounds.
- Convert manifest `loop_start`, `loop_end`, and `crossfade_frames` from manifest source frames to the actual decoded `AudioBuffer.sampleRate` (`Math.round(frames * decodedRate / sourceRate)`), allowing a **1-frame rounding tolerance** when checking loop bounds and crossfade windows after browser resampling.
- Export localized one-shots (`contact`, `spray`, `splash`, footsteps) in **mono** (50% less RAM & cleaner 3D panning) and keep stereo for enveloping beds using per-layer `export_channels`.
- Drop heavily low-passed or submerged beds to **12, 16, or 24 kHz** using per-layer `export_sample_rate` (50–75% less retained float32 PCM when decoded at native rate via a matching-rate `OfflineAudioContext` or native engine; note that a 48 kHz `AudioContext.decodeAudioData()` resamples decoded buffers back to the context rate while still keeping download size smaller); keep bright spray and blade layers at **48 kHz**.
- Select `--format webm-opus` when targeting Opus `.webm` web bundles, and run `sound-library validate-export` on every exported bundle to verify re-decoded ceilings, sample rates, channel counts, and loop metadata.
- Avoid MP3 (priming gaps, lower efficiency) and Ogg Vorbis (rejected by Safari `decodeAudioData()`).

## 2. Native Engines & Middleware (Unity, Unreal, Godot, Wwise, FMOD)

Always export **uncompressed 24-bit 48 kHz PCM `.wav`** from `sound-library export run --format wav` so the target engine performs one single compression pass with zero lossy-to-lossy generation loss:

- **< 1 s frequent SFX (UI, clicks, footsteps):** PCM or ADPCM / FADPCM (Decompress on Load) — zero/minimal CPU decode overhead.
- **1–10 s general SFX:** Ogg Vorbis (quality 70–85%) or platform ADPCM/FADPCM on tight mobile CPU budgets (avoid ADPCM on smooth pads/water tails where quantization grain shows).
- **> 10 s ambiences, music, dialogue:** WEM Opus (Wwise) or Ogg Vorbis set to **Streaming** (keeps RAM flat).
