//! Comparison lifecycle at the ledger boundary. Every test uses its own
//! temporary ledger file.

use sl_ledger::{
    Action, Actor, Ledger, LedgerError, ListFilter, Loudness, NewAudio, NewCandidate, NewComparison,
    State, SwitchMode, Via, Write,
};
use std::path::{Path, PathBuf};

fn audio(dir: &Path, name: &str) -> NewAudio {
    let path = dir.join(name);
    std::fs::write(&path, b"RIFF").unwrap();
    NewAudio {
        path,
        duration_s: 4.0,
        sample_rate: 48_000,
        channels: 2,
        loudness: Some(Loudness { basis: "lufs_i".into(), db: -23.0 }),
        gain_db: Some(-1.5),
        peaks: vec![-40, 40, -90, 100],
    }
}

fn candidate(dir: &Path, title: &str, file: &str) -> NewCandidate {
    NewCandidate {
        label: None,
        title: title.into(),
        note: Some(format!("{title} note")),
        region_key: Some(format!("water:{file}:0-192000")),
        recipe_id: None,
        solo: Some(audio(dir, file)),
        scene: None,
    }
}

fn spec(dir: &Path, brief: &str) -> NewComparison {
    NewComparison {
        project_id: "2026-12-fixture-project".into(),
        brief_id: brief.into(),
        brief_title: Some("Wake at push off".into()),
        title: "Close wake".into(),
        round_label: Some("Round 1".into()),
        question: Some("Which wake sits closest to the glass?".into()),
        switch_mode: SwitchMode::Aligned,
        candidates: vec![
            candidate(dir, "Current bed", &format!("{brief}-a.wav")),
            candidate(dir, "Close natural wake", &format!("{brief}-b.wav")),
            candidate(dir, "Glassy tail", &format!("{brief}-c.wav")),
        ],
        recommendation: Some(("B".into(), Some("Least fizz above 8 kHz".into()))),
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    path: PathBuf,
}

impl Fixture {
    fn new() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("08 Docs").join("Ledger").join("ledger.sqlite");
        Fixture { dir, path }
    }

    fn create(&self, brief: &str) -> (Ledger, String) {
        let mut ledger = Ledger::open_or_create(&self.path).unwrap();
        let id = ledger.create_comparison(&spec(self.dir.path(), brief)).unwrap().id;
        (ledger, id)
    }
}

fn human(revision: i64) -> Write {
    Write { revision, actor: Actor::Human, via: Via::Page }
}

fn agent(revision: i64) -> Write {
    Write { revision, actor: Actor::Agent, via: Via::Cli }
}

#[test]
fn a_new_comparison_is_open_at_revision_one_with_labels_in_order() {
    let fx = Fixture::new();
    let (ledger, id) = fx.create("wake");
    assert!(sl_ledger::is_comparison_id(&id), "{id}");
    let c = ledger.comparison(&id).unwrap();
    assert_eq!(c.state, State::Open);
    assert_eq!(c.revision, 1);
    assert_eq!(c.chosen, None);
    assert!(!c.can_undo);
    assert_eq!(c.last_write.action, Action::Create);
    assert_eq!(c.candidates.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(), ["A", "B", "C"]);
    let b = c.candidate("B").unwrap();
    assert_eq!(b.title, "Close natural wake");
    let solo = b.solo.as_ref().unwrap();
    assert!(sl_ledger::is_asset_id(&solo.asset_id), "{}", solo.asset_id);
    assert_eq!(solo.gain_db, Some(-1.5));
    assert!(solo.is_available());
    assert!(b.scene.is_none());
    assert_eq!(ledger.peaks(&solo.asset_id).unwrap(), vec![-40, 40, -90, 100]);
    assert_eq!(c.brief_title.as_deref(), Some("Wake at push off"));
}

