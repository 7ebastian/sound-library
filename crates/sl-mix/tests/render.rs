//! Recipes, rendering and export, proven against a temporary library that
//! the tests write themselves. Nothing here reads the real configuration,
//! catalog or recordings.

use serde_json::Value;
use sl_catalog::{scan_library, Catalog, Control, JournalMode, Progress, ScanOptions};
use sl_core::{Config, JournalPref, LibraryConfig};
use sl_dsp::wav::{wav_bytes, SampleFormat, WavSpec};
use sl_mix::{
    activate, export, predict_seam, render, validate_export, Breakpoint, CatalogSources, ExportOptions, Fade,
    FadeShape, Format, Layer, LayerChange, LayerKind, LayerRef, LoopPoints, Manifest, MixError, Op, Recipe,
    RenderOptions, RenderReport, Source, Store, Trim,
};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

// ---- fixtures -------------------------------------------------------------

struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 40) as f32 / (1u64 << 23) as f32) - 1.0
    }
}

/// Stereo noise with independent channels that swells gently across its
/// length, so its end is louder than its start while staying near the
/// nominal RMS level.
fn wash(seed: u64, rate: u32, seconds: f64, amp: f32) -> Vec<f32> {
    let mut rng = Lcg(seed.wrapping_mul(2654435761).wrapping_add(17));
    let frames = (seconds * rate as f64) as usize;
    (0..frames * 2).map(|i| rng.next() * amp * (0.85 + 0.15 * (i / 2) as f32 / frames as f32)).collect()
}

/// Steady mono noise.
fn hiss(seed: u64, rate: u32, seconds: f64, amp: f32) -> Vec<f32> {
    let mut rng = Lcg(seed.wrapping_mul(2654435761).wrapping_add(17));
    (0..(seconds * rate as f64) as usize).map(|_| rng.next() * amp).collect()
}

/// A mono noise burst with an exponential tail after 50 ms of silence.
fn burst(seed: u64, rate: u32, seconds: f64) -> Vec<f32> {
    let mut rng = Lcg(seed + 99);
    let lead = rate as usize / 20;
    (0..(seconds * rate as f64) as usize)
        .map(|i| {
            if i < lead {
                0.0
            } else {
                rng.next() * 0.7 * (-((i - lead) as f32 / rate as f32) / 0.08).exp()
            }
        })
        .collect()
}

/// Mono silence with a 2 ms raised-cosine pulse centred on each time.
fn pulses(rate: u32, seconds: f64, times: &[f64]) -> Vec<f32> {
    let mut out = vec![0.0f32; (seconds * rate as f64) as usize];
    let half = rate as f64 * 0.001;
    for t in times {
        let centre = t * rate as f64;
        for i in (centre - half).ceil() as usize..=(centre + half).floor() as usize {
            let x = (i as f64 - centre) / half;
            out[i] = (0.8 * (0.5 + 0.5 * (std::f64::consts::PI * x).cos())) as f32;
        }
    }
    out
}

struct Bench {
    dir: tempfile::TempDir,
    library: PathBuf,
    config: Config,
    catalog: Catalog,
}

impl Bench {
    fn new() -> Bench {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("Sound Library").join("Fixture Pack");
        std::fs::create_dir_all(&library).unwrap();
        let config = Config {
            data_root: dir.path().join("data"),
            data_volume: None,
            ledger_path: dir.path().join("ledger.sqlite"),
            journal_mode: JournalPref::Wal,
            image_cache_mib: 4,
            worker_socket: None,
            worker_program: None,
            libraries: vec![LibraryConfig {
                id: "fixture".into(),
                name: Some("Fixture Pack".into()),
                root: library.clone(),
                sheet: None,
            }],
        };
        std::fs::create_dir_all(config.catalog_dir()).unwrap();
        let catalog = Catalog::open(&config.catalog_path(), JournalMode::Wal).unwrap();
        Bench { dir, library, config, catalog }
    }

    fn add(&self, name: &str, rate: u32, channels: u16, samples: &[f32]) {
        let spec = WavSpec { sample_rate: rate, channels, format: SampleFormat::Pcm24 };
        std::fs::write(self.library.join(name), wav_bytes(spec, samples, &[])).unwrap();
    }

    fn scan(&mut self, verify: bool) {
        let opts = ScanOptions { threads: 2, batch_size: 4, verify };
        let lib = self.config.libraries[0].clone();
        scan_library(&mut self.catalog, &lib, &self.config.libraries, &opts, &mut |_p: &Progress| Control::Continue)
            .unwrap();
    }

    fn hash(&self, name: &str) -> String {
        self.catalog.file_by_path("fixture", name).unwrap().unwrap().content_hash.unwrap()
    }

    fn sources(&self) -> CatalogSources<'_> {
        CatalogSources { catalog: &self.catalog, config: &self.config }
    }

    fn store(&self, name: &str) -> Store {
        Store::new(self.dir.path().join("Consumer").join("Working").join(name))
    }

    /// A layer cut from `seconds` of a fixture, starting `from` seconds in.
    fn layer(&self, role: &str, variant: u32, kind: LayerKind, file: &str, rate: u32, from: f64, seconds: f64) -> Layer {
        let start = (from * rate as f64) as u64;
        Layer {
            role: role.into(),
            variant,
            kind,
            source: Source {
                hash: self.hash(file),
                sample_rate: rate,
                start_frame: start,
                end_frame: start + (seconds * rate as f64) as u64,
            },
            trim: Trim::default(),
            loop_points: None,
            fade_in: Fade::default(),
            fade_out: Fade::default(),
            gain_db: 0.0,
            offset_frames: 0,
            process: vec![],
            export_channels: None,
            export_sample_rate: None,
            intent: None,
            optional: false,
        }
    }

    /// A loop layer with a 0.1 s lead-in and crossfade over `seconds` of source.
    fn loop_layer(&self, role: &str, file: &str, rate: u32, seconds: f64) -> Layer {
        let mut layer = self.layer(role, 0, LayerKind::Loop, file, rate, 0.1, seconds);
        layer.loop_points =
            Some(LoopPoints { start: 4_800, end: (seconds * 48_000.0) as u64, crossfade_frames: 4_800 });
        layer
    }
}

/// A wake with a wash loop at 96 kHz and two spray variants at 48 kHz.
fn wake(bench: &mut Bench) -> Recipe {
    bench.add("Wash A.wav", 96_000, 2, &wash(1, 96_000, 4.0, 0.2));
    bench.add("Wash B.wav", 96_000, 2, &wash(2, 96_000, 4.0, 0.1));
    bench.add("Spray A.wav", 48_000, 1, &burst(3, 48_000, 1.0));
    bench.add("Spray B.wav", 48_000, 1, &burst(4, 48_000, 1.0));
    bench.scan(false);
    let wash = bench.loop_layer("wake-wash", "Wash A.wav", 96_000, 3.0);
    let mut one = bench.layer("spray", 1, LayerKind::Oneshot, "Spray A.wav", 48_000, 0.0, 0.5);
    one.fade_out = Fade { frames: 2_400, shape: FadeShape::EqualPower };
    let mut two = one.clone();
    two.variant = 2;
    two.process = vec![Op::Vary { pitch_cents: 80.0, gain_db: 2.0 }];
    Recipe::create("wake", 7, vec![wash, one, two]).unwrap()
}

fn stem<'a>(report: &'a RenderReport, role: &str, variant: u32) -> &'a sl_mix::StemReport {
    report.stems.iter().find(|s| s.role == role && s.variant == variant).unwrap()
}

fn read_wav(path: &Path) -> Vec<f32> {
    sl_dsp::decode_file(path).unwrap().samples
}

fn listing(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()
}

fn rms_db(samples: &[f32]) -> f64 {
    10.0 * (samples.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / samples.len() as f64).log10()
}

fn peak_db(samples: &[f32]) -> f64 {
    20.0 * samples.iter().fold(0.0f64, |m, v| m.max(v.abs() as f64)).log10()
}

/// Decode with ffmpeg, independently of the exporter, to interleaved stereo.
fn ffmpeg_decode(path: &Path) -> Vec<f32> {
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-f", "f32le", "-c:a", "pcm_f32le", "-ac", "2", "-"])
        .output()
        .expect("ffmpeg is needed for the export tests");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    out.stdout.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()
}

// ---- rendering ------------------------------------------------------------

