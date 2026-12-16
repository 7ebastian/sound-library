//! The recipe: an immutable JSON document that pins every input of a mix.
//!
//! Units: `source` frames are sample frames of the source file at its own
//! rate. Every other position (`trim`, `loop`, fades, `offset_frames`,
//! automation breakpoints) is in frames of the 48 kHz mix clock, counted from
//! the start of the rendered stem.
//!
//! Each layer is rendered in one fixed order:
//!
//! 1. cut the source at `source.start_frame..source.end_frame`;
//! 2. `reverse`;
//! 3. one resampling pass to the mix clock, which also carries `varispeed`
//!    and the pitch part of `vary`;
//! 4. `trim`;
//! 5. `highpass`, `lowpass`, `low_shelf`, `high_shelf`;
//! 6. `automation`;
//! 7. `gain_db` plus the gain part of `vary`;
//! 8. `fade_in` and `fade_out`.
//!
//! `process` lists the optional steps a layer uses. They must appear in the
//! order above, each at most once.

use crate::{MixError, Result, Sources, MIX_CHANNELS, MIX_RATE, RENDERER_VERSION};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const RECIPE_SCHEMA: &str = "sound-library.recipe/1";

/// Varispeed and variation move the effective source rate. It is rounded to
/// this many hertz so the resampler keeps a small phase table. The pitch
/// error stays under one cent.
const RATE_STEP_HZ: f64 = 25.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerKind {
    /// A lead-in followed by a loop body, with loop points.
    Loop,
    /// Played once from start to end.
    Oneshot,
}

impl LayerKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            LayerKind::Loop => "loop",
            LayerKind::Oneshot => "oneshot",
        }
    }
}

/// A span of one source file, identified by the BLAKE3 hash of its bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub hash: String,
    /// Rate of the source file, which `start_frame` and `end_frame` count in.
    pub sample_rate: u32,
    pub start_frame: u64,
    pub end_frame: u64,
}

/// A source as written in a spec: a catalogued region key, or a pinned span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SourceSpec {
    Region { region: String },
    Pinned(Source),
}

/// Mix frames removed from the head and tail after resampling.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trim {
    #[serde(default)]
    pub start_frames: u64,
    #[serde(default)]
    pub end_frames: u64,
}

/// Loop points in frames of the rendered stem. The `crossfade_frames` frames
/// before `start` are the lead-in that fades in under the end of the loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoopPoints {
    pub start: u64,
    pub end: u64,
    pub crossfade_frames: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FadeShape {
    #[default]
    Linear,
    EqualPower,
    Cosine,
}

impl FadeShape {
    /// Gain at position `t` from 0 (silent) to 1 (full).
    pub fn gain(&self, t: f64) -> f64 {
        let t = t.clamp(0.0, 1.0);
        match self {
            FadeShape::Linear => t,
            FadeShape::EqualPower => (std::f64::consts::FRAC_PI_2 * t).sin(),
            FadeShape::Cosine => 0.5 - 0.5 * (std::f64::consts::PI * t).cos(),
        }
    }

    pub fn parse(s: &str) -> Option<FadeShape> {
        match s {
            "linear" => Some(FadeShape::Linear),
            "equal_power" | "equal-power" => Some(FadeShape::EqualPower),
            "cosine" => Some(FadeShape::Cosine),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fade {
    #[serde(default)]
    pub frames: u64,
    #[serde(default)]
    pub shape: FadeShape,
}

/// One gain automation breakpoint. Gain moves linearly in decibels between
/// breakpoints and holds before the first and after the last.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Breakpoint {
    pub frame: u64,
    pub db: f64,
}

/// An optional processing step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Op {
    /// Play the source span backwards.
    Reverse,
    /// Change speed and pitch together, in semitones.
    Varispeed { semitones: f64 },
    /// Seeded micro-variation: a pitch offset within `±pitch_cents` and a
    /// gain offset within `±gain_db`, drawn from the recipe seed, the role
    /// and the variant.
    Vary { pitch_cents: f64, gain_db: f64 },
    /// 12 dB per octave high-pass.
    Highpass { hz: f64 },
    /// 12 dB per octave low-pass.
    Lowpass { hz: f64 },
    LowShelf { hz: f64, gain_db: f64 },
    HighShelf { hz: f64, gain_db: f64 },
    /// Gain automation breakpoints.
    Automation { points: Vec<Breakpoint> },
}

impl Op {
    pub fn name(&self) -> &'static str {
        match self {
            Op::Reverse => "reverse",
            Op::Varispeed { .. } => "varispeed",
            Op::Vary { .. } => "vary",
            Op::Highpass { .. } => "highpass",
            Op::Lowpass { .. } => "lowpass",
            Op::LowShelf { .. } => "low_shelf",
            Op::HighShelf { .. } => "high_shelf",
            Op::Automation { .. } => "automation",
        }
    }

