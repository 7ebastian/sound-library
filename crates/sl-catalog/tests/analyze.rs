//! Catalog-level analysis: regions and measurements are stored, resumed,
//! invalidated when bytes change, and rendered through the image cache.

mod fixtures;

use fixtures::*;
use sl_catalog::images::{region_image, ImageKind};
use sl_catalog::{
    analyze_pending, scan_library, AnalyzeOptions, Catalog, CatalogError, Control, FileState,
    JournalMode, Progress, RegionFilter, ScanOptions,
};
use sl_core::Config;
use sl_dsp::spectrogram::ImageOptions;
use sl_dsp::RegionKind;

fn scan(catalog: &mut Catalog, config: &Config) {
    let lib = &config.libraries[0];
    let opts = ScanOptions { threads: 2, batch_size: 4, verify: false };
    scan_library(catalog, lib, &config.libraries, &opts, &mut |_p: &Progress| Control::Continue).unwrap();
}

fn options() -> AnalyzeOptions {
    AnalyzeOptions { threads: 2, ..AnalyzeOptions::default() }
}

fn open(lib: &TestLibrary) -> Catalog {
    Catalog::open(&lib.catalog_path("catalog"), JournalMode::Wal).unwrap()
}

#[test]
fn regions_and_measurements_are_stored_and_resumed() {
    let lib = TestLibrary::new();
    write_wav_file(&lib.path("Long Wash.wav"), &stereo(&noise(1, 23.0, 0.2)), 2, &[]);
    write_wav_file(&lib.path("Short Hit.wav"), &hit(2, 1.5), 1, &[]);
    write_wav_file(&lib.path("Other Hit.wav"), &hit(3, 2.0), 1, &[]);
    let config = lib.config(None);
    let mut catalog = open(&lib);
    scan(&mut catalog, &config);
    assert_eq!(catalog.pending_analysis(None).unwrap(), 3);

    // Stop after the first file: its regions stay stored.
    let stopped =
        analyze_pending(&mut catalog, &config, &AnalyzeOptions { threads: 1, ..options() }, &mut |p: &Progress| {
            if p.done >= 1 {
                Control::Stop
            } else {
                Control::Continue
            }
        });
    assert!(matches!(stopped, Err(CatalogError::Interrupted)), "{stopped:?}");
    let after_stop = catalog.coverage().unwrap();
    assert!(after_stop.analyzed >= 1 && after_stop.analyzed < 3, "{after_stop:?}");
    assert!(after_stop.regions > 0);

    let report = analyze_pending(&mut catalog, &config, &options(), &mut |_p| Control::Continue).unwrap();
    assert_eq!(report.failed, 0);
    assert_eq!(report.analyzed, 3 - after_stop.analyzed);
    assert_eq!(report.remaining, 0);
    let coverage = catalog.coverage().unwrap();
    assert_eq!(coverage.analyzed, 3);
    assert_eq!(catalog.pending_analysis(None).unwrap(), 0);

    // 23 s gives windows at 0, 5, 10 and one anchored to the end.
    let long = catalog.file_by_path("fixture", "Long Wash.wav").unwrap().unwrap();
    assert_eq!(long.state, FileState::Analyzed);
    let regions = catalog.regions_for_file(long.id).unwrap();
    let windows: Vec<_> = regions.iter().filter(|r| r.kind == RegionKind::Window).collect();
    assert_eq!(windows.len(), 4);
    let frames = long.frames.unwrap();
    assert_eq!(windows.last().unwrap().end_frame, frames);
    assert_eq!(windows[0].start_frame, 0);
    assert_eq!(windows[0].end_frame, 10 * RATE as u64);
    for r in &regions {
        assert!(r.end_frame <= frames && r.start_frame < r.end_frame);
        assert_eq!(r.sample_rate, RATE);
        assert_eq!(r.channels, 2);
        assert_eq!(Some(&r.content_hash), long.content_hash.as_ref());
        assert!(r.key.starts_with(&long.content_hash.as_ref().unwrap()[..16]));
        assert!(r.measurement.rms_db.is_some());
        assert!(r.measurement.lufs_i.is_some());
        assert_eq!(catalog.region_by_key(&r.key).unwrap().unwrap().id, r.id);
    }
    // Both channels carry the same signal, so the pair is fully correlated.
    assert!(windows[0].measurement.mono_compat.unwrap() > 0.99);

    // The short hit has one whole-file window and at least one event.
    let short = catalog.file_by_path("fixture", "Short Hit.wav").unwrap().unwrap();
    let regions = catalog.regions_for_file(short.id).unwrap();
    assert_eq!(regions.iter().filter(|r| r.kind == RegionKind::Window).count(), 1);
    assert!(regions.iter().any(|r| r.kind == RegionKind::Event));
    let total = catalog.region_count(&RegionFilter::default()).unwrap();
    assert_eq!(total, coverage.regions);
    let events = catalog
        .regions(&RegionFilter { kinds: vec![RegionKind::Event], ..RegionFilter::default() })
        .unwrap();
    assert!(events.iter().all(|r| r.kind == RegionKind::Event));

    // The stored grid covers the file on the 50 ms grid.
    let grid = catalog.file_grid(long.id).unwrap().unwrap();
    assert!((grid.cells() as i64 - 23 * 20).abs() <= 1, "{} cells", grid.cells());
    assert!(!catalog.file_peaks(long.id).unwrap().is_empty());

    // A second run has nothing to do; a forced run writes the same keys.
    let idle = analyze_pending(&mut catalog, &config, &options(), &mut |_p| Control::Continue).unwrap();
    assert_eq!(idle.candidates, 0);
    let keys_before: Vec<String> =
        catalog.regions(&RegionFilter::default()).unwrap().into_iter().map(|r| r.key).collect();
    let forced = analyze_pending(
        &mut catalog,
        &config,
        &AnalyzeOptions { force: true, ..options() },
        &mut |_p| Control::Continue,
    )
    .unwrap();
    assert_eq!(forced.analyzed, 3);
    let keys_after: Vec<String> =
        catalog.regions(&RegionFilter::default()).unwrap().into_iter().map(|r| r.key).collect();
    assert_eq!(keys_before, keys_after);
}