#[test]
fn rendering_a_recipe_twice_gives_identical_pcm() {
    let mut bench = Bench::new();
    bench.add("Wash A.wav", 96_000, 2, &wash(1, 96_000, 4.0, 0.2));
    bench.add("Spray A.wav", 48_000, 1, &burst(3, 48_000, 1.0));
    bench.scan(false);

    // Every processing step, a seeded variation and both fade shapes.
    let mut loop_layer = bench.layer("wake-wash", 0, LayerKind::Loop, "Wash A.wav", 96_000, 0.1, 3.0);
    loop_layer.process = vec![
        Op::Reverse,
        Op::Varispeed { semitones: -2.0 },
        Op::Vary { pitch_cents: 30.0, gain_db: 1.5 },
        Op::Highpass { hz: 120.0 },
        Op::Lowpass { hz: 9_000.0 },
        Op::LowShelf { hz: 300.0, gain_db: -3.0 },
        Op::HighShelf { hz: 5_000.0, gain_db: 2.0 },
        Op::Automation { points: vec![Breakpoint { frame: 0, db: -6.0 }, Breakpoint { frame: 48_000, db: 0.0 }] },
    ];
    loop_layer.trim = Trim { start_frames: 100, end_frames: 200 };
    loop_layer.fade_in = Fade { frames: 480, shape: FadeShape::Cosine };
    loop_layer.gain_db = -3.0;
    loop_layer.loop_points = Some(LoopPoints { start: 9_600, end: 120_000, crossfade_frames: 4_800 });
    let mut spray = bench.layer("spray", 1, LayerKind::Oneshot, "Spray A.wav", 48_000, 0.0, 0.5);
    spray.process = vec![Op::Vary { pitch_cents: 80.0, gain_db: 2.0 }];
    spray.fade_out = Fade { frames: 2_400, shape: FadeShape::EqualPower };
    spray.offset_frames = 24_000;
    let recipe = Recipe::create("wake", 7, vec![loop_layer, spray]).unwrap();

    // Two empty stores, so both renders start from the sources.
    let (first_store, second_store) = (bench.store("first"), bench.store("second"));
    let opts = RenderOptions { master: true, preview_level_match: false };
    first_store.save_recipe(&recipe).unwrap();
    second_store.save_recipe(&recipe).unwrap();
    let first = render(&first_store, &recipe, &bench.sources(), &opts).unwrap();
    let second = render(&second_store, &recipe, &bench.sources(), &opts).unwrap();

    assert_eq!(first.stems.len(), 2);
    for (a, b) in first.stems.iter().zip(&second.stems) {
        assert!(!a.reused && !b.reused);
        assert_eq!(a.pcm_blake3, b.pcm_blake3, "{} digests differ", a.role);
        let (bytes_a, bytes_b) =
            (std::fs::read(first_store.path(&a.file)).unwrap(), std::fs::read(second_store.path(&b.file)).unwrap());
        assert_eq!(bytes_a, bytes_b, "{} stem files differ", a.role);
        // The digest is of the samples: a float WAV carries them after a 44 byte header.
        assert_eq!(blake3::hash(&bytes_a[44..]).to_hex().to_string(), a.pcm_blake3);
        assert_eq!(a.frames as usize * 2 * 4, bytes_a.len() - 44);
    }
    let (master_a, master_b) = (first.master.as_ref().unwrap(), second.master.as_ref().unwrap());
    assert_eq!(master_a.pcm_blake3, master_b.pcm_blake3);
    assert_eq!(
        std::fs::read(first_store.path(&master_a.file)).unwrap(),
        std::fs::read(second_store.path(&master_b.file)).unwrap()
    );

    // The steps did something: the variation moved the pitch, so the
    // rendered length differs from a plain render of the same source.
    assert_ne!(stem(&first, "spray", 1).frames, 24_000);
    assert_ne!(stem(&first, "wake-wash", 0).frames, 144_000);

    // A third render in the first store reuses the printed stems unchanged.
    let third = render(&first_store, &recipe, &bench.sources(), &opts).unwrap();
    for (a, c) in first.stems.iter().zip(&third.stems) {
        assert!(c.reused);
        assert_eq!((&a.pcm_blake3, &a.file), (&c.pcm_blake3, &c.file));
    }
    assert_eq!(third.master.unwrap().pcm_blake3, master_a.pcm_blake3);
}

#[test]
fn a_revision_takes_one_layer_from_another_recipe_and_records_its_parent() {
    let mut bench = Bench::new();
    let a = wake(&mut bench);
    // B has its own wash and its own spray.
    let mut b_wash = bench.loop_layer("wake-wash", "Wash B.wav", 96_000, 3.0);
    b_wash.gain_db = -2.0;
    let b_spray = bench.layer("spray", 1, LayerKind::Oneshot, "Spray B.wav", 48_000, 0.0, 0.5);
    let b = Recipe::create("wake", 7, vec![b_wash, b_spray]).unwrap();

    let store = bench.store("mix");
    store.save_recipe(&a).unwrap();
    store.save_recipe(&b).unwrap();
    let opts = RenderOptions::default();
    let rendered_a = render(&store, &a, &bench.sources(), &opts).unwrap();
    render(&store, &b, &bench.sources(), &opts).unwrap();

    // "Use B's wash, keep A's spray."
    let child = a.revise(&[LayerChange::Set(b.layer("wake-wash", 0).unwrap().clone())]).unwrap();
    store.save_recipe(&child).unwrap();

    assert_eq!(child.parent.as_deref(), Some(a.id.as_str()));
    assert_ne!(child.id, a.id);
    assert_eq!(child.layer("wake-wash", 0), b.layer("wake-wash", 0));
    assert_ne!(child.layer("wake-wash", 0), a.layer("wake-wash", 0));
    for variant in [1, 2] {
        assert_eq!(child.layer("spray", variant), a.layer("spray", variant), "spray {variant} must be untouched");
    }
    assert_eq!(child.layers.len(), a.layers.len());

    // The spray stems are the very files A printed; only the wash differs.
    let rendered_child = render(&store, &child, &bench.sources(), &opts).unwrap();
    for variant in [1, 2] {
        let (old, new) = (stem(&rendered_a, "spray", variant), stem(&rendered_child, "spray", variant));
        assert!(new.reused);
        assert_eq!((&old.file, &old.pcm_blake3), (&new.file, &new.pcm_blake3));
    }
    assert_ne!(stem(&rendered_child, "wake-wash", 0).pcm_blake3, stem(&rendered_a, "wake-wash", 0).pcm_blake3);

    // A change by value prints a new stem for that layer alone.
    let mut quieter = child.layer("wake-wash", 0).unwrap().clone();
    quieter.gain_db = -9.0;
    let grandchild = child.revise(&[LayerChange::Set(quieter)]).unwrap();
    store.save_recipe(&grandchild).unwrap();
    let rendered_grandchild = render(&store, &grandchild, &bench.sources(), &opts).unwrap();
    assert_eq!(grandchild.parent.as_deref(), Some(child.id.as_str()));
    assert!(!stem(&rendered_grandchild, "wake-wash", 0).reused);
    assert!(stem(&rendered_grandchild, "spray", 1).reused && stem(&rendered_grandchild, "spray", 2).reused);

    // Prior recipes and printed stems are all still there.
    let ids: Vec<String> = store.list_recipes().unwrap().into_iter().map(|r| r.id).collect();
    for recipe in [&a, &b, &child, &grandchild] {
        assert!(ids.contains(&recipe.id));
        assert_eq!(&store.load_recipe(&recipe.id).unwrap(), recipe);
    }
    for report in [&rendered_a, &rendered_child, &rendered_grandchild] {
        for s in &report.stems {
            assert!(store.path(&s.file).is_file(), "{} was not retained", s.file);
        }
    }

    // A revision that names a layer and changes nothing is refused.
    let same = a.revise(&[LayerChange::Set(a.layer("spray", 1).unwrap().clone())]);
    assert!(matches!(same, Err(MixError::Invalid(_))), "{same:?}");
}