    /// Position in the fixed processing order.
    pub fn rank(&self) -> usize {
        match self {
            Op::Reverse => 0,
            Op::Varispeed { .. } => 1,
            Op::Vary { .. } => 2,
            Op::Highpass { .. } => 3,
            Op::Lowpass { .. } => 4,
            Op::LowShelf { .. } => 5,
            Op::HighShelf { .. } => 6,
            Op::Automation { .. } => 7,
        }
    }

    fn validate(&self) -> std::result::Result<(), String> {
        let in_range = |what: &str, v: f64, lo: f64, hi: f64| {
            if v.is_finite() && v >= lo && v <= hi {
                Ok(())
            } else {
                Err(format!("{} {what} must be between {lo} and {hi}", self.name()))
            }
        };
        // Filter corners stay below the Nyquist frequency of the mix clock.
        let corner = |hz: f64| in_range("hz", hz, 10.0, 22_000.0);
        match self {
            Op::Reverse => Ok(()),
            Op::Varispeed { semitones } => in_range("semitones", *semitones, -24.0, 24.0),
            Op::Vary { pitch_cents, gain_db } => {
                in_range("pitch_cents", *pitch_cents, 0.0, 200.0)?;
                in_range("gain_db", *gain_db, 0.0, 6.0)
            }
            Op::Highpass { hz } | Op::Lowpass { hz } => corner(*hz),
            Op::LowShelf { hz, gain_db } | Op::HighShelf { hz, gain_db } => {
                corner(*hz)?;
                in_range("gain_db", *gain_db, -24.0, 24.0)
            }
            Op::Automation { points } => {
                if points.is_empty() {
                    return Err("automation needs at least one breakpoint".into());
                }
                for pair in points.windows(2) {
                    if pair[1].frame <= pair[0].frame {
                        return Err("automation breakpoints must have increasing frames".into());
                    }
                }
                points.iter().try_for_each(|p| in_range("db", p.db, -120.0, 24.0))
            }
        }
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// One layer of a mix. `S` is [`Source`] in a stored recipe and
/// [`SourceSpec`] in a spec that may still name catalogued regions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layer<S = Source> {
    pub role: String,
    /// Tells apart layers that share a role, such as oneshot variants.
    #[serde(default)]
    pub variant: u32,
    pub kind: LayerKind,
    pub source: S,
    #[serde(default)]
    pub trim: Trim,
    /// Required for a loop, absent for a oneshot.
    #[serde(default, rename = "loop")]
    pub loop_points: Option<LoopPoints>,
    #[serde(default)]
    pub fade_in: Fade,
    #[serde(default)]
    pub fade_out: Fade,
    #[serde(default)]
    pub gain_db: f64,
    /// Where the stem starts in the summed master.
    #[serde(default)]
    pub offset_frames: u64,
    #[serde(default)]
    pub process: Vec<Op>,
    /// Optional delivery channel count (`1` mono or `2` stereo).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_channels: Option<u16>,
    /// Optional delivery sample rate in Hz (e.g. 12000, 16000, 24000, 32000, 48000).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_sample_rate: Option<u32>,
    /// Optional musical/runtime intent label (e.g. `short`, `sustained`, `ambient_bed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent: Option<String>,
    /// Marks this layer as optional for runtime playback budgets.
    #[serde(default, skip_serializing_if = "is_false")]
    pub optional: bool,
}

pub type LayerSpec = Layer<SourceSpec>;

impl LayerSpec {
    /// Pin the source, looking a region key up in the catalog.
    pub fn resolve(self, sources: &dyn Sources) -> Result<Layer> {
        let source = match self.source {
            SourceSpec::Region { region } => sources.region(&region)?,
            SourceSpec::Pinned(source) => source,
        };
        Ok(Layer {
            role: self.role,
            variant: self.variant,
            kind: self.kind,
            source,
            trim: self.trim,
            loop_points: self.loop_points,
            fade_in: self.fade_in,
            fade_out: self.fade_out,
            gain_db: self.gain_db,
            offset_frames: self.offset_frames,
            process: self.process,
            export_channels: self.export_channels,
            export_sample_rate: self.export_sample_rate,
            intent: self.intent,
            optional: self.optional,
        })
    }
}

/// What rendering a layer will do, derived from the recipe alone.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Plan {
    /// Rate the source is treated as having in the single resampling pass.
    pub resample_from: u32,
    /// Gain offset drawn by `vary`, in decibels.
    pub vary_gain_db: f64,
    /// Pitch offset drawn by `vary`, in cents.
    pub vary_cents: f64,
    /// Length of the rendered stem in mix frames.
    pub frames: u64,
}

