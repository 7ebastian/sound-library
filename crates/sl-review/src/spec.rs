//! The JSON an agent writes to save a comparison, and its preparation into a
//! ledger record: every audio file is decoded once, measured and level matched.
//!
//! ```json
//! {
//!   "project_id": "example-game",
//!   "brief_id": "example-wake",
//!   "brief_title": "Wake at push off",
//!   "title": "Close wake",
//!   "round": "Round 1",
//!   "question": "Which wake sits cleanest under the hull?",
//!   "switch": "aligned",
//!   "recommend": { "label": "B", "reason": "Least fizz above 8 kHz" },
//!   "candidates": [
//!     { "label": "A", "title": "Current bed", "scene_audio": "scene-a.wav" },
//!     { "label": "B", "title": "Close natural wake", "note": "Basin Swirl, 31 s in",
//!       "audio": "wake-b.wav", "scene_audio": "scene-b.wav",
//!       "region_key": "0123456789abcdef:w:2976000-3360000", "recipe_id": "wake-r2" }
//!   ]
//! }
//! ```
//!
//! `audio` is the candidate alone and `scene_audio` the same candidate in its
//! scene mix; a candidate needs at least one. Relative paths are resolved
//! against the folder of the spec file. `switch` is `aligned` (the default:
//! candidates share one timeline and switching keeps the position) or
//! `restart` (unrelated one-shots, each starting at its own attack). Labels
//! are optional and default to A, B, C in order.

use crate::media::{self, AudioFacts, MediaError};
use serde::Deserialize;
use sl_ledger::{NewAudio, NewCandidate, NewComparison, SwitchMode};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComparisonSpec {
    pub project_id: String,
    pub brief_id: String,
    #[serde(default)]
    pub brief_title: Option<String>,
    pub title: String,
    #[serde(default)]
    pub round: Option<String>,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub switch: Option<SwitchMode>,
    #[serde(default)]
    pub recommend: Option<RecommendSpec>,
    pub candidates: Vec<CandidateSpec>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecommendSpec {
    pub label: String,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateSpec {
    #[serde(default)]
    pub label: Option<String>,
    pub title: String,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub audio: Option<PathBuf>,
    #[serde(default)]
    pub scene_audio: Option<PathBuf>,
    #[serde(default)]
    pub region_key: Option<String>,
    #[serde(default)]
    pub recipe_id: Option<String>,
}

/// Decode and measure every file the spec names and build the ledger record.
/// The ledger validates labels, ids and text when the record is saved.
pub fn prepare(spec: &ComparisonSpec, base_dir: &Path) -> Result<NewComparison, MediaError> {
    let resolve = |p: &PathBuf| if p.is_absolute() { p.clone() } else { base_dir.join(p) };
    let describe = |p: &Option<PathBuf>| -> Result<Option<(PathBuf, AudioFacts)>, MediaError> {
        match p {
            None => Ok(None),
            Some(p) => {
                let path = resolve(p);
                let facts = media::describe(&path)?;
                Ok(Some((path, facts)))
            }
        }
    };
    let mut solo = Vec::with_capacity(spec.candidates.len());
    let mut scene = Vec::with_capacity(spec.candidates.len());
    for c in &spec.candidates {
        solo.push(describe(&c.audio)?);
        scene.push(describe(&c.scene_audio)?);
    }
    let mut solo = matched(solo).into_iter();
    let mut scene = matched(scene).into_iter();
    let candidates = spec
        .candidates
        .iter()
        .map(|c| NewCandidate {
            label: c.label.clone(),
            title: c.title.clone(),
            note: c.note.clone(),
            region_key: c.region_key.clone(),
            recipe_id: c.recipe_id.clone(),
            solo: solo.next().flatten(),
            scene: scene.next().flatten(),
        })
        .collect();
    Ok(NewComparison {
        project_id: spec.project_id.clone(),
        brief_id: spec.brief_id.clone(),
        brief_title: spec.brief_title.clone(),
        title: spec.title.clone(),
        round_label: spec.round.clone(),
        question: spec.question.clone(),
        switch_mode: spec.switch.unwrap_or(SwitchMode::Aligned),
        candidates,
        recommendation: spec.recommend.as_ref().map(|r| (r.label.clone(), r.reason.clone())),
    })
}

/// Level match the files of one listening context against each other.
fn matched(files: Vec<Option<(PathBuf, AudioFacts)>>) -> Vec<Option<NewAudio>> {
    let present: Vec<&AudioFacts> = files.iter().flatten().map(|(_, f)| f).collect();
    let mut levels = media::match_levels(&present).into_iter();
    files
        .into_iter()
        .map(|file| {
            file.map(|(path, facts)| {
                let (loudness, gain_db) = levels.next().unwrap_or((None, None));
                NewAudio {
                    path,
                    duration_s: facts.duration_s,
                    sample_rate: facts.sample_rate,
                    channels: facts.channels,
                    loudness,
                    gain_db,
                    peaks: facts.peaks,
                }
            })
        })
        .collect()
}