#[test]
fn a_source_whose_bytes_changed_fails_and_names_the_source() {
    let mut bench = Bench::new();
    let before = wake(&mut bench);
    let store = bench.store("mix");
    store.save_recipe(&before).unwrap();
    let printed = render(&store, &before, &bench.sources(), &RenderOptions::default()).unwrap();

    // The recording is overwritten in place with different audio.
    bench.add("Wash A.wav", 96_000, 2, &wash(50, 96_000, 4.0, 0.2));

    // A layer that still has to be printed from it fails, naming the file.
    let mut louder = before.layer("wake-wash", 0).unwrap().clone();
    louder.gain_db = 3.0;
    let after = before.revise(&[LayerChange::Set(louder)]).unwrap();
    store.save_recipe(&after).unwrap();
    let err = render(&store, &after, &bench.sources(), &RenderOptions::default()).unwrap_err();
    match &err {
        MixError::SourceChanged { role, file, hash } => {
            assert_eq!(role, "wake-wash");
            assert_eq!(file, "Wash A.wav");
            assert_eq!(hash, &before.layer("wake-wash", 0).unwrap().source.hash);
        }
        other => panic!("expected a changed source, got {other:?}"),
    }
    assert!(err.to_string().contains("Wash A.wav"), "{err}");
    assert_eq!(err.code(), "source_changed");

    // The same holds once the catalog has seen the new bytes.
    bench.scan(true);
    let err = render(&store, &after, &bench.sources(), &RenderOptions::default()).unwrap_err();
    assert!(matches!(&err, MixError::SourceChanged { file, .. } if file == "Wash A.wav"), "{err:?}");

    // A hash the catalog never held is reported as missing, with the layer.
    let mut unknown = before.layer("spray", 1).unwrap().clone();
    unknown.source.hash = "0".repeat(64);
    let orphan = before.revise(&[LayerChange::Set(unknown)]).unwrap();
    let err = render(&store, &orphan, &bench.sources(), &RenderOptions::default()).unwrap_err();
    assert!(matches!(&err, MixError::SourceMissing { role, .. } if role == "spray"), "{err:?}");

    // Stems printed before the change are retained and still render.
    let again = render(&store, &before, &bench.sources(), &RenderOptions::default()).unwrap();
    for (old, new) in printed.stems.iter().zip(&again.stems) {
        assert!(new.reused);
        assert_eq!(old.pcm_blake3, new.pcm_blake3);
    }
}

#[test]
fn a_parent_still_renders_after_a_child_exists() {
    let mut bench = Bench::new();
    let parent = wake(&mut bench);
    let store = bench.store("mix");
    let recipe_file = store.save_recipe(&parent).unwrap();
    let recipe_bytes = std::fs::read(&recipe_file).unwrap();
    let opts = RenderOptions { master: true, preview_level_match: false };
    let first = render(&store, &parent, &bench.sources(), &opts).unwrap();

    let mut wash = parent.layer("wake-wash", 0).unwrap().clone();
    wash.process = vec![Op::Lowpass { hz: 4_000.0 }];
    let child = parent.revise(&[LayerChange::Set(wash)]).unwrap();
    store.save_recipe(&child).unwrap();
    let child_render = render(&store, &child, &bench.sources(), &opts).unwrap();
    assert_ne!(child_render.master.as_ref().unwrap().pcm_blake3, first.master.as_ref().unwrap().pcm_blake3);

    // The parent is unchanged on disk and renders to the same PCM, both from
    // its retained stems and from the sources in an empty store.
    assert_eq!(std::fs::read(&recipe_file).unwrap(), recipe_bytes);
    let loaded = store.load_recipe(&parent.id).unwrap();
    assert_eq!(loaded, parent);
    assert_eq!(loaded.parent, None);
    let again = render(&store, &loaded, &bench.sources(), &opts).unwrap();
    let fresh_store = bench.store("fresh");
    fresh_store.save_recipe(&loaded).unwrap();
    let fresh = render(&fresh_store, &loaded, &bench.sources(), &opts).unwrap();
    for report in [&again, &fresh] {
        assert_eq!(report.master.as_ref().unwrap().pcm_blake3, first.master.as_ref().unwrap().pcm_blake3);
        for (old, new) in first.stems.iter().zip(&report.stems) {
            assert_eq!(old.pcm_blake3, new.pcm_blake3);
        }
    }
    assert!(fresh.stems.iter().all(|s| !s.reused));
}

#[test]
fn loop_points_beyond_the_rendered_length_are_rejected() {
    let mut bench = Bench::new();
    bench.add("Wash A.wav", 96_000, 2, &wash(1, 96_000, 4.0, 0.2));
    bench.scan(false);
    // 3 s of source at 96 kHz renders to 144,000 frames.
    let good = bench.loop_layer("wake-wash", "Wash A.wav", 96_000, 3.0);
    assert_eq!(good.loop_points.unwrap().end, 144_000);
    let valid = Recipe::create("wake", 1, vec![good.clone()]).unwrap();

    let with = |points: LoopPoints| {
        let mut layer = good.clone();
        layer.loop_points = Some(points);
        layer
    };
    let refused = |points: LoopPoints, needle: &str| {
        let err = Recipe::create("wake", 1, vec![with(points)]).unwrap_err();
        assert!(matches!(err, MixError::Invalid(_)), "{err:?}");
        assert!(err.to_string().contains(needle), "{err} should mention {needle:?}");
    };
    refused(LoopPoints { start: 4_800, end: 144_001, crossfade_frames: 4_800 }, "beyond the rendered length");
    refused(LoopPoints { start: 4_800, end: 4_800, crossfade_frames: 0 }, "below loop end");
    refused(LoopPoints { start: 4_799, end: 144_000, crossfade_frames: 4_800 }, "lead-in");
    refused(LoopPoints { start: 100_000, end: 144_000, crossfade_frames: 44_001 }, "longer than");

    // A trim shortens the render, so the same points no longer fit.
    let mut trimmed = good.clone();
    trimmed.trim = Trim { start_frames: 0, end_frames: 1 };
    assert!(Recipe::create("wake", 1, vec![trimmed]).unwrap_err().to_string().contains("beyond the rendered length"));

    // A stored recipe that carries such points is refused by the renderer too.
    let mut forged = valid.clone();
    forged.layers[0].loop_points = Some(LoopPoints { start: 4_800, end: 150_000, crossfade_frames: 4_800 });
    forged.id = forged.compute_id();
    let store = bench.store("mix");
    store.save_recipe(&forged).unwrap();
    let err = render(&store, &forged, &bench.sources(), &RenderOptions::default()).unwrap_err();
    assert!(err.to_string().contains("beyond the rendered length"), "{err}");
    assert!(!store.path("stems").exists() || listing(&store.path("stems")).is_empty());

    // The valid loop renders and reports its seam.
    store.save_recipe(&valid).unwrap();
    let report = render(&store, &valid, &bench.sources(), &RenderOptions::default()).unwrap();
    let looped = stem(&report, "wake-wash", 0).loop_points.clone().unwrap();
    assert_eq!((looped.start, looped.end, looped.crossfade_frames), (4_800, 144_000, 4_800));
    let quality = looped.seam.quality.unwrap();
    assert!(quality > 0.8, "seam quality {quality}");
    assert!(looped.seam.wrap_step <= 4.0 * looped.seam.typical_step, "{:?}", looped.seam);
    assert!(looped.seam.crossfade_level_db.unwrap().abs() < 1.5, "{:?}", looped.seam);
}

#[test]
fn layers_from_48_and_96_khz_sources_stay_aligned() {
    let mut bench = Bench::new();
    let times = [0.25, 0.75];
    bench.add("Clicks 48.wav", 48_000, 1, &pulses(48_000, 1.0, &times));
    bench.add("Clicks 96.wav", 96_000, 1, &pulses(96_000, 1.0, &times));
    bench.scan(false);
    let slow = bench.layer("slow", 0, LayerKind::Oneshot, "Clicks 48.wav", 48_000, 0.0, 1.0);
    let fast = bench.layer("fast", 0, LayerKind::Oneshot, "Clicks 96.wav", 96_000, 0.0, 1.0);
    // Cut from the first pulse on, and placed where that pulse belongs.
    let mut late = bench.layer("late", 0, LayerKind::Oneshot, "Clicks 96.wav", 96_000, 0.2, 0.8);
    late.offset_frames = 9_600;
    let recipe = Recipe::create("clicks", 0, vec![slow, fast, late]).unwrap();
    let store = bench.store("mix");
    store.save_recipe(&recipe).unwrap();
    let report =
        render(&store, &recipe, &bench.sources(), &RenderOptions { master: true, preview_level_match: false })
            .unwrap();

    let left = |file: &str| -> Vec<f32> { read_wav(&store.path(file)).chunks_exact(2).map(|f| f[0]).collect() };
    let peak_in = |x: &[f32], range: std::ops::Range<usize>| -> (usize, f32) {
        range.map(|i| (i, x[i])).fold((0, 0.0), |best, (i, v)| if v > best.1 { (i, v) } else { best })
    };
    let slow_pcm = left(&stem(&report, "slow", 0).file);
    let fast_pcm = left(&stem(&report, "fast", 0).file);
    assert_eq!(slow_pcm.len(), 48_000);
    assert_eq!(fast_pcm.len(), 48_000);
    for expected in [12_000usize, 36_000] {
        for pcm in [&slow_pcm, &fast_pcm] {
            let (at, level) = peak_in(pcm, expected - 480..expected + 480);
            assert_eq!(at, expected);
            assert!((level - 0.8).abs() < 0.01, "pulse level {level}");
        }
    }
    // The two rates agree sample for sample, not just at the peaks.
    let worst = slow_pcm.iter().zip(&fast_pcm).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
    assert!(worst < 0.01, "48 and 96 kHz renders differ by {worst}");

    // In the sum the three layers land on the same frames.
    let master = left(&report.master.as_ref().unwrap().file);
    assert_eq!(master.len(), 48_000);
    for expected in [12_000usize, 36_000] {
        let (at, level) = peak_in(&master, expected - 480..expected + 480);
        assert_eq!(at, expected);
        assert!((level - 2.4).abs() < 0.03, "summed pulse level {level}");
    }
}