impl Layer {
    /// `role` for variant 0, `role:variant` otherwise.
    pub fn label(&self) -> String {
        if self.variant == 0 {
            self.role.clone()
        } else {
            format!("{}:{}", self.role, self.variant)
        }
    }

    pub fn has_op(&self, name: &str) -> bool {
        self.process.iter().any(|op| op.name() == name)
    }

    /// Replace the step of the same name, or insert it at its place in the
    /// fixed order.
    pub fn set_op(&mut self, op: Op) {
        self.process.retain(|o| o.rank() != op.rank());
        let at = self.process.iter().position(|o| o.rank() > op.rank()).unwrap_or(self.process.len());
        self.process.insert(at, op);
    }

    /// The seed of this layer's generator, from the recipe seed, the role and
    /// the variant, so one layer's draws never depend on another layer.
    pub fn seed(&self, recipe_seed: u64) -> u64 {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&recipe_seed.to_le_bytes());
        hasher.update(self.role.as_bytes());
        hasher.update(&[0]);
        hasher.update(&self.variant.to_le_bytes());
        let mut first = [0u8; 8];
        first.copy_from_slice(&hasher.finalize().as_bytes()[..8]);
        u64::from_le_bytes(first)
    }

    /// Work out the rendered length and the seeded draws.
    pub fn plan(&self, recipe_seed: u64) -> std::result::Result<Plan, String> {
        let mut semitones = 0.0f64;
        let (mut vary_cents, mut vary_gain_db) = (0.0f64, 0.0f64);
        let mut moved = false;
        for op in &self.process {
            match op {
                Op::Varispeed { semitones: s } => {
                    semitones = *s;
                    moved = true;
                }
                Op::Vary { pitch_cents, gain_db } => {
                    let mut rng = Rng::new(self.seed(recipe_seed));
                    vary_cents = rng.bipolar() * pitch_cents;
                    vary_gain_db = rng.bipolar() * gain_db;
                    moved = true;
                }
                _ => {}
            }
        }
        let resample_from = if moved {
            let speed = 2f64.powf(semitones / 12.0 + vary_cents / 1200.0);
            let rate = (self.source.sample_rate as f64 * speed / RATE_STEP_HZ).round() * RATE_STEP_HZ;
            rate.max(RATE_STEP_HZ) as u32
        } else {
            self.source.sample_rate
        };
        if resample_from == 0 {
            return Err("source sample_rate must be above 0".into());
        }
        let source_frames = self.source.end_frame.saturating_sub(self.source.start_frame) as u128;
        let resampled =
            ((source_frames * MIX_RATE as u128 + resample_from as u128 - 1) / resample_from as u128) as u64;
        let trimmed = self.trim.start_frames.saturating_add(self.trim.end_frames);
        if trimmed >= resampled {
            return Err(format!("trim removes {trimmed} frames of a {resampled} frame render"));
        }
        Ok(Plan { resample_from, vary_gain_db, vary_cents, frames: resampled - trimmed })
    }

    fn validate(&self, recipe_seed: u64) -> std::result::Result<(), String> {
        let role_ok = !self.role.is_empty()
            && self.role.len() <= 48
            && self.role.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        if !role_ok {
            return Err("role must be 1 to 48 letters, digits, dashes or underscores".into());
        }
        let s = &self.source;
        if s.hash.len() != 64 || !s.hash.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
            return Err("source hash must be 64 lowercase hex characters".into());
        }
        if !(8_000..=384_000).contains(&s.sample_rate) {
            return Err("source sample_rate must be between 8000 and 384000".into());
        }
        if s.start_frame >= s.end_frame {
            return Err("source start_frame must be below end_frame".into());
        }
        if !self.gain_db.is_finite() || !(-120.0..=36.0).contains(&self.gain_db) {
            return Err("gain_db must be between -120 and 36".into());
        }
        if let Some(ch) = self.export_channels {
            if !matches!(ch, 1 | 2) {
                return Err(format!("export_channels must be 1 or 2, got {ch}"));
            }
        }
        if let Some(sr) = self.export_sample_rate {
            if !(8_000..=96_000).contains(&sr) {
                return Err(format!("export_sample_rate must be between 8000 and 96000 Hz, got {sr}"));
            }
        }
        if let Some(ref intent) = self.intent {
            let ok = !intent.trim().is_empty()
                && intent.len() <= 64
                && !intent.contains('/')
                && !intent.contains('\\')
                && intent.chars().all(|c| !c.is_control());
            if !ok {
                return Err(format!("intent {intent:?} must be 1 to 64 non-control characters without path separators"));
            }
        }
        let mut last = None;
        for op in &self.process {
            if last.is_some_and(|rank| op.rank() <= rank) {
                return Err(format!(
                    "process step {} is out of order or repeated; the order is reverse, varispeed, vary, \
                     highpass, lowpass, low_shelf, high_shelf, automation",
                    op.name()
                ));
            }
            last = Some(op.rank());
            op.validate()?;
        }
        let frames = self.plan(recipe_seed)?.frames;
        if self.fade_in.frames.saturating_add(self.fade_out.frames) > frames {
            return Err(format!("fades are longer than the {frames} frame render"));
        }
        match (self.kind, &self.loop_points) {
            (LayerKind::Oneshot, Some(_)) => Err("a oneshot has no loop points".into()),
            (LayerKind::Loop, None) => Err("a loop needs loop points".into()),
            (LayerKind::Oneshot, None) => Ok(()),
            (LayerKind::Loop, Some(points)) => points.validate(frames),
        }
    }
}