#[test]
fn a_stale_revision_is_refused_and_the_prior_choice_stays() {
    let fx = Fixture::new();
    let (mut ledger, id) = fx.create("wake");
    // The page and an old tab both loaded revision 1.
    let chosen = ledger.choose(&id, "B", None, &human(1)).unwrap();
    assert_eq!((chosen.state, chosen.chosen.as_deref(), chosen.revision), (State::Chosen, Some("B"), 2));

    let refused = ledger.choose(&id, "A", None, &human(1)).unwrap_err();
    assert!(matches!(refused, LedgerError::StaleRevision { presented: 1, current: 2 }), "{refused:?}");
    assert_eq!(refused.code(), "stale_revision");

    let c = ledger.comparison(&id).unwrap();
    assert_eq!((c.state, c.chosen.as_deref(), c.revision), (State::Chosen, Some("B"), 2));
    assert_eq!(ledger.history(&id).unwrap().len(), 2, "a refused write leaves no row");

    // Every kind of write is held to the same check.
    assert!(matches!(ledger.reject_all(&id, None, &agent(1)), Err(LedgerError::StaleRevision { .. })));
    assert!(matches!(ledger.note(&id, "late", &agent(1)), Err(LedgerError::StaleRevision { .. })));
    assert!(matches!(ledger.undo(&id, &agent(1)), Err(LedgerError::StaleRevision { .. })));
    assert!(matches!(ledger.choose(&id, "A", None, &human(3)), Err(LedgerError::StaleRevision { .. })));
    assert_eq!(ledger.comparison(&id).unwrap().revision, 2);
}

#[test]
fn a_choice_survives_closing_and_reopening_the_ledger() {
    let fx = Fixture::new();
    let (mut ledger, id) = fx.create("wake");
    ledger.choose(&id, "C", Some("keep the tail"), &human(1)).unwrap();
    drop(ledger);

    let reopened = Ledger::open(&fx.path).unwrap();
    let c = reopened.comparison(&id).unwrap();
    assert_eq!((c.state, c.chosen.as_deref(), c.revision), (State::Chosen, Some("C"), 2));
    assert_eq!(c.note.as_deref(), Some("keep the tail"));
    assert_eq!(c.last_write.actor, Actor::Human);
    assert_eq!(c.last_write.via, Via::Page);
}

#[test]
fn undo_restores_the_prior_state_as_a_new_revision() {
    let fx = Fixture::new();
    let (mut ledger, id) = fx.create("wake");
    ledger.choose(&id, "A", None, &human(1)).unwrap();
    ledger.choose(&id, "B", None, &human(2)).unwrap();

    let undone = ledger.undo(&id, &human(3)).unwrap();
    assert_eq!((undone.state, undone.chosen.as_deref(), undone.revision), (State::Chosen, Some("A"), 4));
    assert_eq!(undone.last_write.action, Action::Undo);
    assert!(undone.can_undo);

    let undone = ledger.undo(&id, &human(4)).unwrap();
    assert_eq!((undone.state, undone.chosen, undone.revision), (State::Open, None, 5));
    assert!(!undone.can_undo);

    assert!(matches!(ledger.undo(&id, &human(5)), Err(LedgerError::NothingToUndo)));
    assert_eq!(ledger.comparison(&id).unwrap().revision, 5);

    // History keeps every revision; nothing is rewritten.
    let history = ledger.history(&id).unwrap();
    assert_eq!(history.iter().map(|h| h.revision).collect::<Vec<_>>(), [1, 2, 3, 4, 5]);
    assert_eq!(history[2].chosen.as_deref(), Some("B"));
    assert_eq!(history[3].restores_revision, Some(2));
    assert_eq!(history[4].restores_revision, Some(1));

    // A decision after an undo is undone back to the state it replaced.
    ledger.reject_all(&id, None, &human(5)).unwrap();
    let back = ledger.undo(&id, &human(6)).unwrap();
    assert_eq!((back.state, back.revision), (State::Open, 7));
}

