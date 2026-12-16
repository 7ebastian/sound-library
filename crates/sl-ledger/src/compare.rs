//! Comparisons: labelled candidates for one brief, the agent's recommendation
//! and the decision history.
//!
//! Lifecycle. A comparison is `open` until a decision lands, then `chosen` or
//! `none`. Every write (choose, reject all, note, undo) adds one revision and
//! is refused unless it presents the current one. Undo adds a revision that
//! restores the state before the latest decision still in effect. Reading
//! never writes, so closing the review page records nothing.

use crate::{Ledger, LedgerError, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sl_core::now_unix;
use sl_core::text::sanitize_bounded;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// Labels run from A to H: one key each on the review page, clear of its
/// other shortcuts.
pub const MAX_CANDIDATES: usize = 8;
const MAX_ID_BYTES: usize = 96;
const MAX_TITLE_BYTES: usize = 200;
const MAX_NOTE_BYTES: usize = 2000;
const MAX_PEAK_VALUES: usize = 8192;

macro_rules! text_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($variant),+ }

        impl $name {
            pub fn as_str(&self) -> &'static str {
                match self { $($name::$variant => $text),+ }
            }

            pub fn parse(text: &str) -> Option<$name> {
                match text { $($text => Some($name::$variant),)+ _ => None }
            }
        }
    };
}

text_enum!(
    /// Where a comparison stands.
    State { Open => "open", Chosen => "chosen", None => "none" }
);
text_enum!(
    /// The listening context of one audio file.
    Variant { Solo => "solo", Scene => "scene" }
);
text_enum!(
    /// What switching candidates does to the playback position.
    SwitchMode { Aligned => "aligned", Restart => "restart" }
);
text_enum!(
    /// Who decided.
    Actor { Human => "human", Agent => "agent" }
);
text_enum!(
    /// Which surface carried the write.
    Via { Page => "page", Cli => "cli" }
);
text_enum!(
    Action { Create => "create", Choose => "choose", RejectAll => "reject_all", Note => "note", Undo => "undo" }
);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Loudness {
    /// `lufs_i` (integrated loudness) or `rms` (level of a clip too short for loudness).
    pub basis: String,
    pub db: f64,
}