impl LoopPoints {
    /// Check the points against a rendered length in frames.
    pub fn validate(&self, frames: u64) -> std::result::Result<(), String> {
        if self.end > frames {
            return Err(format!("loop end {} is beyond the rendered length of {frames} frames", self.end));
        }
        if self.start >= self.end {
            return Err(format!("loop start {} must be below loop end {}", self.start, self.end));
        }
        if self.crossfade_frames > self.start {
            return Err(format!(
                "crossfade of {} frames needs that much lead-in before loop start {}",
                self.crossfade_frames, self.start
            ));
        }
        if self.crossfade_frames > self.end - self.start {
            return Err(format!(
                "crossfade of {} frames is longer than the {} frame loop",
                self.crossfade_frames,
                self.end - self.start
            ));
        }
        Ok(())
    }
}

/// SplitMix64: the seeded generator behind every random draw of a render.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[-1, 1)`.
    pub fn bipolar(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 52) as f64 - 1.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MixClock {
    pub sample_rate: u32,
    pub channels: u16,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub schema: String,
    /// The first 16 hex characters of the BLAKE3 hash of every other field.
    pub id: String,
    /// The recipe this one revises.
    pub parent: Option<String>,
    pub name: String,
    pub renderer_version: u32,
    pub seed: u64,
    pub mix: MixClock,
    pub layers: Vec<Layer>,
}