#[test]
fn a_level_matched_preview_leaves_the_production_render_alone() {
    let mut bench = Bench::new();
    let recipe = wake(&mut bench);
    let (plain_store, preview_store) = (bench.store("plain"), bench.store("preview"));
    let plain = render(
        &plain_store,
        &recipe,
        &bench.sources(),
        &RenderOptions { master: true, preview_level_match: false },
    )
    .unwrap();
    let matched = render(
        &preview_store,
        &recipe,
        &bench.sources(),
        &RenderOptions { master: true, preview_level_match: true },
    )
    .unwrap();

    assert!(plain.preview.is_none());
    for (a, b) in plain.stems.iter().zip(&matched.stems) {
        assert_eq!(a.pcm_blake3, b.pcm_blake3);
    }
    let (master, matched_master) = (plain.master.as_ref().unwrap(), matched.master.as_ref().unwrap());
    assert_eq!(master.pcm_blake3, matched_master.pcm_blake3);
    // The wash sits at about -18 dBFS RMS: the production master keeps that.
    assert!((master.rms_db.unwrap() + 18.0).abs() < 2.5, "{:?}", master.rms_db);

    let preview = matched.preview.as_ref().unwrap();
    assert_ne!(preview.file, matched_master.file);
    assert!(preview.gain_db.abs() > 1.0, "the preview should move the level, gain {}", preview.gain_db);
    let master_pcm = read_wav(&preview_store.path(&matched_master.file));
    let preview_pcm = read_wav(&preview_store.path(&preview.file));
    assert_eq!(master_pcm.len(), preview_pcm.len());
    let gain = 10f64.powf(preview.gain_db / 20.0) as f32;
    let worst = master_pcm.iter().zip(&preview_pcm).map(|(m, p)| (m * gain - p).abs()).fold(0.0, f32::max);
    assert!(worst < 1e-5, "the preview is the master times one gain, off by {worst}");
    let loudness = sl_dsp::measure(&preview_pcm, 2, 48_000).lufs_i.unwrap();
    assert!((loudness + 23.0).abs() < 0.3, "preview loudness {loudness}");
}

// ---- export ---------------------------------------------------------------

/// The consumer's manifest contract, checked without the exporter's types.
fn assert_contract(manifest: &Value, extension: &str) {
    assert_eq!(manifest["schema"], "sound-library.manifest/1");
    assert!(manifest["revision"].is_string());
    let mut seen = BTreeSet::new();
    let mut bytes = 0u64;
    for asset in manifest["assets"].as_array().unwrap() {
        let uint = |key: &str| asset[key].as_u64().unwrap_or_else(|| panic!("{key} missing in {asset}"));
        let file = asset["file"].as_str().unwrap();
        assert!(file.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')), "{file}");
        assert!(file.ends_with(extension), "{file}");
        assert!(file.contains(manifest["revision"].as_str().unwrap()), "{file} lacks the revision");
        assert_eq!(uint("sample_rate"), 48_000);
        assert!(matches!(uint("channels"), 1 | 2));
        assert!(uint("frames") > 0);
        assert!(uint("start_offset") < uint("frames"));
        assert!(asset["gain_db"].is_number());
        assert!(seen.insert((asset["role"].as_str().unwrap().to_string(), uint("variant"))));
        match asset["kind"].as_str().unwrap() {
            "loop" => {
                let (start, end, fade) = (uint("loop_start"), uint("loop_end"), uint("crossfade_frames"));
                assert!(fade <= start && start < end && end <= uint("frames"), "{asset}");
                assert!(fade <= end - start && uint("start_offset") < end, "{asset}");
            }
            "oneshot" => {
                for key in ["loop_start", "loop_end", "crossfade_frames"] {
                    assert!(asset.get(key).is_none(), "a oneshot carries {key}");
                }
            }
            other => panic!("kind {other}"),
        }
        bytes += uint("frames") * uint("channels") * 4;
    }
    assert!(bytes < 25_165_824);
}

fn strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => out.push(s.clone()),
        Value::Array(a) => a.iter().for_each(|v| strings(v, out)),
        Value::Object(o) => o.values().for_each(|v| strings(v, out)),
        _ => {}
    }
}

fn read_manifest(dir: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap()
}

fn manifest_files(manifest: &Value) -> BTreeSet<String> {
    let mut names: BTreeSet<String> =
        manifest["assets"].as_array().unwrap().iter().map(|a| a["file"].as_str().unwrap().to_string()).collect();
    names.insert("manifest.json".into());
    names
}

