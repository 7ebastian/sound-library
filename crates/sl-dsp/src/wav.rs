//! A small RIFF/WAVE writer. Tests use it for synthetic fixtures and later
//! units use it for lossless stems. Extra chunks (`bext`, `iXML`, `cue `) can
//! be placed before or after the audio data.

use std::io;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    Pcm16,
    Pcm24,
    Float32,
}

impl SampleFormat {
    pub fn bits(&self) -> u16 {
        match self {
            SampleFormat::Pcm16 => 16,
            SampleFormat::Pcm24 => 24,
            SampleFormat::Float32 => 32,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WavSpec {
    pub sample_rate: u32,
    pub channels: u16,
    pub format: SampleFormat,
}

impl WavSpec {
    pub fn pcm24(sample_rate: u32, channels: u16) -> Self {
        WavSpec { sample_rate, channels, format: SampleFormat::Pcm24 }
    }
}

#[derive(Debug, Clone)]
pub struct ExtraChunk {
    pub id: [u8; 4],
    pub data: Vec<u8>,
    /// Written before the `data` chunk when true, after it otherwise.
    pub before_data: bool,
}

impl ExtraChunk {
    pub fn after(id: &[u8; 4], data: impl Into<Vec<u8>>) -> Self {
        ExtraChunk { id: *id, data: data.into(), before_data: false }
    }
    pub fn before(id: &[u8; 4], data: impl Into<Vec<u8>>) -> Self {
        ExtraChunk { id: *id, data: data.into(), before_data: true }
    }
}

fn push_chunk(out: &mut Vec<u8>, id: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(id);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    if data.len() % 2 == 1 {
        out.push(0);
    }
}

/// Encode interleaved `f32` samples as a complete WAV file in memory.
pub fn wav_bytes(spec: WavSpec, samples: &[f32], chunks: &[ExtraChunk]) -> Vec<u8> {
    let bytes_per_sample = (spec.format.bits() / 8) as usize;
    let block_align = bytes_per_sample * spec.channels as usize;
    let mut data = Vec::with_capacity(samples.len() * bytes_per_sample);
    match spec.format {
        SampleFormat::Pcm16 => {
            for s in samples {
                let v = (s.clamp(-1.0, 1.0) as f64 * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
                data.extend_from_slice(&v.to_le_bytes());
            }
        }
        SampleFormat::Pcm24 => {
            for s in samples {
                let v = (s.clamp(-1.0, 1.0) as f64 * 8_388_608.0)
                    .round()
                    .clamp(-8_388_608.0, 8_388_607.0) as i32;
                data.extend_from_slice(&v.to_le_bytes()[..3]);
            }
        }
        SampleFormat::Float32 => {
            for s in samples {
                data.extend_from_slice(&s.to_le_bytes());
            }
        }
    }

    let mut fmt = Vec::with_capacity(16);
    let tag: u16 = if spec.format == SampleFormat::Float32 { 3 } else { 1 };
    fmt.extend_from_slice(&tag.to_le_bytes());
    fmt.extend_from_slice(&spec.channels.to_le_bytes());
    fmt.extend_from_slice(&spec.sample_rate.to_le_bytes());
    fmt.extend_from_slice(&(spec.sample_rate * block_align as u32).to_le_bytes());
    fmt.extend_from_slice(&(block_align as u16).to_le_bytes());
    fmt.extend_from_slice(&spec.format.bits().to_le_bytes());

    let mut body = Vec::with_capacity(data.len() + 256);
    body.extend_from_slice(b"WAVE");
    push_chunk(&mut body, b"fmt ", &fmt);
    for c in chunks.iter().filter(|c| c.before_data) {
        push_chunk(&mut body, &c.id, &c.data);
    }
    push_chunk(&mut body, b"data", &data);
    for c in chunks.iter().filter(|c| !c.before_data) {
        push_chunk(&mut body, &c.id, &c.data);
    }

    let mut out = Vec::with_capacity(body.len() + 8);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

pub fn write_wav(
    path: &Path,
    spec: WavSpec,
    samples: &[f32],
    chunks: &[ExtraChunk],
) -> io::Result<()> {
    std::fs::write(path, wav_bytes(spec, samples, chunks))
}