/// A recipe as written by hand or by an agent, before it is pinned.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipeSpec {
    pub name: String,
    #[serde(default)]
    pub seed: u64,
    pub layers: Vec<LayerSpec>,
}

/// A revision as a spec: layers to replace or add, and layers to remove.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevisionSpec {
    #[serde(default)]
    pub layers: Vec<LayerSpec>,
    /// `role` or `role:variant`.
    #[serde(default)]
    pub remove: Vec<String>,
}

/// One change of a revision.
#[derive(Debug, Clone, PartialEq)]
pub enum LayerChange {
    /// Replace the layer with the same role and variant, or add it.
    Set(Layer),
    Remove { role: String, variant: u32 },
}

/// `role` or `role:variant` as typed on a command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerRef {
    pub role: String,
    pub variant: Option<u32>,
}

impl LayerRef {
    pub fn parse(text: &str) -> Result<LayerRef> {
        let (role, variant) = match text.split_once(':') {
            Some((role, variant)) => {
                let variant = variant
                    .parse()
                    .map_err(|_| MixError::Invalid(format!("layer {text:?}: the variant must be a whole number")))?;
                (role, Some(variant))
            }
            None => (text, None),
        };
        if role.is_empty() {
            return Err(MixError::Invalid("a layer needs a role".into()));
        }
        Ok(LayerRef { role: role.to_string(), variant })
    }

    pub fn matches(&self, layer: &Layer) -> bool {
        layer.role == self.role && self.variant.is_none_or(|v| v == layer.variant)
    }
}

impl std::fmt::Display for LayerRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.variant {
            Some(v) => write!(f, "{}:{v}", self.role),
            None => write!(f, "{}", self.role),
        }
    }
}

impl Recipe {
    /// A new root recipe. Validates and derives the id.
    pub fn create(name: &str, seed: u64, layers: Vec<Layer>) -> Result<Recipe> {
        Recipe::build(None, name, seed, layers)
    }

    /// A new root recipe from a spec.
    pub fn from_spec(spec: RecipeSpec, sources: &dyn Sources) -> Result<Recipe> {
        let layers = spec.layers.into_iter().map(|l| l.resolve(sources)).collect::<Result<Vec<_>>>()?;
        Recipe::create(&spec.name, spec.seed, layers)
    }

    fn build(parent: Option<String>, name: &str, seed: u64, layers: Vec<Layer>) -> Result<Recipe> {
        let mut recipe = Recipe {
            schema: RECIPE_SCHEMA.to_string(),
            id: String::new(),
            parent,
            name: name.to_string(),
            renderer_version: RENDERER_VERSION,
            seed,
            mix: MixClock { sample_rate: MIX_RATE, channels: MIX_CHANNELS as u16 },
            layers,
        };
        recipe.validate()?;
        recipe.id = recipe.compute_id();
        Ok(recipe)
    }

    /// A child recipe that differs from this one only in the named layers
    /// and records this recipe as its parent.
    pub fn revise(&self, changes: &[LayerChange]) -> Result<Recipe> {
        let mut layers = self.layers.clone();
        for change in changes {
            match change {
                LayerChange::Set(layer) => {
                    match layers.iter_mut().find(|l| l.role == layer.role && l.variant == layer.variant) {
                        Some(existing) => *existing = layer.clone(),
                        None => layers.push(layer.clone()),
                    }
                }
                LayerChange::Remove { role, variant } => {
                    let before = layers.len();
                    layers.retain(|l| !(l.role == *role && l.variant == *variant));
                    if layers.len() == before {
                        return Err(MixError::Invalid(format!("no layer {role}:{variant} to remove")));
                    }
                }
            }
        }
        if layers == self.layers {
            return Err(MixError::Invalid("the revision changes nothing".into()));
        }
        Recipe::build(Some(self.id.clone()), &self.name, self.seed, layers)
    }

    pub fn layer(&self, role: &str, variant: u32) -> Option<&Layer> {
        self.layers.iter().find(|l| l.role == role && l.variant == variant)
    }