#[test]
fn reading_records_nothing_so_a_closed_page_leaves_the_comparison_open() {
    let fx = Fixture::new();
    let (ledger, id) = fx.create("wake");
    let before = std::fs::metadata(&fx.path).unwrap().modified().unwrap();
    for _ in 0..5 {
        let reader = Ledger::open(&fx.path).unwrap();
        let c = reader.comparison(&id).unwrap();
        let _ = reader.history(&id).unwrap();
        let _ = reader.list(&ListFilter::default()).unwrap();
        assert_eq!((c.state, c.revision), (State::Open, 1));
    }
    let c = ledger.comparison(&id).unwrap();
    assert_eq!((c.state, c.revision, c.chosen), (State::Open, 1, None));
    assert_eq!(ledger.history(&id).unwrap().len(), 1);
    assert_eq!(std::fs::metadata(&fx.path).unwrap().modified().unwrap(), before);
}

#[test]
fn rejecting_all_keeps_those_candidates_out_for_the_brief() {
    let fx = Fixture::new();
    let (mut ledger, wake) = fx.create("wake");
    let other = ledger.create_comparison(&spec(fx.dir.path(), "crossing")).unwrap().id;
    assert!(ledger.rejected_for_brief("2026-12-fixture-project", "wake").unwrap().is_empty());

    let c = ledger.reject_all(&wake, Some("all too fizzy"), &human(1)).unwrap();
    assert_eq!((c.state, c.chosen, c.revision), (State::None, None, 2));

    let rejected = ledger.rejected_for_brief("2026-12-fixture-project", "wake").unwrap();
    assert_eq!(rejected.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(), ["A", "B", "C"]);
    assert_eq!(rejected[1].region_key.as_deref(), Some("water:wake-b.wav:0-192000"));
    assert_eq!(rejected[1].comparison_id, wake);
    assert_eq!(rejected[1].note.as_deref(), Some("all too fizzy"));
    assert!(rejected[1].solo_path.as_ref().unwrap().ends_with("wake-b.wav"));
    // Another brief, and another project, are untouched.
    assert!(ledger.rejected_for_brief("2026-12-fixture-project", "crossing").unwrap().is_empty());
    assert!(ledger.rejected_for_brief("another-project", "wake").unwrap().is_empty());
    assert_eq!(ledger.comparison(&other).unwrap().state, State::Open);

    // Undo lifts the rejection; choosing after a rejection lifts it as well.
    ledger.undo(&wake, &human(2)).unwrap();
    assert!(ledger.rejected_for_brief("2026-12-fixture-project", "wake").unwrap().is_empty());
    ledger.reject_all(&wake, None, &human(3)).unwrap();
    assert_eq!(ledger.rejected_for_brief("2026-12-fixture-project", "wake").unwrap().len(), 3);
    ledger.choose(&wake, "A", None, &human(4)).unwrap();
    assert!(ledger.rejected_for_brief("2026-12-fixture-project", "wake").unwrap().is_empty());
}

#[test]
fn a_note_keeps_the_decision_and_is_undone_with_it() {
    let fx = Fixture::new();
    let (mut ledger, id) = fx.create("wake");
    let c = ledger.note(&id, "  B feels closest\n", &human(1)).unwrap();
    assert_eq!((c.state, c.revision, c.note.as_deref()), (State::Open, 2, Some("B feels closest")));

    let c = ledger.choose(&id, "B", None, &human(2)).unwrap();
    assert_eq!((c.state, c.note.as_deref()), (State::Chosen, Some("B feels closest")));

    let c = ledger.note(&id, "", &agent(3)).unwrap();
    assert_eq!((c.state, c.chosen.as_deref(), c.note, c.revision), (State::Chosen, Some("B"), None, 4));

    let c = ledger.undo(&id, &human(4)).unwrap();
    assert_eq!((c.state, c.note.as_deref(), c.revision), (State::Chosen, Some("B feels closest"), 5));
}

