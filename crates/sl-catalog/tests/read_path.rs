//! The read path used by every query: a short read of a settled catalog
//! creates no lock or log files next to it, notices when a writer changed the
//! file underneath it, still sees a writer's committed rows while one is
//! active, and takes coverage from the value stored when the last job finished.

mod fixtures;

use fixtures::*;
use sl_catalog::{
    analyze_pending, scan_library, AnalyzeOptions, Catalog, CatalogError, Control, JournalMode,
    Progress, ScanOptions,
};
use sl_core::Config;
use std::path::Path;

fn scan(catalog: &mut Catalog, config: &Config) {
    let opts = ScanOptions { threads: 2, batch_size: 4, verify: false };
    scan_library(catalog, &config.libraries[0], &config.libraries, &opts, &mut |_p: &Progress| Control::Continue)
        .unwrap();
}

fn side_files(db: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(db.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with("-wal") || n.ends_with("-shm"))
        .collect();
    names.sort();
    names
}

fn library_with_three_files() -> TestLibrary {
    let lib = TestLibrary::new();
    write_wav_file(&lib.path("Long Wash.wav"), &stereo(&noise(1, 12.0, 0.2)), 2, &[]);
    write_wav_file(&lib.path("Short Hit.wav"), &hit(2, 1.5), 1, &[]);
    write_wav_file(&lib.path("Other Hit.wav"), &hit(3, 2.0), 1, &[]);
    lib.write_sheet("list.csv", &[("Long Wash.wav", "wash"), ("Never Extracted.wav", "missing take")]);
    lib
}

/// Make the catalog file look untouched for a while, as it is between jobs.
fn age(db: &Path) {
    let file = std::fs::OpenOptions::new().write(true).open(db).unwrap();
    file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(30)).unwrap();
}

#[test]
fn reading_a_settled_catalog_creates_no_side_files() {
    let lib = library_with_three_files();
    let config = lib.config(Some("list.csv"));
    let path = lib.catalog_path("catalog");
    {
        let mut catalog = Catalog::open(&path, JournalMode::Wal).unwrap();
        scan(&mut catalog, &config);
    }
    assert!(side_files(&path).is_empty(), "the writer left files behind: {:?}", side_files(&path));
    age(&path);

    let reader = Catalog::open_settled(&path).unwrap();
    assert_eq!(reader.coverage().unwrap().playable, 3);
    assert_eq!(reader.search_text("wash", sl_catalog::MatchMode::All, 5, 0).unwrap().len(), 1);
    assert!(
        side_files(&path).is_empty(),
        "a read with no writer active created {:?}",
        side_files(&path)
    );
    assert!(reader.read_is_valid());
    // The reader can never write.
    assert!(reader.meta_set("probe", "x").is_err());
}

#[test]
fn a_settled_read_is_void_once_a_writer_changes_the_file() {
    let lib = library_with_three_files();
    let config = lib.config(Some("list.csv"));
    let path = lib.catalog_path("catalog");
    {
        let mut catalog = Catalog::open(&path, JournalMode::Wal).unwrap();
        scan(&mut catalog, &config);
    }
    age(&path);
    let reader = Catalog::open_settled(&path).unwrap();
    assert!(reader.read_is_valid());
    {
        let writer = Catalog::open(&path, JournalMode::Wal).unwrap();
        writer.meta_set("probe", "x").unwrap();
        // While the writer holds rows in its log the read is already void.
        assert!(!reader.read_is_valid());
    }
    // The writer folded its log into the file on close: still void.
    assert!(!reader.read_is_valid());
    // A locked reader is always valid and sees the new row.
    let locked = Catalog::open_existing(&path).unwrap();
    assert!(locked.read_is_valid());
    assert_eq!(locked.meta_get("probe").unwrap().as_deref(), Some("x"));
}

#[test]
fn an_unsettled_catalog_is_read_through_the_writers_log() {
    let lib = library_with_three_files();
    let config = lib.config(Some("list.csv"));
    let path = lib.catalog_path("catalog");
    let mut writer = Catalog::open(&path, JournalMode::Wal).unwrap();
    scan(&mut writer, &config);
    // The writer is still open, so its rows live in the write-ahead log.
    let reader = Catalog::open_settled(&path).unwrap();
    assert_eq!(reader.coverage().unwrap().playable, 3);
    assert_eq!(reader.coverage().unwrap().listed, 4);
    assert!(reader.read_is_valid());
}

#[test]
fn coverage_is_stored_when_a_job_finishes_and_recounted_after_an_interrupted_one() {
    let lib = library_with_three_files();
    let config = lib.config(Some("list.csv"));
    let path = lib.catalog_path("catalog");
    let mut catalog = Catalog::open(&path, JournalMode::Wal).unwrap();
    scan(&mut catalog, &config);

    let stored: sl_core::Coverage =
        serde_json::from_str(&catalog.meta_get("coverage").unwrap().expect("coverage stored after the scan")).unwrap();
    assert_eq!(stored, catalog.count_coverage().unwrap());
    assert_eq!(stored.playable, 3);
    assert_eq!(stored.listed_only, 1);

    // An interrupted job leaves no stored value, so readers recount.
    let stopped = analyze_pending(
        &mut catalog,
        &config,
        &AnalyzeOptions { threads: 1, ..AnalyzeOptions::default() },
        &mut |p: &Progress| if p.done >= 1 { Control::Stop } else { Control::Continue },
    );
    assert!(matches!(stopped, Err(CatalogError::Interrupted)));
    assert!(catalog.meta_get("coverage").unwrap().is_none());
    let recounted = catalog.coverage().unwrap();
    assert!(recounted.analyzed >= 1 && recounted.regions > 0, "{recounted:?}");
    assert_eq!(recounted, catalog.count_coverage().unwrap());

    analyze_pending(&mut catalog, &config, &AnalyzeOptions::default(), &mut |_p| Control::Continue).unwrap();
    let stored: sl_core::Coverage =
        serde_json::from_str(&catalog.meta_get("coverage").unwrap().expect("coverage stored after analysis")).unwrap();
    assert_eq!(stored.analyzed, 3);
    assert_eq!(stored, catalog.count_coverage().unwrap());
}