    /// The layers the references select. Each reference must match at least
    /// one layer. No references selects every layer.
    pub fn select(&self, refs: &[LayerRef]) -> Result<Vec<&Layer>> {
        for r in refs {
            if !self.layers.iter().any(|l| r.matches(l)) {
                return Err(MixError::Invalid(format!("recipe {} has no layer {r}", self.id)));
            }
        }
        Ok(self.layers.iter().filter(|l| refs.is_empty() || refs.iter().any(|r| r.matches(l))).collect())
    }

    /// The single layer a reference names.
    pub fn select_one(&self, r: &LayerRef) -> Result<&Layer> {
        let found: Vec<&Layer> = self.layers.iter().filter(|l| r.matches(l)).collect();
        match found.as_slice() {
            [one] => Ok(one),
            [] => Err(MixError::Invalid(format!("recipe {} has no layer {r}", self.id))),
            many => Err(MixError::Invalid(format!(
                "{} layers have the role {}; name one as {}:<variant>",
                many.len(),
                r.role,
                r.role
            ))),
        }
    }

    pub fn validate(&self) -> Result<()> {
        let invalid = |m: String| Err(MixError::Invalid(m));
        if self.schema != RECIPE_SCHEMA {
            return invalid(format!("schema must be {RECIPE_SCHEMA}"));
        }
        if self.renderer_version != RENDERER_VERSION {
            return invalid(format!(
                "the recipe was made for renderer version {}; this build is version {RENDERER_VERSION}",
                self.renderer_version
            ));
        }
        if self.mix.sample_rate != MIX_RATE || self.mix.channels as usize != MIX_CHANNELS {
            return invalid(format!("the mix clock is {MIX_RATE} Hz with {MIX_CHANNELS} channels"));
        }
        if self.name.trim().is_empty() || self.name.len() > 80 {
            return invalid("name must be 1 to 80 characters".into());
        }
        if self.layers.is_empty() {
            return invalid("a recipe needs at least one layer".into());
        }
        for (i, layer) in self.layers.iter().enumerate() {
            if self.layers[..i].iter().any(|l| l.role == layer.role && l.variant == layer.variant) {
                return invalid(format!("layer {}:{} appears twice", layer.role, layer.variant));
            }
            if let Err(m) = layer.validate(self.seed) {
                return invalid(format!("layer {}: {m}", layer.label()));
            }
        }
        Ok(())
    }

    /// The id this recipe's content hashes to.
    pub fn compute_id(&self) -> String {
        let mut value = serde_json::to_value(self).unwrap_or(Value::Null);
        if let Some(object) = value.as_object_mut() {
            object.remove("id");
        }
        blake3::hash(canonical_json(&value).as_bytes()).to_hex()[..16].to_string()
    }
}