#[test]
fn the_export_folder_holds_only_derivatives_and_a_manifest_a_site_can_play() {
    let mut bench = Bench::new();
    let recipe = wake(&mut bench);
    let store = bench.store("mix");
    store.save_recipe(&recipe).unwrap();
    let rendered = render(&store, &recipe, &bench.sources(), &RenderOptions::default()).unwrap();
    let out = bench.dir.path().join("Consumer").join("src").join("sound");

    // Export needs printed stems and says so.
    let unprinted = bench.store("empty");
    unprinted.save_recipe(&recipe).unwrap();
    let err = export(&unprinted, &recipe, &out, &ExportOptions::default()).unwrap_err();
    assert!(matches!(err, MixError::NotRendered { .. }), "{err:?}");
    assert!(!out.exists());

    let report = export(&store, &recipe, &out, &ExportOptions::default()).unwrap();
    let manifest = read_manifest(&out);
    assert_contract(&manifest, ".m4a");
    assert_eq!(manifest["revision"], recipe.id.as_str());
    assert_eq!(report.revision, recipe.id);

    // Only the manifest and the files it names, and nothing that points
    // back at this machine.
    assert_eq!(listing(&out), manifest_files(&manifest));
    assert_eq!(listing(&out).len(), 4);
    let mut texts = Vec::new();
    strings(&manifest, &mut texts);
    assert!(
        texts.iter().all(|s| s == sl_mix::MANIFEST_SCHEMA || (!s.contains('/') && !s.contains('\\'))),
        "{texts:?}"
    );
    let private = bench.dir.path().to_string_lossy().into_owned();
    for name in listing(&out) {
        let bytes = std::fs::read(out.join(&name)).unwrap();
        for needle in [private.as_bytes(), b"/Users/".as_slice(), b"/Volumes/".as_slice()] {
            assert!(!bytes.windows(needle.len()).any(|w| w == needle), "{name} holds a local path");
        }
    }

    // Frames, loop points and levels describe the decoded files.
    let assets = manifest["assets"].as_array().unwrap();
    let asset = |role: &str, variant: u64| {
        assets.iter().find(|a| a["role"] == role && a["variant"] == variant).unwrap()
    };
    for a in assets {
        let decoded = ffmpeg_decode(&out.join(a["file"].as_str().unwrap()));
        assert_eq!(decoded.len() as u64 / 2, a["frames"].as_u64().unwrap(), "{}", a["file"]);
        let gain = a["gain_db"].as_f64().unwrap();
        if a["kind"] == "loop" {
            let body = &decoded
                [a["loop_start"].as_u64().unwrap() as usize * 2..a["loop_end"].as_u64().unwrap() as usize * 2];
            assert!((rms_db(body) + gain + 18.0).abs() < 0.1, "loop level {}", rms_db(body) + gain);
        } else {
            assert!((peak_db(&decoded) + gain + 12.0).abs() < 0.1, "oneshot peak {}", peak_db(&decoded) + gain);
        }
    }
    let wash = asset("wake-wash", 0);
    let printed = stem(&rendered, "wake-wash", 0);
    assert_eq!(wash["frames"].as_u64().unwrap(), printed.frames);
    assert_eq!(
        (wash["loop_start"].as_u64(), wash["loop_end"].as_u64(), wash["crossfade_frames"].as_u64()),
        (Some(4_800), Some(144_000), Some(4_800))
    );
    assert_eq!(wash["file"], format!("wake-wash.{}.m4a", recipe.id));
    assert_eq!(asset("spray", 2)["file"], format!("spray-2.{}.m4a", recipe.id));

    // The loop is delivered without a crossfade: the frames before loop_end
    // still follow the printed stem. The report predicts the seam the player
    // will get from its own crossfade on the decoded file.
    let decoded = ffmpeg_decode(&out.join(wash["file"].as_str().unwrap()));
    let stem_pcm = read_wav(&store.path(&printed.file));
    let tail = 143_000 * 2..144_000 * 2;
    let drift = decoded[tail.clone()].iter().zip(&stem_pcm[tail]).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
    assert!(drift < 0.05, "the loop tail was altered by {drift}");
    let reported = report.assets.iter().find(|a| a.asset.role == "wake-wash").unwrap();
    assert_eq!(reported.lag_frames, 0);
    let points = LoopPoints { start: 4_800, end: 144_000, crossfade_frames: 4_800 };
    assert_eq!(reported.seam.as_ref().unwrap(), &predict_seam(&decoded, 2, 48_000, &points));
    assert!(reported.seam.as_ref().unwrap().quality.unwrap() > 0.8, "{:?}", reported.seam);

    // A given gain replaces the computed trim for that layer alone.
    let fixed = ExportOptions { gain_db: vec![(LayerRef::parse("spray:2").unwrap(), -3.5)], ..Default::default() };
    export(&store, &recipe, &out, &fixed).unwrap();
    let after = read_manifest(&out);
    let gain_of = |m: &Value, role: &str, variant: u64| {
        m["assets"].as_array().unwrap().iter().find(|a| a["role"] == role && a["variant"] == variant).unwrap()
            ["gain_db"]
            .as_f64()
            .unwrap()
    };
    assert_eq!(gain_of(&after, "spray", 2), -3.5);
    assert_eq!(gain_of(&after, "spray", 1), gain_of(&manifest, "spray", 1));

    // A revision is staged under new names; the folder then holds the new
    // export alone, and the earlier one can be selected again.
    let first_listing = listing(&out);
    let mut wash_layer = recipe.layer("wake-wash", 0).unwrap().clone();
    wash_layer.gain_db = -6.0;
    let child = recipe.revise(&[LayerChange::Set(wash_layer)]).unwrap();
    store.save_recipe(&child).unwrap();
    render(&store, &child, &bench.sources(), &RenderOptions::default()).unwrap();
    let second = export(&store, &child, &out, &ExportOptions::default()).unwrap();
    let child_manifest = read_manifest(&out);
    assert_eq!(child_manifest["revision"], child.id.as_str());
    assert_eq!(second.activation.previous_revision.as_deref(), Some(recipe.id.as_str()));
    assert_eq!(listing(&out), manifest_files(&child_manifest));
    assert!(listing(&out).is_disjoint(&first_listing.iter().filter(|n| *n != "manifest.json").cloned().collect()));

    let reverted = activate(&store, &recipe.id, &out).unwrap();
    assert_eq!(reverted.previous_revision.as_deref(), Some(child.id.as_str()));
    assert_eq!(read_manifest(&out), after);
    assert_eq!(listing(&out), first_listing);

    // With the recordings and the working area gone, a static site plays
    // the export from the folder alone.
    std::fs::remove_dir_all(&bench.library).unwrap();
    std::fs::remove_dir_all(store.root()).unwrap();
    let site = Site::serve(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/site/index.html"), out.clone());
    let result = site.load_in_browser();
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["revision"], recipe.id.as_str());
    let played = result["assets"].as_array().unwrap();
    assert_eq!(played.len(), 3);
    for row in played {
        let expected = after["assets"].as_array().unwrap().iter().find(|a| a["file"] == row["file"]).unwrap();
        assert_eq!(row["decoded_frames"], expected["frames"], "{row}");
        assert_eq!(row["frames_match"], true, "{row}");
        if row["kind"] == "loop" {
            assert_eq!(row["reaches_loop_end"], true);
            let (step, typical) = (row["wrap_step"].as_f64().unwrap(), row["typical_step"].as_f64().unwrap());
            assert!(step <= 4.0 * typical, "wrap step {step} against {typical}");
        }
    }
    // Every request the page made was answered from the export folder.
    let served = site.log.lock().unwrap().clone();
    let allowed = manifest_files(&after);
    for (path, status) in &served {
        let name = path.trim_start_matches('/');
        let known = name.is_empty() || name == "index.html" || name == "report" || allowed.contains(name);
        assert!(known || *status == 404, "unexpected request {path} answered {status}");
    }
    for name in &allowed {
        assert!(served.iter().any(|(p, s)| p.trim_start_matches('/') == name && *s == 200), "{name} was not loaded");
    }
}

