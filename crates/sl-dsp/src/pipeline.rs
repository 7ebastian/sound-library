//! Whole-file analysis: decode once, profile, plan regions and measure each.
//!
//! Files that fit the memory budget are decoded once and held while their
//! regions are measured. Larger files are profiled from the stream and each
//! region is then read back by seeking, so memory stays bounded either way.

use crate::decode::{decode_region_with, Decoder};
use crate::measure::{measure, Measurement};
use crate::profile::{FileProfile, StreamAnalyzer};
use crate::regions::{plan_regions, RegionSpan};
use crate::{DspError, Result};
use std::path::Path;

/// Default ceiling for holding one decoded file in memory.
pub const DEFAULT_MEMORY_BUDGET: usize = 512 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct FileAnalysis {
    pub profile: FileProfile,
    pub regions: Vec<(RegionSpan, Measurement)>,
}

/// Analyse one file. `cues` are explicit cue points kept as hints.
pub fn analyze_file(path: &Path, cues: &[u64], memory_budget: usize) -> Result<FileAnalysis> {
    let mut dec = Decoder::open(path)?;
    let info = dec.info();
    let decoded_bytes = (info.frames as usize)
        .saturating_mul(info.channels)
        .saturating_mul(std::mem::size_of::<f32>());
    let mut analyzer = StreamAnalyzer::new(info.sample_rate, info.channels);

    if decoded_bytes <= memory_budget {
        let mut samples: Vec<f32> = Vec::with_capacity(decoded_bytes / std::mem::size_of::<f32>());
        while let Some(block) = dec.next_block()? {
            analyzer.push(block);
            samples.extend_from_slice(block);
        }
        let got = (samples.len() / info.channels) as u64;
        if got != info.frames {
            return Err(DspError::Truncated { expected: info.frames, got });
        }
        let profile = analyzer.finish();
        let regions = plan_regions(&profile, cues)
            .into_iter()
            .map(|span| {
                let s = span.start_frame as usize * info.channels;
                let e = span.end_frame as usize * info.channels;
                let m = measure(&samples[s..e], info.channels, info.sample_rate);
                (span, m)
            })
            .collect();
        return Ok(FileAnalysis { profile, regions });
    }

    let mut got = 0u64;
    while let Some(block) = dec.next_block()? {
        got += (block.len() / info.channels) as u64;
        analyzer.push(block);
    }
    if got != info.frames {
        return Err(DspError::Truncated { expected: info.frames, got });
    }
    let profile = analyzer.finish();
    let mut regions = Vec::new();
    for span in plan_regions(&profile, cues) {
        let buf = decode_region_with(&mut dec, span.start_frame, span.end_frame)?;
        let m = measure(&buf.samples, buf.channels, buf.sample_rate);
        regions.push((span, m));
    }
    Ok(FileAnalysis { profile, regions })
}