#[test]
fn the_recommendation_stays_apart_from_the_choice() {
    let fx = Fixture::new();
    let (mut ledger, id) = fx.create("wake");
    let c = ledger.comparison(&id).unwrap();
    let pick = c.recommendation.unwrap();
    assert_eq!((pick.label.as_str(), pick.reason.as_deref()), ("B", Some("Least fizz above 8 kHz")));
    assert_eq!(c.state, State::Open, "a recommendation is no choice");

    let c = ledger.choose(&id, "A", None, &human(1)).unwrap();
    assert_eq!(c.chosen.as_deref(), Some("A"));
    assert_eq!(c.recommendation.unwrap().label, "B");
    assert_eq!(c.last_write.actor, Actor::Human);

    let c = ledger.choose(&id, "B", None, &agent(2)).unwrap();
    assert_eq!((c.last_write.actor, c.last_write.via), (Actor::Agent, Via::Cli));
    let history = ledger.history(&id).unwrap();
    assert_eq!(history[1].actor, Actor::Human);
    assert_eq!(history[2].actor, Actor::Agent);
}

#[test]
fn a_write_in_one_process_is_seen_and_enforced_in_another() {
    let fx = Fixture::new();
    let (mut page, id) = fx.create("wake");
    let mut cli = Ledger::open(&fx.path).unwrap();

    page.choose(&id, "B", None, &human(1)).unwrap();
    let seen = cli.comparison(&id).unwrap();
    assert_eq!((seen.chosen.as_deref(), seen.revision), (Some("B"), 2));
    assert!(matches!(cli.choose(&id, "A", None, &agent(1)), Err(LedgerError::StaleRevision { .. })));

    cli.undo(&id, &agent(2)).unwrap();
    let seen = page.comparison(&id).unwrap();
    assert_eq!((seen.state, seen.revision), (State::Open, 3));
}