/// JSON with object keys sorted and no whitespace, so equal values always
/// produce equal bytes.
pub fn canonical_json(value: &Value) -> String {
    fn write(value: &Value, out: &mut String) {
        match value {
            Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write(item, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                out.push('{');
                for (i, key) in keys.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&Value::String((*key).clone()).to_string());
                    out.push(':');
                    write(&map[*key], out);
                }
                out.push('}');
            }
            scalar => out.push_str(&scalar.to_string()),
        }
    }
    let mut out = String::new();
    write(value, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer() -> Layer {
        Layer {
            role: "spray".into(),
            variant: 1,
            kind: LayerKind::Oneshot,
            source: Source { hash: "ab".repeat(32), sample_rate: 96_000, start_frame: 0, end_frame: 96_000 },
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

    #[test]
    fn canonical_json_sorts_keys() {
        let a: Value = serde_json::from_str(r#"{"b":1,"a":{"d":[1,2.5],"c":null}}"#).unwrap();
        assert_eq!(canonical_json(&a), r#"{"a":{"c":null,"d":[1,2.5]},"b":1}"#);
    }

    #[test]
    fn id_follows_content() {
        let a = Recipe::create("wake", 1, vec![layer()]).unwrap();
        let b = Recipe::create("wake", 1, vec![layer()]).unwrap();
        let c = Recipe::create("wake", 2, vec![layer()]).unwrap();
        assert_eq!(a.id, b.id);
        assert_ne!(a.id, c.id);
        assert_eq!(a.id.len(), 16);
        assert_eq!(a.compute_id(), a.id);
    }

    #[test]
    fn process_steps_keep_the_fixed_order() {
        let mut l = layer();
        l.set_op(Op::Lowpass { hz: 8000.0 });
        l.set_op(Op::Reverse);
        l.set_op(Op::Highpass { hz: 80.0 });
        l.set_op(Op::Lowpass { hz: 6000.0 });
        let names: Vec<_> = l.process.iter().map(Op::name).collect();
        assert_eq!(names, ["reverse", "highpass", "lowpass"]);
        assert!(Recipe::create("x", 0, vec![l.clone()]).is_ok());
        l.process.swap(0, 2);
        let err = Recipe::create("x", 0, vec![l]).unwrap_err().to_string();
        assert!(err.contains("out of order"), "{err}");
    }

    #[test]
    fn planned_length_follows_rate_and_speed() {
        let mut l = layer();
        assert_eq!(l.plan(0).unwrap().frames, 48_000);
        l.set_op(Op::Varispeed { semitones: -12.0 });
        let plan = l.plan(0).unwrap();
        assert_eq!(plan.resample_from, 48_000);
        assert_eq!(plan.frames, 96_000);
        l.trim = Trim { start_frames: 1000, end_frames: 500 };
        assert_eq!(l.plan(0).unwrap().frames, 94_500);
    }

    #[test]
    fn variation_depends_on_seed_role_and_variant() {
        let mut l = layer();
        l.set_op(Op::Vary { pitch_cents: 50.0, gain_db: 2.0 });
        let a = l.plan(7).unwrap();
        assert_eq!(a, l.plan(7).unwrap());
        assert_ne!(a.vary_cents, l.plan(8).unwrap().vary_cents);
        let mut other = l.clone();
        other.variant = 2;
        assert_ne!(a.vary_cents, other.plan(7).unwrap().vary_cents);
        assert!(a.vary_cents.abs() <= 50.0 && a.vary_gain_db.abs() <= 2.0);
    }

    #[test]
    fn optional_export_fields_are_backward_compatible_and_validated() {
        let base = Recipe::create("wake", 1, vec![layer()]).unwrap();
        let json = serde_json::to_string(&base).unwrap();
        // Optional fields are omitted when absent/false, keeping recipe hashes stable.
        assert!(!json.contains("export_channels"));
        assert!(!json.contains("export_sample_rate"));
        assert!(!json.contains("intent"));
        assert!(!json.contains("optional"));

        let roundtrip: Recipe = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, base);
        assert_eq!(roundtrip.compute_id(), base.id);

        // Invalid export_channels / export_sample_rate / intent are rejected.
        let mut bad_ch = layer();
        bad_ch.export_channels = Some(3);
        assert!(Recipe::create("wake", 1, vec![bad_ch]).is_err());

        let mut bad_ch0 = layer();
        bad_ch0.export_channels = Some(0);
        assert!(Recipe::create("wake", 1, vec![bad_ch0]).is_err());

        let mut bad_sr = layer();
        bad_sr.export_sample_rate = Some(4_000);
        assert!(Recipe::create("wake", 1, vec![bad_sr]).is_err());

        let mut bad_intent = layer();
        bad_intent.intent = Some("bad/intent".into());
        assert!(Recipe::create("wake", 1, vec![bad_intent]).is_err());

        // Valid optional fields serialize, deserialize, and alter the content id.
        let mut custom = layer();
        custom.export_channels = Some(1);
        custom.export_sample_rate = Some(24_000);
        custom.intent = Some("short".into());
        custom.optional = true;
        let custom_recipe = Recipe::create("wake", 1, vec![custom]).unwrap();
        assert_ne!(custom_recipe.id, base.id);
        let parsed: Recipe = serde_json::from_str(&serde_json::to_string(&custom_recipe).unwrap()).unwrap();
        assert_eq!(parsed, custom_recipe);
        assert_eq!(parsed.compute_id(), custom_recipe.id);
    }
}
