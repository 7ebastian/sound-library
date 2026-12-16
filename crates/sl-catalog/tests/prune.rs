//! Integration tests for pruning unconfigured libraries from the catalog.

mod fixtures;

use fixtures::*;
use sl_catalog::{
    analyze_pending, scan_library, AnalyzeOptions, Catalog, Control, FileFilter, JournalMode,
    MatchMode, Progress, PruneReport, RegionFilter, ScanOptions,
};
use sl_core::{Config, JournalPref, LibraryConfig};
use std::path::PathBuf;

fn build_two_library_catalog() -> (tempfile::TempDir, PathBuf, Config) {
    let dir = tempfile::tempdir().unwrap();
    let keep_root = dir.path().join("Sound Library").join("Keep Pack");
    let stale_root = dir.path().join("Sound Library").join("Stale Pack");
    std::fs::create_dir_all(&keep_root).unwrap();
    std::fs::create_dir_all(&stale_root).unwrap();

    // Keep library: 2 playable WAVs + 1 sheet with a listed-only row.
    write_wav_file(
        &keep_root.join("Keep Surf Wash.wav"),
        &stereo(&noise(1, 6.0, 0.25)),
        2,
        &[bext("keep surf wash coastal foam")],
    );
    write_wav_file(
        &keep_root.join("Keep Glass Hit.wav"),
        &hit(2, 1.5),
        1,
        &[ixml(&[("FXNAME", "Keep Glass Chime")])],
    );
    std::fs::write(
        keep_root.join("keep.csv"),
        "Filename,Description,Category,CatID\n\"Keep Surf Wash.wav\",\"keep ocean surf\",\"WATER\",\"WATRKeep\"\n\"Keep Unextracted.wav\",\"keep listed only\",\"WATER\",\"WATRKeep\"\n",
    )
    .unwrap();

    // Stale library: 2 playable WAVs + 1 sheet with a listed-only row.
    write_wav_file(
        &stale_root.join("Stale Thunder Rumble.wav"),
        &stereo(&noise(3, 6.0, 0.25)),
        2,
        &[bext("stale thunder rumble storm")],
    );
    write_wav_file(
        &stale_root.join("Stale Metal Clang.wav"),
        &hit(4, 1.5),
        1,
        &[ixml(&[("FXNAME", "Stale Metal Anvil")])],
    );
    std::fs::write(
        stale_root.join("stale.csv"),
        "Filename,Description,Category,CatID\n\"Stale Thunder Rumble.wav\",\"stale storm thunder\",\"WEATHER\",\"WTHRStale\"\n\"Stale Listed Only.wav\",\"stale orphan row\",\"WEATHER\",\"WTHRStale\"\n",
    )
    .unwrap();

    let data_root = dir.path().join("data");
    let config = Config {
        data_root: data_root.clone(),
        data_volume: None,
        ledger_path: dir.path().join("ledger.sqlite"),
        journal_mode: JournalPref::Wal,
        image_cache_mib: 4,
        worker_socket: None,
        worker_program: None,
        libraries: vec![
            LibraryConfig {
                id: "keep".into(),
                name: Some("Keep Pack".into()),
                root: keep_root,
                sheet: Some(PathBuf::from("keep.csv")),
            },
            LibraryConfig {
                id: "stale".into(),
                name: Some("Stale Pack".into()),
                root: stale_root,
                sheet: Some(PathBuf::from("stale.csv")),
            },
        ],
    };

    let catalog_path = data_root.join("catalog").join("catalog.sqlite");
    let mut catalog = Catalog::open(&catalog_path, JournalMode::Wal).unwrap();
    let scan_opts = ScanOptions { threads: 2, batch_size: 4, verify: false };
    for lib in &config.libraries {
        scan_library(&mut catalog, lib, &config.libraries, &scan_opts, &mut |_p: &Progress| {
            Control::Continue
        })
        .unwrap();
    }
    analyze_pending(
        &mut catalog,
        &config,
        &AnalyzeOptions { threads: 2, ..AnalyzeOptions::default() },
        &mut |_p: &Progress| Control::Continue,
    )
    .unwrap();

    // Add a file_event on a stale file and vector_checkpoint meta keys for both libraries,
    // plus an empty third unconfigured library with a stale job and checkpoint key.
    let stale_file_id = catalog
        .files(&FileFilter { library: Some("stale".into()), ..FileFilter::default() })
        .unwrap()[0]
        .id;
    catalog
        .conn()
        .execute(
            "INSERT INTO file_events(file_id, kind, detail, at) VALUES (?1, 'changed', 'test', 100)",
            [stale_file_id],
        )
        .unwrap();
    catalog.meta_set("vector_checkpoint:keep", "{\"checkpoint\":\"keep-sha\"}").unwrap();
    catalog.meta_set("vector_checkpoint:stale", "{\"checkpoint\":\"stale-sha\"}").unwrap();

    catalog
        .conn()
        .execute(
            "INSERT INTO libraries(id, name) VALUES ('ghost', 'Ghost Pack')",
            [],
        )
        .unwrap();
    let ghost_job = catalog.job_start("scan", Some("ghost"), 0).unwrap();
    catalog.job_finish(ghost_job, "completed", None).unwrap();
    catalog.meta_set("vector_checkpoint:ghost", "{\"checkpoint\":\"ghost-sha\"}").unwrap();

    (dir, catalog_path, config)
}