#[test]
fn two_writers_with_the_same_revision_cannot_both_win() {
    let fx = Fixture::new();
    let (_ledger, id) = fx.create("wake");
    let handles: Vec<_> = ["A", "B", "C", "A", "B", "C"]
        .into_iter()
        .map(|label| {
            let (path, id) = (fx.path.clone(), id.clone());
            std::thread::spawn(move || {
                let mut ledger = Ledger::open(&path).unwrap();
                ledger.choose(&id, label, None, &human(1)).map(|c| c.chosen.unwrap())
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    let winners: Vec<_> = results.iter().filter_map(|r| r.as_ref().ok()).collect();
    assert_eq!(winners.len(), 1, "{results:?}");
    assert!(results.iter().filter(|r| r.is_err()).all(|r| matches!(r, Err(LedgerError::StaleRevision { .. }))));
    let c = Ledger::open(&fx.path).unwrap().comparison(&id).unwrap();
    assert_eq!((c.revision, c.chosen.as_ref()), (2, Some(winners[0])));
}

#[test]
fn a_refused_write_changes_nothing() {
    let fx = Fixture::new();
    let (mut ledger, id) = fx.create("wake");
    let err = ledger.choose(&id, "D", Some("typo"), &human(1)).unwrap_err();
    assert!(matches!(err, LedgerError::UnknownCandidate(ref l) if l == "D"), "{err:?}");
    let c = ledger.comparison(&id).unwrap();
    assert_eq!((c.state, c.revision, c.note), (State::Open, 1, None));
    assert!(matches!(ledger.choose("cmp-aaaaaaaa", "A", None, &human(1)), Err(LedgerError::NotFound(_))));
    assert!(matches!(ledger.comparison("cmp-aaaaaaaa"), Err(LedgerError::NotFound(_))));
}

#[test]
fn assets_resolve_only_inside_their_own_comparison() {
    let fx = Fixture::new();
    let (mut ledger, wake) = fx.create("wake");
    let other = ledger.create_comparison(&spec(fx.dir.path(), "crossing")).unwrap();
    let wake_asset = ledger.comparison(&wake).unwrap().candidates[0].solo.clone().unwrap();
    let other_asset = other.candidates[0].solo.clone().unwrap();

    assert_eq!(ledger.asset(&wake, &wake_asset.asset_id).unwrap(), Some(wake_asset));
    assert_eq!(ledger.asset(&wake, &other_asset.asset_id).unwrap(), None);
    assert_eq!(ledger.asset(&wake, "aud-aaaaaaaaaaaaaaaa").unwrap(), None);
}

#[test]
fn list_filters_by_brief_and_state() {
    let fx = Fixture::new();
    let (mut ledger, wake) = fx.create("wake");
    let crossing = ledger.create_comparison(&spec(fx.dir.path(), "crossing")).unwrap().id;
    ledger.choose(&wake, "B", None, &human(1)).unwrap();

    let all = ledger.list(&ListFilter::default()).unwrap();
    assert_eq!(all.len(), 2);
    let wake_only = ledger
        .list(&ListFilter { brief_id: Some("wake".into()), ..Default::default() })
        .unwrap();
    assert_eq!(wake_only.len(), 1);
    assert_eq!(wake_only[0].id, wake);
    assert_eq!(wake_only[0].chosen.as_deref(), Some("B"));
    assert_eq!(wake_only[0].recommended.as_deref(), Some("B"));
    assert_eq!(wake_only[0].candidates, ["A", "B", "C"]);
    let open = ledger
        .list(&ListFilter { state: Some(State::Open), ..Default::default() })
        .unwrap();
    assert_eq!(open.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), [crossing.as_str()]);
}

#[test]
fn a_malformed_comparison_is_refused_whole() {
    let fx = Fixture::new();
    let mut ledger = Ledger::open_or_create(&fx.path).unwrap();
    let dir = fx.dir.path();

    let mut no_audio = spec(dir, "wake");
    no_audio.candidates[1].solo = None;
    assert!(matches!(ledger.create_comparison(&no_audio), Err(LedgerError::Invalid(_))));

    let mut half_labelled = spec(dir, "wake");
    half_labelled.candidates[0].label = Some("A".into());
    assert!(matches!(ledger.create_comparison(&half_labelled), Err(LedgerError::Invalid(_))));

    let mut repeated = spec(dir, "wake");
    for c in repeated.candidates.iter_mut() {
        c.label = Some("B".into());
    }
    assert!(matches!(ledger.create_comparison(&repeated), Err(LedgerError::Invalid(_))));

    let mut bad_pick = spec(dir, "wake");
    bad_pick.recommendation = Some(("F".into(), None));
    assert!(matches!(ledger.create_comparison(&bad_pick), Err(LedgerError::Invalid(_))));

    let mut bad_brief = spec(dir, "wake");
    bad_brief.brief_id = "../wake".into();
    assert!(matches!(ledger.create_comparison(&bad_brief), Err(LedgerError::Invalid(_))));

    assert!(ledger.list(&ListFilter::default()).unwrap().is_empty(), "nothing was half saved");

    // Labels kept from an earlier round are accepted as given.
    let mut kept = spec(dir, "wake");
    for (c, label) in kept.candidates.iter_mut().zip(["B", "D", "E"]) {
        c.label = Some(label.into());
    }
    kept.recommendation = Some(("D".into(), None));
    let c = ledger.create_comparison(&kept).unwrap();
    assert_eq!(c.candidates.iter().map(|c| c.label.as_str()).collect::<Vec<_>>(), ["B", "D", "E"]);
}

#[test]
fn opening_a_missing_ledger_creates_nothing() {
    let fx = Fixture::new();
    assert!(matches!(Ledger::open(&fx.path), Err(LedgerError::Absent(_))));
    assert!(!fx.path.exists());
    assert!(!fx.path.parent().unwrap().exists());
}
