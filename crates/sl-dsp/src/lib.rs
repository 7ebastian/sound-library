//! Audio decoding, resampling, region planning and acoustic measurement
//! (KTD3, KTD10). This crate has no database and no configuration: it turns
//! paths and sample buffers into numbers and images.
//!
//! Conventions used everywhere:
//! - sample buffers are interleaved `f32` at the source rate unless a function
//!   says otherwise;
//! - positions are source sample frames, half-open `[start, end)`;
//! - a level that cannot be measured (silence, too short) is `None`, never an
//!   invented number.

pub mod decode;
pub mod measure;
pub mod pipeline;
pub mod profile;
pub mod regions;
pub mod resample;
pub mod spectrogram;
pub mod wav;

pub use decode::{decode_file, decode_region, probe, AudioBuffer, AudioInfo, Decoder};
pub use measure::{
    loop_seam, measure, measure_bed_stationarity, measure_profile, power_spectrum,
    BedStationarity, Measurement, SpikeEvent,
};
pub use pipeline::{analyze_file, FileAnalysis, DEFAULT_MEMORY_BUDGET};
pub use profile::{
    analyze_buffer, FileProfile, Grid, Onset, PeakLevel, StreamAnalyzer, BAND_EDGES_HZ, N_BANDS,
};
pub use regions::{base_windows, plan_regions, RegionHints, RegionKind, RegionSpan};
pub use resample::{region_mono_at_rate, resample_interleaved, resample_mono, to_mono};
pub use spectrogram::{spectrogram_png, waveform_png, ImageMeta, ImageOptions};

/// Bump when regions or measurements change meaning, so stored analysis is redone.
pub const ANALYSIS_VERSION: i64 = 1;

#[derive(Debug, thiserror::Error)]
pub enum DspError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsupported audio: {0}")]
    Unsupported(String),
    #[error("decode failed: {0}")]
    Decode(String),
    #[error("truncated decode: expected {expected} frames, got {got}")]
    Truncated { expected: u64, got: u64 },
    #[error("invalid range: {0}")]
    InvalidRange(String),
    #[error("image: {0}")]
    Image(String),
}

pub type Result<T> = std::result::Result<T, DspError>;

/// `20·log10(x)` for a linear amplitude, `None` at or below digital silence.
pub fn amp_to_db(x: f64) -> Option<f64> {
    if x.is_finite() && x > 1e-9 {
        Some(20.0 * x.log10())
    } else {
        None
    }
}

/// `10·log10(x)` for a linear power, `None` at or below digital silence.
pub fn power_to_db(x: f64) -> Option<f64> {
    if x.is_finite() && x > 1e-18 {
        Some(10.0 * x.log10())
    } else {
        None
    }
}