fn table_count(catalog: &Catalog, sql: &str) -> i64 {
    catalog.conn().query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn prune_dry_run_reports_exact_counts_without_mutating_and_real_prune_cleans_all_stale_state() {
    let (_dir, catalog_path, _config) = build_two_library_catalog();
    let mut catalog = Catalog::open(&catalog_path, JournalMode::Wal).unwrap();

    let expected_keep_files = catalog
        .files(&FileFilter { library: Some("keep".into()), ..FileFilter::default() })
        .unwrap()
        .len() as u64;
    let expected_keep_regions = catalog
        .region_count(&RegionFilter {
            library: Some("keep".into()),
            include_stale: true,
            ..RegionFilter::default()
        })
        .unwrap();
    let expected_stale_files = catalog
        .files(&FileFilter { library: Some("stale".into()), ..FileFilter::default() })
        .unwrap()
        .len() as u64;
    let expected_stale_regions = catalog
        .region_count(&RegionFilter {
            library: Some("stale".into()),
            include_stale: true,
            ..RegionFilter::default()
        })
        .unwrap();
    assert_eq!(expected_keep_files, 3);
    assert_eq!(expected_stale_files, 3);
    assert!(expected_keep_regions > 0);
    assert!(expected_stale_regions > 0);
    assert!(catalog.meta_get("coverage").unwrap().is_some());
    assert!(!catalog.search_text("thunder", MatchMode::All, 10, 0).unwrap().is_empty());
    assert!(!catalog.search_text("surf", MatchMode::All, 10, 0).unwrap().is_empty());

    // 1. Dry run reports exact counts without mutating anything.
    let dry = catalog.prune_unconfigured_libraries(&["keep"], true).unwrap();
    assert_eq!(
        dry,
        PruneReport {
            pruned_libraries: vec!["ghost".into(), "stale".into()],
            files_removed: expected_stale_files,
            regions_removed: expected_stale_regions,
            dry_run: true,
        }
    );
    assert_eq!(
        catalog
            .files(&FileFilter { library: Some("stale".into()), ..FileFilter::default() })
            .unwrap()
            .len() as u64,
        expected_stale_files
    );
    assert_eq!(
        catalog
            .region_count(&RegionFilter {
                library: Some("stale".into()),
                include_stale: true,
                ..RegionFilter::default()
            })
            .unwrap(),
        expected_stale_regions
    );
    assert!(!catalog.search_text("thunder", MatchMode::All, 10, 0).unwrap().is_empty());
    assert!(catalog.meta_get("vector_checkpoint:stale").unwrap().is_some());
    assert!(catalog.meta_get("vector_checkpoint:ghost").unwrap().is_some());
    assert!(catalog.meta_get("coverage").unwrap().is_some());

    // 2. Real prune deletes stale + ghost cleanly inside a transaction.
    let pruned = catalog.prune_unconfigured_libraries(&["keep"], false).unwrap();
    assert_eq!(
        pruned,
        PruneReport {
            pruned_libraries: vec!["ghost".into(), "stale".into()],
            files_removed: expected_stale_files,
            regions_removed: expected_stale_regions,
            dry_run: false,
        }
    );

    // Stale and ghost rows are completely removed across every table.
    assert_eq!(table_count(&catalog, "SELECT COUNT(*) FROM libraries WHERE id IN ('stale','ghost')"), 0);
    assert_eq!(table_count(&catalog, "SELECT COUNT(*) FROM files WHERE library_id IN ('stale','ghost')"), 0);
    assert_eq!(table_count(&catalog, "SELECT COUNT(*) FROM sheet_rows WHERE library_id IN ('stale','ghost')"), 0);
    assert_eq!(table_count(&catalog, "SELECT COUNT(*) FROM jobs WHERE library_id IN ('stale','ghost')"), 0);
    assert_eq!(
        table_count(&catalog, "SELECT COUNT(*) FROM file_fields WHERE file_id NOT IN (SELECT id FROM files)"),
        0
    );
    assert_eq!(
        table_count(&catalog, "SELECT COUNT(*) FROM file_events WHERE file_id NOT IN (SELECT id FROM files)"),
        0
    );
    assert_eq!(
        table_count(&catalog, "SELECT COUNT(*) FROM regions WHERE file_id NOT IN (SELECT id FROM files)"),
        0
    );
    assert_eq!(
        table_count(&catalog, "SELECT COUNT(*) FROM file_analysis WHERE file_id NOT IN (SELECT id FROM files)"),
        0
    );
    assert_eq!(
        table_count(&catalog, "SELECT COUNT(*) FROM file_peaks WHERE file_id NOT IN (SELECT id FROM files)"),
        0
    );
    assert!(catalog.search_text("thunder", MatchMode::All, 10, 0).unwrap().is_empty());
    assert!(catalog.search_text("anvil", MatchMode::All, 10, 0).unwrap().is_empty());
    assert!(catalog.meta_get("vector_checkpoint:stale").unwrap().is_none());
    assert!(catalog.meta_get("vector_checkpoint:ghost").unwrap().is_none());
    // Cached coverage was cleared so coverage() recomputes fresh.
    assert!(catalog.meta_get("coverage").unwrap().is_none());

    // Configured library remains 100% intact and queryable.
    assert_eq!(
        catalog
            .files(&FileFilter { library: Some("keep".into()), ..FileFilter::default() })
            .unwrap()
            .len() as u64,
        expected_keep_files
    );
    assert_eq!(
        catalog
            .region_count(&RegionFilter {
                library: Some("keep".into()),
                include_stale: true,
                ..RegionFilter::default()
            })
            .unwrap(),
        expected_keep_regions
    );
    assert_eq!(catalog.search_text("surf", MatchMode::All, 10, 0).unwrap().len(), 1);
    assert_eq!(catalog.search_text("chime", MatchMode::All, 10, 0).unwrap().len(), 1);
    assert_eq!(
        catalog.meta_get("vector_checkpoint:keep").unwrap().as_deref(),
        Some("{\"checkpoint\":\"keep-sha\"}")
    );

    let cov = catalog.coverage().unwrap();
    assert_eq!(cov.libraries.len(), 1);
    assert_eq!(cov.libraries[0].library, "keep");
    assert_eq!(cov.playable, 2);
    assert_eq!(cov.listed, 3);
    assert_eq!(cov.regions, expected_keep_regions);

    // SQLite integrity and foreign key checks pass.
    assert!(catalog.integrity_ok().unwrap());
    let fk_errors: i64 = catalog
        .conn()
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .query_map([], |_r| Ok(()))
        .unwrap()
        .count() as i64;
    assert_eq!(fk_errors, 0);

    // 3. Re-running prune is a clean no-op.
    let again = catalog.prune_unconfigured_libraries(&["keep"], false).unwrap();
    assert_eq!(
        again,
        PruneReport {
            pruned_libraries: Vec::new(),
            files_removed: 0,
            regions_removed: 0,
            dry_run: false,
        }
    );
}