#[test]
fn a_failed_export_leaves_the_previous_manifest_intact() {
    let mut bench = Bench::new();
    let recipe = wake(&mut bench);
    // A stereo loop of 66 s decodes to more than the consumer's 24 MiB.
    bench.add("Long Wash.wav", 48_000, 1, &hiss(9, 48_000, 67.0, 0.2));
    bench.scan(false);
    let store = bench.store("mix");
    store.save_recipe(&recipe).unwrap();
    render(&store, &recipe, &bench.sources(), &RenderOptions::default()).unwrap();
    let out = bench.dir.path().join("Consumer").join("src").join("sound");
    export(&store, &recipe, &out, &ExportOptions::default()).unwrap();
    let before_listing = listing(&out);
    let before: Vec<(String, Vec<u8>)> =
        before_listing.iter().map(|n| (n.clone(), std::fs::read(out.join(n)).unwrap())).collect();
    let snapshots = listing(&store.path("exports"));
    let assert_untouched = |what: &str| {
        assert_eq!(listing(&out), before_listing, "{what}: the folder changed");
        for (name, bytes) in &before {
            assert_eq!(&std::fs::read(out.join(name)).unwrap(), bytes, "{what}: {name} changed");
        }
        assert_eq!(listing(&store.path("exports")), snapshots, "{what}: staging was left behind");
    };

    let mut wash_layer = recipe.layer("wake-wash", 0).unwrap().clone();
    wash_layer.gain_db = -6.0;
    let child = recipe.revise(&[LayerChange::Set(wash_layer)]).unwrap();
    store.save_recipe(&child).unwrap();
    render(&store, &child, &bench.sources(), &RenderOptions::default()).unwrap();

    // The encoder works for the first file, then fails.
    let fake = bench.dir.path().join("failing-encoder.sh");
    std::fs::write(
        &fake,
        "#!/bin/sh\ncount=\"$0.count\"\nn=$(cat \"$count\" 2>/dev/null || echo 0)\nn=$((n + 1))\necho $n > \"$count\"\n\
         if [ $n -ge 3 ]; then echo 'simulated encoder failure' >&2; exit 1; fi\nexec ffmpeg \"$@\"\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let err = export(&store, &child, &out, &ExportOptions { ffmpeg: fake.clone(), ..Default::default() }).unwrap_err();
    assert!(matches!(err, MixError::Export(_)), "{err:?}");
    assert!(err.to_string().contains("simulated encoder failure"), "{err}");
    let calls: u32 = std::fs::read_to_string(bench.dir.path().join("failing-encoder.sh.count")).unwrap().trim().parse().unwrap();
    assert!(calls >= 3, "the encoder ran {calls} times before failing");
    assert_untouched("encoder failure");

    // An export over the memory budget is refused before anything is staged.
    let long = bench.loop_layer("wake-ribbon", "Long Wash.wav", 48_000, 66.0);
    let heavy = child.revise(&[LayerChange::Set(long)]).unwrap();
    store.save_recipe(&heavy).unwrap();
    render(&store, &heavy, &bench.sources(), &RenderOptions::default()).unwrap();
    let err = export(&store, &heavy, &out, &ExportOptions::default()).unwrap_err();
    assert!(matches!(err, MixError::OverBudget { budget: 25_165_824, .. }), "{err:?}");
    assert_untouched("over budget");

    // Selecting an export that was never made is refused the same way.
    assert!(activate(&store, &child.id, &out).is_err());
    assert_untouched("unknown export");

    // The same revision then exports cleanly once the encoder works.
    let report = export(&store, &child, &out, &ExportOptions::default()).unwrap();
    assert_eq!(report.activation.previous_revision.as_deref(), Some(recipe.id.as_str()));
    assert_eq!(read_manifest(&out)["revision"], child.id.as_str());
}

#[test]
fn a_baked_wav_loop_repeats_as_a_whole_file() {
    let mut bench = Bench::new();
    let recipe = wake(&mut bench);
    let store = bench.store("mix");
    store.save_recipe(&recipe).unwrap();
    let rendered = render(&store, &recipe, &bench.sources(), &RenderOptions::default()).unwrap();
    let out = bench.dir.path().join("Site").join("audio");
    let opts = ExportOptions {
        format: Format::Wav,
        bake_loops: true,
        layers: vec![LayerRef::parse("wake-wash").unwrap()],
        ..Default::default()
    };
    let report = export(&store, &recipe, &out, &opts).unwrap();
    let manifest = read_manifest(&out);
    assert_contract(&manifest, ".wav");
    assert_eq!(listing(&out), manifest_files(&manifest));
    assert_eq!(manifest["assets"].as_array().unwrap().len(), 1, "only the selected layer is exported");

    // The file is the loop body alone, crossfade folded in, wrapping end to start.
    let asset = &manifest["assets"][0];
    let body_frames = 144_000 - 4_800;
    assert_eq!(asset["frames"], body_frames);
    assert_eq!((asset["loop_start"].as_u64(), asset["loop_end"].as_u64()), (Some(0), Some(body_frames)));
    assert_eq!(asset["crossfade_frames"], 0);
    let decoded = read_wav(&out.join(asset["file"].as_str().unwrap()));
    assert_eq!(decoded.len() as u64, body_frames * 2);
    let quality = sl_dsp::loop_seam(&decoded, 2, 48_000).unwrap();
    assert!(quality > 0.8, "baked seam {quality}");
    assert_eq!(report.assets[0].seam.as_ref().unwrap().quality, Some(quality));

    // It equals the printed stem with the player's crossfade applied.
    let mut expected = read_wav(&store.path(&stem(&rendered, "wake-wash", 0).file));
    sl_mix::apply_loop_crossfade(&mut expected, 2, &LoopPoints { start: 4_800, end: 144_000, crossfade_frames: 4_800 });
    let expected = &expected[4_800 * 2..144_000 * 2];
    let worst = decoded.iter().zip(expected).map(|(a, b)| (a - b).abs()).fold(0.0, f32::max);
    assert!(worst < 1.0 / 8_000_000.0, "24-bit export differs from the stem by {worst}");
    // The uncrossfaded body would click at the wrap; the baked one does not.
    let seam = report.assets[0].seam.as_ref().unwrap();
    assert!(seam.wrap_step <= 4.0 * seam.typical_step, "{seam:?}");
    assert_eq!(asset["baked_loop"], true);
    assert!(report.qa[0].baked_loop);
    assert!(report.qa[0].passed);
}

#[test]
fn export_qa_rejects_quiet_loop_with_late_transient_spike_above_ceiling() {
    let mut bench = Bench::new();
    // 3.5 s quiet stereo wash at 48 kHz (amp ~0.01 -> ~-45 dBFS RMS) with a
    // late transient spike at t = 2.50 s inside the loop (from 0.1s cut -> 2.40s into rendered stem).
    let rate = 48_000u32;
    let mut samples = wash(77, rate, 3.5, 0.01);
    let spike_center = (2.50 * rate as f64) as usize;
    let spike_half = (0.04 * rate as f64) as usize; // 80 ms raised-cosine burst of noisy transient
    let mut rng = Lcg(999);
    for f in spike_center - spike_half..spike_center + spike_half {
        let env = 0.5 + 0.5 * (std::f64::consts::PI * (f as f64 - spike_center as f64) / spike_half as f64).cos();
        let v = (rng.next() as f64 * 0.25 * env) as f32;
        samples[f * 2] += v;
        samples[f * 2 + 1] += v;
    }
    bench.add("Spiky Bed.wav", rate, 2, &samples);
    bench.scan(false);

    // Cut 3.0 s starting at 0.1 s -> spike lands at 2.40 s in the rendered stem.
    let layer = bench.loop_layer("submerged-bed", "Spiky Bed.wav", rate, 3.0);
    let recipe = Recipe::create("spiky", 1, vec![layer]).unwrap();
    let store = bench.store("mix");
    store.save_recipe(&recipe).unwrap();
    render(&store, &recipe, &bench.sources(), &RenderOptions::default()).unwrap();

    let out = bench.dir.path().join("Site").join("audio");
    let err = export(&store, &recipe, &out, &ExportOptions::default()).unwrap_err();
    assert_eq!(err.code(), "peak_ceiling_exceeded");
    assert!(!out.exists(), "failed export must not touch output dir");

    let suggested = match &err {
        MixError::PeakCeilingExceeded {
            file,
            role,
            variant,
            gain_db,
            post_splice_peak_dbfs,
            ceiling_dbfs,
            max_100ms_at_s,
            suggested_gain_db,
        } => {
            assert!(file.starts_with("submerged-bed."), "{file}");
            assert_eq!(role, "submerged-bed");
            assert_eq!(*variant, 0);
            assert!(*gain_db > 10.0, "expected large makeup gain_db, got {gain_db}");
            assert!(*post_splice_peak_dbfs > -1.0, "expected peak > -1.0 dBFS, got {post_splice_peak_dbfs}");
            assert_eq!(*ceiling_dbfs, -1.0);
            assert!(
                (*max_100ms_at_s - 2.40).abs() <= 0.15,
                "expected max_100ms_at_s near 2.40s, got {max_100ms_at_s}"
            );
            assert!(*suggested_gain_db < *gain_db);
            *suggested_gain_db
        }
        other => panic!("expected PeakCeilingExceeded, got {other:?}"),
    };
    let msg = err.to_string();
    assert!(msg.contains("submerged-bed"), "{msg}");
    assert!(msg.contains("gain_db"), "{msg}");
    assert!(msg.contains("post_splice_peak"), "{msg}");
    assert!(msg.contains("safer trim") && msg.contains("alternative region"), "{msg}");

    // With allow_clip: true, dynamics are NOT silently limited; export writes
    // the file and QA faithfully reports passed = false and peak > -1.0 dBFS.
    let clip_opts = ExportOptions { allow_clip: true, ..Default::default() };
    let clip_report = export(&store, &recipe, &out, &clip_opts).unwrap();
    assert_eq!(clip_report.qa.len(), 1);
    assert!(!clip_report.qa[0].passed);
    assert!(clip_report.qa[0].post_splice_peak_dbfs.unwrap() > -1.0);
    assert!((clip_report.qa[0].max_100ms_at_s.unwrap() - 2.40).abs() <= 0.15);

    // Using the suggested safer gain trim passes export QA cleanly.
    let safe_opts = ExportOptions {
        gain_db: vec![(LayerRef::parse("submerged-bed").unwrap(), suggested)],
        ..Default::default()
    };
    let safe_report = export(&store, &recipe, &out, &safe_opts).unwrap();
    assert!(safe_report.qa[0].passed, "{:?}", safe_report.qa[0]);
    assert!(safe_report.qa[0].post_splice_peak_dbfs.unwrap() <= -1.0);

    // Equal-power splice overshoot check: correlated lead-in and tail sum by +3 dB
    // in the crossfade window, pushing post_splice_peak_dbfs above pre_splice_peak_dbfs.
    let mut tone_samples = Vec::with_capacity(rate as usize * 3 * 2);
    for f in 0..(rate as usize * 3) {
        // 480 Hz is an exact integer multiple of 48000 / 100 -> phase aligns at 0.1s lead-in and 2.9s tail!
        let v = (0.75 * (2.0 * std::f64::consts::PI * 480.0 * f as f64 / rate as f64).sin()) as f32;
        tone_samples.push(v);
        tone_samples.push(v);
    }
    bench.add("Phase Aligned Tone.wav", rate, 2, &tone_samples);
    bench.scan(false);
    let tone_layer = bench.loop_layer("splice-bump", "Phase Aligned Tone.wav", rate, 2.5);
    let tone_recipe = Recipe::create("splice-bump", 1, vec![tone_layer]).unwrap();
    store.save_recipe(&tone_recipe).unwrap();
    render(&store, &tone_recipe, &bench.sources(), &RenderOptions::default()).unwrap();
    // With gain_db = 0.0 dB: pre-splice peak is ~-2.5 dBFS (passes -1.0),
    // but post-splice peak is ~-2.5 + 3.0 = +0.5 dBFS (fails -1.0!).
    let splice_opts = ExportOptions {
        format: Format::Wav,
        gain_db: vec![(LayerRef::parse("splice-bump").unwrap(), 0.0)],
        ..Default::default()
    };
    let splice_out = bench.dir.path().join("Site").join("splice-audio");
    let splice_err = export(&store, &tone_recipe, &splice_out, &splice_opts).unwrap_err();
    assert!(matches!(splice_err, MixError::PeakCeilingExceeded { .. }), "{splice_err:?}");
    let splice_clip = export(
        &store,
        &tone_recipe,
        &splice_out,
        &ExportOptions { allow_clip: true, ..splice_opts },
    )
    .unwrap();
    let pre = splice_clip.qa[0].pre_splice_peak_dbfs.unwrap();
    let post = splice_clip.qa[0].post_splice_peak_dbfs.unwrap();
    assert!(pre < -1.0, "expected pre-splice peak < -1.0 dBFS, got {pre}");
    assert!(post > -1.0, "expected post-splice peak > -1.0 dBFS, got {post}");
    assert!(post - pre > 2.0, "expected ~+3 dB splice overshoot: pre={pre}, post={post}");
}

#[test]
fn export_supports_m4a_webm_opus_wav_mono_downmix_and_resampled_loops() {
    let mut bench = Bench::new();
    bench.add("Wash A.wav", 48_000, 2, &wash(11, 48_000, 4.0, 0.2));
    bench.add("Spray A.wav", 48_000, 2, &wash(12, 48_000, 1.0, 0.25));
    bench.scan(false);

    // 1. M4A with 24 kHz resampled loop + mono downmixed oneshot + intent/optional metadata.
    let mut bed = bench.loop_layer("submerged-wash", "Wash A.wav", 48_000, 3.0);
    bed.export_sample_rate = Some(24_000);
    bed.intent = Some("ambient_bed".into());
    let mut hit = bench.layer("spray", 1, LayerKind::Oneshot, "Spray A.wav", 48_000, 0.0, 0.5);
    hit.export_channels = Some(1);
    hit.intent = Some("short".into());
    hit.optional = true;

    let recipe_m4a = Recipe::create("multi", 3, vec![bed.clone(), hit.clone()]).unwrap();
    let store = bench.store("mix");
    store.save_recipe(&recipe_m4a).unwrap();
    render(&store, &recipe_m4a, &bench.sources(), &RenderOptions::default()).unwrap();

    let out_m4a = bench.dir.path().join("OutM4a");
    let m4a_report = export(&store, &recipe_m4a, &out_m4a, &ExportOptions::default()).unwrap();
    assert_eq!(m4a_report.qa.len(), 2);
    assert!(m4a_report.qa.iter().all(|q| q.passed), "{:?}", m4a_report.qa);

    let bed_asset = &m4a_report.assets[0].asset;
    assert_eq!(bed_asset.sample_rate, 24_000);
    assert_eq!(bed_asset.channels, 2);
    assert_eq!(bed_asset.frames, 72_000);
    assert_eq!((bed_asset.loop_start, bed_asset.loop_end, bed_asset.crossfade_frames), (Some(2_400), Some(72_000), Some(2_400)));
    assert_eq!(bed_asset.intent.as_deref(), Some("ambient_bed"));
    assert!(!bed_asset.optional);
    let bed_qa = &m4a_report.qa[0];
    assert_eq!(bed_qa.decoded_sample_rate, 24_000);
    assert_eq!(bed_qa.decoded_channels, 2);
    assert!(bed_qa.loop_legal);
    assert!(bed_qa.pre_splice_peak_dbfs.is_some());
    assert!(bed_qa.post_splice_peak_dbfs.is_some());
    assert!(bed_qa.true_peak_dbfs.is_some());
    assert!(bed_qa.rms_dbfs.is_some());
    assert!(bed_qa.lufs_i.is_some());
    assert!(bed_qa.max_100ms_dbfs.is_some());
    assert!(bed_qa.max_100ms_at_s.is_some());
    assert!(bed_qa.mono_compat.is_some());

    let hit_asset = &m4a_report.assets[1].asset;
    assert_eq!(hit_asset.sample_rate, 48_000);
    assert_eq!(hit_asset.channels, 1);
    assert_eq!(hit_asset.intent.as_deref(), Some("short"));
    assert!(hit_asset.optional);
    assert_eq!(m4a_report.qa[1].decoded_channels, 1);
    assert_eq!(m4a_report.qa[1].mono_compat, Some(1.0));

    // 2. WebM Opus rejects non-48 kHz export_sample_rate with a clear error.
    let out_webm = bench.dir.path().join("OutWebm");
    let webm_opts = ExportOptions { format: Format::WebmOpus, ..Default::default() };
    let err = export(&store, &recipe_m4a, &out_webm, &webm_opts).unwrap_err();
    assert!(err.to_string().contains("48000"), "{err}");

    // 3. WebM Opus at 48 kHz (stereo loop + mono oneshot) passes QA and manifest validation.
    let mut bed_48 = bed.clone();
    bed_48.export_sample_rate = None;
    let recipe_webm = Recipe::create("multi-webm", 3, vec![bed_48, hit.clone()]).unwrap();
    store.save_recipe(&recipe_webm).unwrap();
    render(&store, &recipe_webm, &bench.sources(), &RenderOptions::default()).unwrap();
    let webm_report = export(&store, &recipe_webm, &out_webm, &webm_opts).unwrap();
    assert_eq!(webm_report.format, Format::WebmOpus);
    assert!(webm_report.assets.iter().all(|a| a.asset.file.ends_with(".webm")));
    assert_eq!(webm_report.assets[0].asset.channels, 2);
    assert_eq!(webm_report.assets[1].asset.channels, 1);
    assert!(webm_report.qa.iter().all(|q| q.passed && q.loop_legal), "{:?}", webm_report.qa);

    let webm_val = validate_export(&out_webm, -1.0).unwrap();
    assert!(webm_val.passed, "{webm_val:?}");

    // 4. WAV export with mono downmix + 24 kHz resample + baked loop passes QA.
    let mut bed_mono_24 = bed;
    bed_mono_24.export_channels = Some(1);
    let recipe_wav = Recipe::create("multi-wav", 3, vec![bed_mono_24]).unwrap();
    store.save_recipe(&recipe_wav).unwrap();
    render(&store, &recipe_wav, &bench.sources(), &RenderOptions::default()).unwrap();
    let out_wav = bench.dir.path().join("OutWav");
    let wav_opts = ExportOptions { format: Format::Wav, bake_loops: true, ..Default::default() };
    let wav_report = export(&store, &recipe_wav, &out_wav, &wav_opts).unwrap();
    assert!(wav_report.qa[0].passed);
    assert!(wav_report.qa[0].baked_loop);
    assert_eq!(wav_report.assets[0].asset.channels, 1);
    assert_eq!(wav_report.assets[0].asset.sample_rate, 24_000);
    assert_eq!(wav_report.assets[0].asset.frames, 69_600);
    let wav_val = validate_export(&out_wav, -1.0).unwrap();
    assert!(wav_val.passed, "{wav_val:?}");
}

#[test]
fn validate_export_passes_clean_folder_and_fails_clipping_or_corrupted_folder() {
    let mut bench = Bench::new();
    bench.add("Submerged.wav", 48_000, 2, &wash(21, 48_000, 4.0, 0.2));
    bench.add("Drop.wav", 48_000, 1, &burst(22, 48_000, 1.0));
    bench.scan(false);

    let mut bed = bench.loop_layer("submerged-swell", "Submerged.wav", 48_000, 3.0);
    bed.process = vec![Op::Lowpass { hz: 600.0 }];
    bed.intent = Some("ambient_bed".into());
    let hit = bench.layer("drop", 1, LayerKind::Oneshot, "Drop.wav", 48_000, 0.0, 0.5);
    let recipe = Recipe::create("val", 5, vec![bed, hit]).unwrap();
    let store = bench.store("mix");
    store.save_recipe(&recipe).unwrap();
    render(&store, &recipe, &bench.sources(), &RenderOptions::default()).unwrap();

    let out = bench.dir.path().join("ExportVal");
    export(&store, &recipe, &out, &ExportOptions::default()).unwrap();

    // Clean export passes validate_export with full Web Audio metrics and hints.
    let ok = validate_export(&out, -1.0).unwrap();
    assert!(ok.passed, "{ok:?}");
    assert!(ok.manifest_valid);
    assert!(!ok.over_budget);
    assert_eq!(ok.assets.len(), 2);
    let bed_bytes = 144_000u64 * 2 * 4;
    let hit_bytes = 24_000u64 * 2 * 4;
    assert_eq!(ok.retained_pcm_bytes, bed_bytes + hit_bytes);
    assert_eq!(ok.peak_decode_scratch_bytes, bed_bytes * 2);
    assert!(
        ok.hints.iter().any(|h| h.role == "drop" && h.message.contains("mono")),
        "expected mono hint for stereo oneshot: {:?}",
        ok.hints
    );
    assert!(
        ok.hints.iter().any(|h| h.role == "submerged-swell" && h.message.contains("24000")),
        "expected 24 kHz hint for low-passed bed: {:?}",
        ok.hints
    );

    // Clipping folder: raise gain_db in manifest.json so post-splice peak exceeds -1.0 dBFS.
    let manifest_path = out.join(sl_mix::MANIFEST_FILE);
    let orig_manifest_bytes = std::fs::read(&manifest_path).unwrap();
    let mut clipped_manifest: Manifest = serde_json::from_slice(&orig_manifest_bytes).unwrap();
    clipped_manifest.assets[1].gain_db += 20.0;
    std::fs::write(&manifest_path, serde_json::to_vec_pretty(&clipped_manifest).unwrap()).unwrap();
    let clipped = validate_export(&out, -1.0).unwrap();
    assert!(!clipped.passed, "clipping export must fail validation");
    assert!(clipped.assets[0].passed);
    assert!(!clipped.assets[1].passed);
    assert!(clipped.assets[1].post_splice_peak_dbfs.unwrap() > -1.0);

    // Restore manifest, then corrupt one delivery file on disk.
    std::fs::write(&manifest_path, &orig_manifest_bytes).unwrap();
    let corrupted_file = out.join(&clipped_manifest.assets[0].file);
    std::fs::write(&corrupted_file, b"not a valid audio file").unwrap();
    let corrupt = validate_export(&out, -1.0).unwrap();
    assert!(!corrupt.passed, "corrupted file must fail validation");
    assert!(!corrupt.assets[0].passed);
    assert_eq!(corrupt.assets[0].decoded_frames, 0);
    assert!(!corrupt.errors.is_empty());
}

#[test]
fn export_records_parent_revision_and_diff_from_parent() {
    let mut bench = Bench::new();
    bench.add("Wash A.wav", 48_000, 2, &wash(31, 48_000, 4.0, 0.2));
    bench.add("Spray A.wav", 48_000, 1, &burst(32, 48_000, 1.0));
    bench.add("Spray B.wav", 48_000, 1, &burst(33, 48_000, 1.0));
    bench.scan(false);

    let bed = bench.loop_layer("wake-wash", "Wash A.wav", 48_000, 3.0);
    let old_role = bench.layer("old-chime", 0, LayerKind::Oneshot, "Spray B.wav", 48_000, 0.0, 0.5);
    let mut s1 = bench.layer("spray", 1, LayerKind::Oneshot, "Spray A.wav", 48_000, 0.0, 0.5);
    s1.intent = Some("short".into());
    let mut s2 = bench.layer("spray", 2, LayerKind::Oneshot, "Spray B.wav", 48_000, 0.0, 0.5);
    s2.intent = Some("sustained".into());

    let v1 = Recipe::create("diff-test", 1, vec![bed.clone(), old_role, s1.clone(), s2.clone()]).unwrap();
    let store = bench.store("mix");
    store.save_recipe(&v1).unwrap();
    render(&store, &v1, &bench.sources(), &RenderOptions::default()).unwrap();
    let out = bench.dir.path().join("DiffOut");
    export(&store, &v1, &out, &ExportOptions::default()).unwrap();
    let m1: Manifest = serde_json::from_slice(&std::fs::read(out.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(m1.parent_revision, None);
    assert_eq!(m1.diff_from_parent, None);

    // Revise v1 -> v2: drop old-chime, add new-pulse, swap spray:1 and spray:2 intents, change wake-wash rate.
    let mut bed2 = bed;
    bed2.export_sample_rate = Some(24_000);
    let mut s1_v2 = s1;
    s1_v2.intent = Some("sustained".into());
    let mut s2_v2 = s2;
    s2_v2.intent = Some("short".into());
    let new_role = bench.layer("new-pulse", 0, LayerKind::Oneshot, "Spray A.wav", 48_000, 0.0, 0.5);

    let v2 = v1
        .revise(&[
            LayerChange::Remove { role: "old-chime".into(), variant: 0 },
            LayerChange::Set(bed2),
            LayerChange::Set(s1_v2),
            LayerChange::Set(s2_v2),
            LayerChange::Set(new_role),
        ])
        .unwrap();
    store.save_recipe(&v2).unwrap();
    render(&store, &v2, &bench.sources(), &RenderOptions::default()).unwrap();
    export(&store, &v2, &out, &ExportOptions::default()).unwrap();

    let m2: Manifest = serde_json::from_slice(&std::fs::read(out.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(m2.parent_revision.as_deref(), Some(v1.id.as_str()));
    let diff = m2.diff_from_parent.expect("diff_from_parent should be populated");
    assert_eq!(diff.added_roles, vec!["new-pulse"]);
    assert_eq!(diff.dropped_roles, vec!["old-chime"]);
    assert_eq!(diff.changed_assets, vec!["spray:1", "spray:2", "wake-wash"]);
    assert_eq!(diff.reordered_variants, vec!["spray"]);
}

// ---- a static site, served from the export folder alone ---------------------

struct Site {
    address: std::net::SocketAddr,
    log: Arc<Mutex<Vec<(String, u16)>>>,
    reports: mpsc::Receiver<String>,
}

impl Site {
    /// Serve `index` at `/` and the files of `root` by bare name. Nothing
    /// outside `root` can be reached.
    fn serve(index: PathBuf, root: PathBuf) -> Site {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let (send, reports) = mpsc::channel();
        let shared_log = log.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (index, root, log, send) = (index.clone(), root.clone(), shared_log.clone(), send.clone());
                std::thread::spawn(move || {
                    let _ = answer(stream, &index, &root, &log, &send);
                });
            }
        });
        Site { address, log, reports }
    }

    /// Open the page in a headless browser and return what it reports.
    fn load_in_browser(&self) -> Value {
        let browser = find_browser();
        let profile = tempfile::tempdir().unwrap();
        let mut child = Command::new(&browser)
            .args(["--headless=new", "--disable-gpu", "--no-first-run", "--no-default-browser-check"])
            .arg(format!("--user-data-dir={}", profile.path().display()))
            .arg(format!("http://{}/", self.address))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|e| panic!("cannot start {}: {e}", browser.display()));
        let report = self.reports.recv_timeout(Duration::from_secs(90));
        let _ = child.kill();
        let _ = child.wait();
        let body = report.unwrap_or_else(|_| {
            panic!("the page did not report within 90 s; requests seen: {:?}", self.log.lock().unwrap())
        });
        serde_json::from_str(&body).unwrap()
    }
}

fn find_browser() -> PathBuf {
    let mut candidates: Vec<PathBuf> = std::env::var_os("SOUND_LIBRARY_TEST_BROWSER").map(PathBuf::from).into_iter().collect();
    candidates.push("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into());
    candidates.push("/Applications/Chromium.app/Contents/MacOS/Chromium".into());
    for name in ["google-chrome", "chromium", "chromium-browser"] {
        for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            candidates.push(dir.join(name));
        }
    }
    candidates.into_iter().find(|p| p.is_file()).expect(
        "no Chrome or Chromium found for the site check; set SOUND_LIBRARY_TEST_BROWSER to a Chromium binary",
    )
}

fn answer(
    mut stream: std::net::TcpStream,
    index: &Path,
    root: &Path,
    log: &Mutex<Vec<(String, u16)>>,
    reports: &mpsc::Sender<String>,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut request = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(at) = request.windows(4).position(|w| w == b"\r\n\r\n") {
            break at + 4;
        }
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        request.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&request[..head_end]).into_owned();
    let mut first = head.lines().next().unwrap_or("").split_whitespace();
    let (method, target) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
    let path = target.split('?').next().unwrap_or("").to_string();
    let length: usize = head
        .lines()
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.trim().parse().ok())
        .unwrap_or(0);
    while request.len() < head_end + length {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..n]);
    }

    let name = path.trim_start_matches('/');
    let (status, kind, body): (u16, &str, Vec<u8>) = if method == "POST" && name == "report" {
        let _ = reports.send(String::from_utf8_lossy(&request[head_end..]).into_owned());
        (204, "text/plain", Vec::new())
    } else if method != "GET" || name.contains('/') || name.contains("..") {
        (404, "text/plain", Vec::new())
    } else if name.is_empty() || name == "index.html" {
        (200, "text/html; charset=utf-8", std::fs::read(index)?)
    } else {
        match std::fs::read(root.join(name)) {
            Ok(bytes) => {
                let kind = match name.rsplit('.').next() {
                    Some("json") => "application/json",
                    Some("m4a") => "audio/mp4",
                    Some("wav") => "audio/wav",
                    _ => "application/octet-stream",
                };
                (200, kind, bytes)
            }
            Err(_) => (404, "text/plain", Vec::new()),
        }
    };
    log.lock().unwrap().push((path, status));
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        _ => "Not Found",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    stream.write_all(&body)?;
    stream.flush()
}