/// One audio file of a new candidate, with the facts measured from it.
#[derive(Debug, Clone, PartialEq)]
pub struct NewAudio {
    pub path: PathBuf,
    pub duration_s: f64,
    pub sample_rate: u32,
    pub channels: u16,
    pub loudness: Option<Loudness>,
    pub gain_db: Option<f64>,
    /// Signed (min, max) pairs across the file.
    pub peaks: Vec<i8>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewCandidate {
    /// A single letter A to H. Leave every label empty to have them assigned in order.
    pub label: Option<String>,
    pub title: String,
    pub note: Option<String>,
    pub region_key: Option<String>,
    pub recipe_id: Option<String>,
    pub solo: Option<NewAudio>,
    pub scene: Option<NewAudio>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewComparison {
    pub project_id: String,
    pub brief_id: String,
    pub brief_title: Option<String>,
    pub title: String,
    pub round_label: Option<String>,
    pub question: Option<String>,
    pub switch_mode: SwitchMode,
    pub candidates: Vec<NewCandidate>,
    /// The agent's pick as (label, reason).
    pub recommendation: Option<(String, Option<String>)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Audio {
    pub asset_id: String,
    pub path: PathBuf,
    pub duration_s: f64,
    pub sample_rate: u32,
    pub channels: u16,
    pub loudness: Option<Loudness>,
    pub gain_db: Option<f64>,
}

impl Audio {
    pub fn is_available(&self) -> bool {
        self.path.is_file()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub id: String,
    pub label: String,
    pub title: String,
    pub note: Option<String>,
    pub region_key: Option<String>,
    pub recipe_id: Option<String>,
    pub solo: Option<Audio>,
    pub scene: Option<Audio>,
}

impl Candidate {
    pub fn audio(&self, variant: Variant) -> Option<&Audio> {
        match variant {
            Variant::Solo => self.solo.as_ref(),
            Variant::Scene => self.scene.as_ref(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Recommendation {
    pub label: String,
    pub reason: Option<String>,
}

/// The write that produced the current revision.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WriteInfo {
    pub action: Action,
    pub actor: Actor,
    pub via: Via,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Comparison {
    pub id: String,
    pub project_id: String,
    pub brief_id: String,
    pub brief_title: Option<String>,
    pub title: String,
    pub round_label: Option<String>,
    pub question: Option<String>,
    pub switch_mode: SwitchMode,
    pub state: State,
    /// The token the next write must present.
    pub revision: i64,
    /// Label of the chosen candidate when `state` is `chosen`.
    pub chosen: Option<String>,
    pub note: Option<String>,
    pub can_undo: bool,
    pub last_write: WriteInfo,
    pub recommendation: Option<Recommendation>,
    pub candidates: Vec<Candidate>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Comparison {
    pub fn candidate(&self, label: &str) -> Option<&Candidate> {
        self.candidates.iter().find(|c| c.label == label)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Summary {
    pub id: String,
    pub project_id: String,
    pub brief_id: String,
    pub title: String,
    pub round_label: Option<String>,
    pub state: State,
    pub revision: i64,
    pub chosen: Option<String>,
    pub recommended: Option<String>,
    pub candidates: Vec<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Default)]
pub struct ListFilter {
    pub project_id: Option<String>,
    pub brief_id: Option<String>,
    pub state: Option<State>,
    pub limit: usize,
}

/// One row of a comparison's history.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DecisionRecord {
    pub revision: i64,
    pub action: Action,
    pub state: State,
    pub chosen: Option<String>,
    pub note: Option<String>,
    pub restores_revision: Option<i64>,
    pub actor: Actor,
    pub via: Via,
    pub at: i64,
}

/// A candidate the brief has turned down, with what identifies its source.
#[derive(Debug, Clone, PartialEq)]
pub struct Rejected {
    pub comparison_id: String,
    pub label: String,
    pub title: String,
    pub region_key: Option<String>,
    pub recipe_id: Option<String>,
    pub solo_path: Option<PathBuf>,
    pub scene_path: Option<PathBuf>,
    /// The note in effect on the rejection, usually the reason.
    pub note: Option<String>,
    pub rejected_at: i64,
}

/// Who writes, and the revision they last saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Write {
    pub revision: i64,
    pub actor: Actor,
    pub via: Via,
}

enum Op<'a> {
    Choose { label: &'a str, note: Option<&'a str> },
    RejectAll { note: Option<&'a str> },
    Note { text: &'a str },
    Undo,
}

struct DecisionRow {
    action: Action,
    state: State,
    chosen_candidate_id: Option<String>,
    note_id: Option<i64>,
    restores_revision: Option<i64>,
}

impl Ledger {
    /// Save a new comparison at revision 1, state `open`. Nothing is saved
    /// unless the whole comparison is valid.
    pub fn create_comparison(&mut self, new: &NewComparison) -> Result<Comparison> {
        let plan = Plan::check(new)?;
        let now = now_unix();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = loop {
            let id = random_id(COMPARISON_PREFIX, COMPARISON_ID_LEN);
            let taken: bool =
                tx.query_row("SELECT EXISTS (SELECT 1 FROM comparisons WHERE id = ?1)", [&id], |r| r.get(0))?;
            if !taken {
                break id;
            }
        };
        tx.execute(
            "INSERT INTO briefs (project_id, brief_id, title, created_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (project_id, brief_id) DO UPDATE SET title = COALESCE(excluded.title, title)",
            params![plan.project_id, plan.brief_id, plan.brief_title, now],
        )?;
        tx.execute(
            "INSERT INTO comparisons
                 (id, project_id, brief_id, title, round_label, question, switch_mode, revision, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?8)",
            params![
                id,
                plan.project_id,
                plan.brief_id,
                plan.title,
                plan.round_label,
                plan.question,
                new.switch_mode.as_str(),
                now
            ],
        )?;
        let mut recommended: Option<String> = None;
        for (position, (label, c)) in plan.labels.iter().zip(&plan.candidates).enumerate() {
            let candidate_id = random_id(CANDIDATE_PREFIX, CANDIDATE_ID_LEN);
            tx.execute(
                "INSERT INTO candidates (id, comparison_id, position, label, title, note, region_key, recipe_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![candidate_id, id, position as i64, label, c.title, c.note, c.region_key, c.recipe_id],
            )?;
            for (variant, audio) in [(Variant::Solo, c.solo), (Variant::Scene, c.scene)] {
                let Some(a) = audio else { continue };
                let peaks: Vec<u8> = a.peaks.iter().map(|v| *v as u8).collect();
                tx.execute(
                    "INSERT INTO candidate_audio
                         (id, candidate_id, variant, path, duration_s, sample_rate, channels,
                          loudness_basis, loudness_db, gain_db, peaks)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    params![
                        random_id(ASSET_PREFIX, ASSET_ID_LEN),
                        candidate_id,
                        variant.as_str(),
                        a.path.to_string_lossy(),
                        a.duration_s,
                        a.sample_rate,
                        a.channels,
                        a.loudness.as_ref().map(|l| l.basis.as_str()),
                        a.loudness.as_ref().map(|l| l.db),
                        a.gain_db,
                        peaks
                    ],
                )?;
            }
            if plan.recommendation.as_ref().map(|(l, _)| l == label).unwrap_or(false) {
                recommended = Some(candidate_id);
            }
        }
        if let (Some(candidate_id), Some((_, reason))) = (recommended, &plan.recommendation) {
            tx.execute(
                "INSERT INTO recommendations (comparison_id, candidate_id, reason, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![id, candidate_id, reason, now],
            )?;
        }
        tx.execute(
            "INSERT INTO decisions (comparison_id, revision, action, state, actor, via, created_at)
             VALUES (?1, 1, 'create', 'open', 'agent', 'cli', ?2)",
            params![id, now],
        )?;
        let saved = read_comparison(&tx, &id)?;
        tx.commit()?;
        Ok(saved)
    }

    /// Read a comparison. Never writes.
    pub fn comparison(&self, id: &str) -> Result<Comparison> {
        // One read transaction, so a write landing between the queries cannot
        // produce a mixed view.
        let tx = self.conn.unchecked_transaction()?;
        read_comparison(&tx, id)
    }

    /// Record `label` as the choice. `note` replaces the note in the same revision.
    pub fn choose(&mut self, id: &str, label: &str, note: Option<&str>, write: &Write) -> Result<Comparison> {
        self.write(id, write, Op::Choose { label, note })
    }

    /// Record that none of the candidates will do.
    pub fn reject_all(&mut self, id: &str, note: Option<&str>, write: &Write) -> Result<Comparison> {
        self.write(id, write, Op::RejectAll { note })
    }

    /// Replace the note. Empty text clears it. The decision state is unchanged.
    pub fn note(&mut self, id: &str, text: &str, write: &Write) -> Result<Comparison> {
        self.write(id, write, Op::Note { text })
    }

    /// Restore the state before the latest write still in effect, as a new revision.
    pub fn undo(&mut self, id: &str, write: &Write) -> Result<Comparison> {
        self.write(id, write, Op::Undo)
    }

    /// Every write is one immediate transaction: the revision check and the
    /// new revision are seen by other processes together or not at all.
    fn write(&mut self, id: &str, write: &Write, op: Op) -> Result<Comparison> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (project_id, brief_id, current): (String, String, i64) = tx
            .query_row(
                "SELECT project_id, brief_id, revision FROM comparisons WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .ok_or_else(|| LedgerError::NotFound(id.to_string()))?;
        if write.revision != current {
            return Err(LedgerError::StaleRevision { presented: write.revision, current });
        }
        let now = now_unix();
        let next = current + 1;
        let cur = decision_row(&tx, id, current)?;
        let save_note = |text: Option<&str>| -> Result<Option<i64>> {
            match text {
                None => Ok(cur.note_id),
                Some(text) => match clean_note(text) {
                    None => Ok(None),
                    Some(text) => {
                        tx.execute(
                            "INSERT INTO notes (comparison_id, revision, actor, text, created_at)
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                            params![id, next, write.actor.as_str(), text, now],
                        )?;
                        Ok(Some(tx.last_insert_rowid()))
                    }
                },
            }
        };
        let row = match op {
            Op::Choose { label, note } => {
                let label = label.trim().to_ascii_uppercase();
                let candidate_id: Option<String> = tx
                    .query_row(
                        "SELECT id FROM candidates WHERE comparison_id = ?1 AND label = ?2",
                        params![id, label],
                        |r| r.get(0),
                    )
                    .optional()?;
                let candidate_id = candidate_id.ok_or(LedgerError::UnknownCandidate(label))?;
                DecisionRow {
                    action: Action::Choose,
                    state: State::Chosen,
                    chosen_candidate_id: Some(candidate_id),
                    note_id: save_note(note)?,
                    restores_revision: None,
                }
            }
            Op::RejectAll { note } => DecisionRow {
                action: Action::RejectAll,
                state: State::None,
                chosen_candidate_id: None,
                note_id: save_note(note)?,
                restores_revision: None,
            },
            Op::Note { text } => DecisionRow {
                action: Action::Note,
                state: cur.state,
                chosen_candidate_id: cur.chosen_candidate_id.clone(),
                note_id: save_note(Some(text))?,
                restores_revision: None,
            },
            Op::Undo => {
                let target = undo_target(&tx, id, current, &cur)?.ok_or(LedgerError::NothingToUndo)?;
                let restored = decision_row(&tx, id, target)?;
                DecisionRow { action: Action::Undo, restores_revision: Some(target), ..restored }
            }
        };
        tx.execute(
            "INSERT INTO decisions
                 (comparison_id, revision, action, state, chosen_candidate_id, note_id, restores_revision,
                  actor, via, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                id,
                next,
                row.action.as_str(),
                row.state.as_str(),
                row.chosen_candidate_id,
                row.note_id,
                row.restores_revision,
                write.actor.as_str(),
                write.via.as_str(),
                now
            ],
        )?;
        tx.execute(
            "UPDATE comparisons SET revision = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, next, now],
        )?;
        tx.execute("DELETE FROM rejected_candidates WHERE comparison_id = ?1", [id])?;
        if row.state == State::None {
            tx.execute(
                "INSERT INTO rejected_candidates (project_id, brief_id, comparison_id, candidate_id, revision, rejected_at)
                 SELECT ?2, ?3, comparison_id, id, ?4, ?5 FROM candidates WHERE comparison_id = ?1",
                params![id, project_id, brief_id, next, now],
            )?;
        }
        let saved = read_comparison(&tx, id)?;
        tx.commit()?;
        Ok(saved)
    }

    /// Newest first. A `limit` of 0 returns every match.
    pub fn list(&self, filter: &ListFilter) -> Result<Vec<Summary>> {
        let tx = self.conn.unchecked_transaction()?;
        let limit = if filter.limit == 0 { -1 } else { filter.limit as i64 };
        let mut stmt = tx.prepare(
            "SELECT c.id, c.project_id, c.brief_id, c.title, c.round_label, d.state, c.revision,
                    chosen.label, picked.label, c.created_at, c.updated_at
             FROM comparisons c
             JOIN decisions d ON d.comparison_id = c.id AND d.revision = c.revision
             LEFT JOIN candidates chosen ON chosen.id = d.chosen_candidate_id
             LEFT JOIN recommendations r ON r.comparison_id = c.id
             LEFT JOIN candidates picked ON picked.id = r.candidate_id
             WHERE (?1 IS NULL OR c.project_id = ?1)
               AND (?2 IS NULL OR c.brief_id = ?2)
               AND (?3 IS NULL OR d.state = ?3)
             ORDER BY c.created_at DESC, c.rowid DESC
             LIMIT ?4",
        )?;
        let mut labels = tx.prepare("SELECT label FROM candidates WHERE comparison_id = ?1 ORDER BY position")?;
        let rows = stmt.query_map(
            params![filter.project_id, filter.brief_id, filter.state.map(|s| s.as_str()), limit],
            |r| {
                Ok(Summary {
                    id: r.get(0)?,
                    project_id: r.get(1)?,
                    brief_id: r.get(2)?,
                    title: r.get(3)?,
                    round_label: r.get(4)?,
                    state: parse_column(r, 5, State::parse)?,
                    revision: r.get(6)?,
                    chosen: r.get(7)?,
                    recommended: r.get(8)?,
                    candidates: Vec::new(),
                    created_at: r.get(9)?,
                    updated_at: r.get(10)?,
                })
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let mut summary = row?;
            summary.candidates =
                labels.query_map([&summary.id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            out.push(summary);
        }
        Ok(out)
    }

    /// Every revision of a comparison, oldest first.
    pub fn history(&self, id: &str) -> Result<Vec<DecisionRecord>> {
        let mut stmt = self.conn.prepare(
            "SELECT d.revision, d.action, d.state, c.label, n.text, d.restores_revision, d.actor, d.via, d.created_at
             FROM decisions d
             LEFT JOIN candidates c ON c.id = d.chosen_candidate_id
             LEFT JOIN notes n ON n.id = d.note_id
             WHERE d.comparison_id = ?1
             ORDER BY d.revision",
        )?;
        let rows = stmt.query_map([id], |r| {
            Ok(DecisionRecord {
                revision: r.get(0)?,
                action: parse_column(r, 1, Action::parse)?,
                state: parse_column(r, 2, State::parse)?,
                chosen: r.get(3)?,
                note: r.get(4)?,
                restores_revision: r.get(5)?,
                actor: parse_column(r, 6, Actor::parse)?,
                via: parse_column(r, 7, Via::parse)?,
                at: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Candidates of this brief's comparisons that currently stand rejected,
    /// oldest rejection first.
    pub fn rejected_for_brief(&self, project_id: &str, brief_id: &str) -> Result<Vec<Rejected>> {
        let mut stmt = self.conn.prepare(
            "SELECT r.comparison_id, c.label, c.title, c.region_key, c.recipe_id, solo.path, scene.path,
                    n.text, r.rejected_at
             FROM rejected_candidates r
             JOIN candidates c ON c.id = r.candidate_id
             JOIN comparisons k ON k.id = r.comparison_id
             JOIN decisions d ON d.comparison_id = k.id AND d.revision = k.revision
             LEFT JOIN notes n ON n.id = d.note_id
             LEFT JOIN candidate_audio solo ON solo.candidate_id = c.id AND solo.variant = 'solo'
             LEFT JOIN candidate_audio scene ON scene.candidate_id = c.id AND scene.variant = 'scene'
             WHERE r.project_id = ?1 AND r.brief_id = ?2
             ORDER BY r.rejected_at, k.rowid, c.position",
        )?;
        let rows = stmt.query_map(params![project_id, brief_id], |r| {
            Ok(Rejected {
                comparison_id: r.get(0)?,
                label: r.get(1)?,
                title: r.get(2)?,
                region_key: r.get(3)?,
                recipe_id: r.get(4)?,
                solo_path: r.get::<_, Option<String>>(5)?.map(PathBuf::from),
                scene_path: r.get::<_, Option<String>>(6)?.map(PathBuf::from),
                note: r.get(7)?,
                rejected_at: r.get(8)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The audio file behind `asset_id`, only when it belongs to `comparison_id`.
    pub fn asset(&self, comparison_id: &str, asset_id: &str) -> Result<Option<Audio>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {AUDIO_COLUMNS} FROM candidate_audio a
                     JOIN candidates c ON c.id = a.candidate_id
                     WHERE a.id = ?1 AND c.comparison_id = ?2"
                ),
                params![asset_id, comparison_id],
                |r| audio_from_row(r, 0),
            )
            .optional()?)
    }

    /// Waveform peaks of an asset as signed (min, max) pairs.
    pub fn peaks(&self, asset_id: &str) -> Result<Vec<i8>> {
        let blob: Option<Vec<u8>> = self
            .conn
            .query_row("SELECT peaks FROM candidate_audio WHERE id = ?1", [asset_id], |r| r.get(0))
            .optional()?;
        Ok(blob.unwrap_or_default().into_iter().map(|b| b as i8).collect())
    }
}

const AUDIO_COLUMNS: &str =
    "a.id, a.path, a.duration_s, a.sample_rate, a.channels, a.loudness_basis, a.loudness_db, a.gain_db";

fn audio_from_row(r: &rusqlite::Row, at: usize) -> rusqlite::Result<Audio> {
    let basis: Option<String> = r.get(at + 5)?;
    let db: Option<f64> = r.get(at + 6)?;
    Ok(Audio {
        asset_id: r.get(at)?,
        path: PathBuf::from(r.get::<_, String>(at + 1)?),
        duration_s: r.get(at + 2)?,
        sample_rate: r.get(at + 3)?,
        channels: r.get(at + 4)?,
        loudness: basis.zip(db).map(|(basis, db)| Loudness { basis, db }),
        gain_db: r.get(at + 7)?,
    })
}

fn parse_column<T>(r: &rusqlite::Row, at: usize, parse: fn(&str) -> Option<T>) -> rusqlite::Result<T> {
    let text: String = r.get(at)?;
    parse(&text).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            at,
            rusqlite::types::Type::Text,
            format!("unexpected value {text:?}").into(),
        )
    })
}

fn decision_row(conn: &Connection, id: &str, revision: i64) -> Result<DecisionRow> {
    Ok(conn.query_row(
        "SELECT action, state, chosen_candidate_id, note_id, restores_revision
         FROM decisions WHERE comparison_id = ?1 AND revision = ?2",
        params![id, revision],
        |r| {
            Ok(DecisionRow {
                action: parse_column(r, 0, Action::parse)?,
                state: parse_column(r, 1, State::parse)?,
                chosen_candidate_id: r.get(2)?,
                note_id: r.get(3)?,
                restores_revision: r.get(4)?,
            })
        },
    )?)
}

/// The revision an undo at `current` restores, or `None` at the first one.
///
/// An undo row stands for the revision it restored, so repeated undos walk
/// back one write at a time and a branch that was undone is skipped.
fn undo_target(conn: &Connection, id: &str, current: i64, cur: &DecisionRow) -> Result<Option<i64>> {
    let stands_for = |revision: i64, row: &DecisionRow| match (row.action, row.restores_revision) {
        (Action::Undo, Some(restored)) => restored,
        _ => revision,
    };
    let in_effect = stands_for(current, cur);
    if in_effect <= 1 {
        return Ok(None);
    }
    let before = decision_row(conn, id, in_effect - 1)?;
    Ok(Some(stands_for(in_effect - 1, &before)))
}

fn read_comparison(conn: &Connection, id: &str) -> Result<Comparison> {
    let head = conn
        .query_row(
            "SELECT c.project_id, c.brief_id, b.title, c.title, c.round_label, c.question, c.switch_mode,
                    c.revision, c.created_at, c.updated_at,
                    d.action, d.state, chosen.label, n.text, d.restores_revision, d.actor, d.via, d.created_at
             FROM comparisons c
             JOIN briefs b ON b.project_id = c.project_id AND b.brief_id = c.brief_id
             JOIN decisions d ON d.comparison_id = c.id AND d.revision = c.revision
             LEFT JOIN candidates chosen ON chosen.id = d.chosen_candidate_id
             LEFT JOIN notes n ON n.id = d.note_id
             WHERE c.id = ?1",
            [id],
            |r| {
                let revision: i64 = r.get(7)?;
                let action = parse_column(r, 10, Action::parse)?;
                let restores: Option<i64> = r.get(14)?;
                let in_effect = match (action, restores) {
                    (Action::Undo, Some(restored)) => restored,
                    _ => revision,
                };
                Ok(Comparison {
                    id: id.to_string(),
                    project_id: r.get(0)?,
                    brief_id: r.get(1)?,
                    brief_title: r.get(2)?,
                    title: r.get(3)?,
                    round_label: r.get(4)?,
                    question: r.get(5)?,
                    switch_mode: parse_column(r, 6, SwitchMode::parse)?,
                    state: parse_column(r, 11, State::parse)?,
                    revision,
                    chosen: r.get(12)?,
                    note: r.get(13)?,
                    can_undo: in_effect > 1,
                    last_write: WriteInfo {
                        action,
                        actor: parse_column(r, 15, Actor::parse)?,
                        via: parse_column(r, 16, Via::parse)?,
                        at: r.get(17)?,
                    },
                    recommendation: None,
                    candidates: Vec::new(),
                    created_at: r.get(8)?,
                    updated_at: r.get(9)?,
                })
            },
        )
        .optional()?;
    let mut comparison = head.ok_or_else(|| LedgerError::NotFound(id.to_string()))?;

    let mut stmt = conn.prepare(
        "SELECT id, label, title, note, region_key, recipe_id FROM candidates
         WHERE comparison_id = ?1 ORDER BY position",
    )?;
    comparison.candidates = stmt
        .query_map([id], |r| {
            Ok(Candidate {
                id: r.get(0)?,
                label: r.get(1)?,
                title: r.get(2)?,
                note: r.get(3)?,
                region_key: r.get(4)?,
                recipe_id: r.get(5)?,
                solo: None,
                scene: None,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;

    let mut stmt = conn.prepare(&format!(
        "SELECT a.candidate_id, a.variant, {AUDIO_COLUMNS} FROM candidate_audio a
         JOIN candidates c ON c.id = a.candidate_id WHERE c.comparison_id = ?1"
    ))?;
    let audio = stmt.query_map([id], |r| {
        Ok((r.get::<_, String>(0)?, parse_column(r, 1, Variant::parse)?, audio_from_row(r, 2)?))
    })?;
    for row in audio {
        let (candidate_id, variant, audio) = row?;
        if let Some(c) = comparison.candidates.iter_mut().find(|c| c.id == candidate_id) {
            match variant {
                Variant::Solo => c.solo = Some(audio),
                Variant::Scene => c.scene = Some(audio),
            }
        }
    }

    comparison.recommendation = conn
        .query_row(
            "SELECT c.label, r.reason FROM recommendations r JOIN candidates c ON c.id = r.candidate_id
             WHERE r.comparison_id = ?1",
            [id],
            |r| Ok(Recommendation { label: r.get(0)?, reason: r.get(1)? }),
        )
        .optional()?;
    Ok(comparison)
}

/// A new comparison with its text cleaned and its labels settled.
struct Plan<'a> {
    project_id: &'a str,
    brief_id: &'a str,
    brief_title: Option<String>,
    title: String,
    round_label: Option<String>,
    question: Option<String>,
    labels: Vec<String>,
    candidates: Vec<PlanCandidate<'a>>,
    recommendation: Option<(String, Option<String>)>,
}

struct PlanCandidate<'a> {
    title: String,
    note: Option<String>,
    region_key: Option<String>,
    recipe_id: Option<String>,
    solo: Option<&'a NewAudio>,
    scene: Option<&'a NewAudio>,
}

fn invalid<T>(message: impl Into<String>) -> Result<T> {
    Err(LedgerError::Invalid(message.into()))
}

fn line(text: &Option<String>, max_bytes: usize) -> Option<String> {
    text.as_deref().and_then(|t| sanitize_bounded(t, max_bytes))
}

fn check_stable_id(what: &str, id: &str) -> Result<()> {
    let ok = !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        invalid(format!(
            "{what} must be 1 to {MAX_ID_BYTES} letters, digits, dots, dashes or underscores, starting with a letter or digit"
        ))
    }
}

fn check_label(label: &str) -> Result<String> {
    let label = label.trim().to_ascii_uppercase();
    let last = (b'A' + MAX_CANDIDATES as u8 - 1) as char;
    match label.as_bytes() {
        [b] if (b'A'..=last as u8).contains(b) => Ok(label),
        _ => invalid(format!("a label is one letter from A to {last}, got {label:?}")),
    }
}

fn check_audio(label: &str, variant: Variant, a: &NewAudio) -> Result<()> {
    let what = format!("candidate {label} {} audio", variant.as_str());
    if !a.path.is_absolute() {
        return invalid(format!("{what}: the path must be absolute"));
    }
    if !(a.duration_s.is_finite() && a.duration_s > 0.0) || a.sample_rate == 0 || a.channels == 0 {
        return invalid(format!("{what}: duration, sample rate and channels must be positive"));
    }
    if a.peaks.len() % 2 != 0 || a.peaks.len() > MAX_PEAK_VALUES {
        return invalid(format!("{what}: peaks are (min, max) pairs, at most {MAX_PEAK_VALUES} values"));
    }
    let finite = a.gain_db.map(f64::is_finite).unwrap_or(true)
        && a.loudness.as_ref().map(|l| l.db.is_finite()).unwrap_or(true);
    if !finite {
        return invalid(format!("{what}: levels must be finite"));
    }
    Ok(())
}

impl<'a> Plan<'a> {
    fn check(new: &'a NewComparison) -> Result<Plan<'a>> {
        check_stable_id("project_id", &new.project_id)?;
        check_stable_id("brief_id", &new.brief_id)?;
        let Some(title) = sanitize_bounded(&new.title, MAX_TITLE_BYTES) else {
            return invalid("the comparison needs a title");
        };
        if new.candidates.is_empty() || new.candidates.len() > MAX_CANDIDATES {
            return invalid(format!("a comparison holds 1 to {MAX_CANDIDATES} candidates"));
        }
        let given = new.candidates.iter().filter(|c| c.label.is_some()).count();
        let labels: Vec<String> = if given == 0 {
            (0..new.candidates.len()).map(|i| ((b'A' + i as u8) as char).to_string()).collect()
        } else if given == new.candidates.len() {
            new.candidates
                .iter()
                .map(|c| check_label(c.label.as_deref().unwrap_or_default()))
                .collect::<Result<_>>()?
        } else {
            return invalid("label every candidate or none of them");
        };
        for (i, label) in labels.iter().enumerate() {
            if labels[..i].contains(label) {
                return invalid(format!("label {label} is used twice"));
            }
        }
        let mut candidates = Vec::with_capacity(new.candidates.len());
        for (label, c) in labels.iter().zip(&new.candidates) {
            let Some(title) = sanitize_bounded(&c.title, MAX_TITLE_BYTES) else {
                return invalid(format!("candidate {label} needs a title"));
            };
            if c.solo.is_none() && c.scene.is_none() {
                return invalid(format!("candidate {label} has no audio"));
            }
            for (variant, audio) in [(Variant::Solo, &c.solo), (Variant::Scene, &c.scene)] {
                if let Some(a) = audio {
                    check_audio(label, variant, a)?;
                }
            }
            candidates.push(PlanCandidate {
                title,
                note: line(&c.note, MAX_NOTE_BYTES),
                region_key: line(&c.region_key, MAX_NOTE_BYTES),
                recipe_id: line(&c.recipe_id, MAX_NOTE_BYTES),
                solo: c.solo.as_ref(),
                scene: c.scene.as_ref(),
            });
        }
        let recommendation = match &new.recommendation {
            None => None,
            Some((label, reason)) => {
                let label = check_label(label)?;
                if !labels.contains(&label) {
                    return invalid(format!("the recommended label {label} is not a candidate"));
                }
                Some((label, line(reason, MAX_NOTE_BYTES)))
            }
        };
        Ok(Plan {
            project_id: &new.project_id,
            brief_id: &new.brief_id,
            brief_title: line(&new.brief_title, MAX_TITLE_BYTES),
            title,
            round_label: line(&new.round_label, MAX_TITLE_BYTES),
            question: line(&new.question, MAX_NOTE_BYTES),
            labels,
            candidates,
            recommendation,
        })
    }
}

/// Trim a note, drop control characters other than line breaks and bound its
/// length. `None` when nothing is left, which clears the note.
fn clean_note(text: &str) -> Option<String> {
    let mut out = String::with_capacity(text.len().min(MAX_NOTE_BYTES));
    for ch in text.replace("\r\n", "\n").trim().chars() {
        let ch = if ch == '\r' { '\n' } else { ch };
        if ch.is_control() && ch != '\n' {
            continue;
        }
        if out.len() + ch.len_utf8() > MAX_NOTE_BYTES {
            break;
        }
        out.push(ch);
    }
    let out = out.trim_end();
    (!out.is_empty()).then(|| out.to_string())
}

// Lowercase letters and digits that are hard to misread.
const ID_ALPHABET: &[u8; 32] = b"abcdefghijkmnpqrstuvwxyz23456789";
const COMPARISON_PREFIX: &str = "cmp-";
const COMPARISON_ID_LEN: usize = 8;
const CANDIDATE_PREFIX: &str = "cand-";
const CANDIDATE_ID_LEN: usize = 12;
const ASSET_PREFIX: &str = "aud-";
const ASSET_ID_LEN: usize = 16;

fn random_id(prefix: &str, len: usize) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = vec![0u8; len];
    let from_os = std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes));
    if from_os.is_err() {
        // No OS randomness: mix the clock, the process and a counter. Ids only
        // need to be distinct; a duplicate fails its insert and the create with it.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mut x = nanos ^ ((std::process::id() as u64) << 32) ^ COUNTER.fetch_add(1, Ordering::Relaxed);
        for b in bytes.iter_mut() {
            x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            *b = (z ^ (z >> 31)) as u8;
        }
    }
    let mut id = String::with_capacity(prefix.len() + len);
    id.push_str(prefix);
    id.extend(bytes.iter().map(|b| ID_ALPHABET[(b & 31) as usize] as char));
    id
}

fn has_id_shape(text: &str, prefix: &str, len: usize) -> bool {
    text.strip_prefix(prefix)
        .map(|rest| rest.len() == len && rest.bytes().all(|b| ID_ALPHABET.contains(&b)))
        .unwrap_or(false)
}

/// True when `text` has the shape of an asset id. Says nothing about whether it exists.
pub fn is_asset_id(text: &str) -> bool {
    has_id_shape(text, ASSET_PREFIX, ASSET_ID_LEN)
}

/// True when `text` has the shape of a comparison id.
pub fn is_comparison_id(text: &str) -> bool {
    has_id_shape(text, COMPARISON_PREFIX, COMPARISON_ID_LEN)
}