#[test]
fn changed_bytes_make_old_regions_stale() {
    let lib = TestLibrary::new();
    write_wav_file(&lib.path("Pour.wav"), &noise(5, 12.0, 0.2), 1, &[]);
    let config = lib.config(None);
    let mut catalog = open(&lib);
    scan(&mut catalog, &config);
    analyze_pending(&mut catalog, &config, &options(), &mut |_p| Control::Continue).unwrap();
    let file = catalog.file_by_path("fixture", "Pour.wav").unwrap().unwrap();
    let old: Vec<String> = catalog.regions_for_file(file.id).unwrap().into_iter().map(|r| r.key).collect();
    assert!(!old.is_empty());

    write_wav_file(&lib.path("Pour.wav"), &noise(6, 7.0, 0.2), 1, &[]);
    scan(&mut catalog, &config);
    let changed = catalog.file(file.id).unwrap().unwrap();
    assert_eq!(changed.state, FileState::Hashed);
    // Regions of the old bytes are hidden from normal reads.
    assert!(catalog.regions_for_file(file.id).unwrap().is_empty());
    assert_eq!(catalog.coverage().unwrap().regions, 0);
    let stale = catalog
        .regions(&RegionFilter { file_id: Some(file.id), include_stale: true, ..RegionFilter::default() })
        .unwrap();
    assert_eq!(stale.len(), old.len());
    assert!(stale.iter().all(|r| r.stale));

    analyze_pending(&mut catalog, &config, &options(), &mut |_p| Control::Continue).unwrap();
    let fresh = catalog.regions_for_file(file.id).unwrap();
    assert!(!fresh.is_empty());
    assert!(fresh.iter().all(|r| !old.contains(&r.key)));
    assert!(fresh.iter().all(|r| Some(&r.content_hash) == changed.content_hash.as_ref()));
}

#[test]
fn undecodable_audio_is_a_reported_failure() {
    let lib = TestLibrary::new();
    write_wav_file(&lib.path("Fine.wav"), &noise(1, 2.0, 0.2), 1, &[]);
    // A well-formed RIFF container whose format tag no decoder supports.
    let path = lib.path("Strange Codec.wav");
    write_wav_file(&path, &noise(2, 2.0, 0.2), 1, &[]);
    let mut bytes = std::fs::read(&path).unwrap();
    let fmt = bytes.windows(4).position(|w| w == b"fmt ").unwrap();
    bytes[fmt + 8] = 0x55; // format tag 0x0055
    bytes[fmt + 9] = 0x00;
    std::fs::write(&path, bytes).unwrap();

    let config = lib.config(None);
    let mut catalog = open(&lib);
    scan(&mut catalog, &config);
    let report = analyze_pending(&mut catalog, &config, &options(), &mut |_p| Control::Continue).unwrap();
    let coverage = catalog.coverage().unwrap();
    // The damaged file is counted as failed by whichever stage rejects it,
    // and the good file is analysed either way.
    assert_eq!(coverage.failed, 1, "{report:?}");
    assert_eq!(coverage.analyzed, 1);
    let bad = catalog.file_by_path("fixture", "Strange Codec.wav").unwrap().unwrap();
    assert_eq!(bad.state, FileState::Failed);
    assert!(bad.failure.is_some());
    assert!(catalog.regions_for_file(bad.id).unwrap().is_empty());
}

#[test]
fn region_images_come_from_a_bounded_cache() {
    let lib = TestLibrary::new();
    write_wav_file(&lib.path("Wash.wav"), &noise(9, 12.0, 0.2), 1, &[]);
    let config = lib.config(None);
    let mut catalog = open(&lib);
    scan(&mut catalog, &config);
    analyze_pending(&mut catalog, &config, &options(), &mut |_p| Control::Continue).unwrap();
    let file = catalog.file_by_path("fixture", "Wash.wav").unwrap().unwrap();
    let regions = catalog.regions_for_file(file.id).unwrap();
    let region = regions.iter().find(|r| r.kind == RegionKind::Window && r.start_frame > 0).unwrap();

    let opts = ImageOptions { width: 320, height: 96, ..ImageOptions::default() };
    let first = region_image(&catalog, &config, region, ImageKind::Spectrogram, &opts).unwrap();
    assert!(!first.cached);
    assert!(first.path.starts_with(config.image_cache_dir()));
    assert!(!first.path.starts_with(&lib.root));
    let png = std::fs::read(&first.path).unwrap();
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    // The image shares the region's time origin.
    assert_eq!(first.meta.start_frame, region.start_frame);
    assert_eq!(first.meta.end_frame, region.end_frame);
    assert_eq!(first.meta.width, 320);

    let second = region_image(&catalog, &config, region, ImageKind::Spectrogram, &opts).unwrap();
    assert!(second.cached);
    assert_eq!(second.path, first.path);
    assert_eq!(second.meta, first.meta);

    let wave = region_image(&catalog, &config, region, ImageKind::Waveform, &opts).unwrap();
    assert_ne!(wave.path, first.path);
    assert!(!wave.cached);
}
