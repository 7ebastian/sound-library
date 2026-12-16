//! Fixture builders shared by the catalog tests. Every WAV is a small
//! synthetic signal written by the test into a temporary library folder.
#![allow(dead_code)]

use sl_core::{Config, JournalPref, LibraryConfig};
use sl_dsp::wav::{wav_bytes, ExtraChunk, SampleFormat, WavSpec};
use std::path::{Path, PathBuf};

pub const RATE: u32 = 48_000;

/// Deterministic noise in [-1, 1].
pub struct Lcg(pub u64);
impl Lcg {
    pub fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((self.0 >> 40) as f32 / (1u64 << 23) as f32) - 1.0
    }
}

pub fn noise(seed: u64, seconds: f64, amp: f32) -> Vec<f32> {
    let mut rng = Lcg(seed.wrapping_mul(2654435761).wrapping_add(17));
    (0..(seconds * RATE as f64) as usize).map(|_| rng.next() * amp).collect()
}

/// A hit with an exponential tail, preceded by a little silence.
pub fn hit(seed: u64, seconds: f64) -> Vec<f32> {
    let mut rng = Lcg(seed + 99);
    let lead = RATE as usize / 10;
    (0..(seconds * RATE as f64) as usize)
        .map(|i| {
            if i < lead {
                0.0
            } else {
                let t = (i - lead) as f32 / RATE as f32;
                rng.next() * 0.6 * (-t / 0.05).exp()
            }
        })
        .collect()
}

/// Interleave one mono signal onto both channels.
pub fn stereo(mono: &[f32]) -> Vec<f32> {
    mono.iter().flat_map(|s| [*s, *s]).collect()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// An iXML chunk with the given USER tags.
pub fn ixml(user: &[(&str, &str)]) -> ExtraChunk {
    let mut xml = String::from("<BWFXML>\n  <IXML_VERSION>1.61</IXML_VERSION>\n  <USER>\n");
    for (tag, value) in user {
        xml.push_str(&format!("    <{tag}>{}</{tag}>\n", xml_escape(value)));
    }
    xml.push_str("  </USER>\n</BWFXML>");
    ExtraChunk::after(b"iXML", xml.into_bytes())
}

/// A 602-byte `bext` chunk with a description and an originator.
pub fn bext(description: &str) -> ExtraChunk {
    let mut data = vec![0u8; 602];
    let d = description.as_bytes();
    data[..d.len().min(256)].copy_from_slice(&d[..d.len().min(256)]);
    data[256..256 + 9].copy_from_slice(b"Fixturist");
    ExtraChunk::before(b"bext", data)
}

/// A `cue ` chunk with one cue point per frame offset.
pub fn cue(frames: &[u32]) -> ExtraChunk {
    let mut data = (frames.len() as u32).to_le_bytes().to_vec();
    for (i, f) in frames.iter().enumerate() {
        data.extend_from_slice(&(i as u32 + 1).to_le_bytes()); // id
        data.extend_from_slice(&f.to_le_bytes()); // position
        data.extend_from_slice(b"data");
        data.extend_from_slice(&0u32.to_le_bytes()); // chunk start
        data.extend_from_slice(&0u32.to_le_bytes()); // block start
        data.extend_from_slice(&f.to_le_bytes()); // sample offset
    }
    ExtraChunk::after(b"cue ", data)
}

pub fn write_wav_file(path: &Path, samples: &[f32], channels: u16, chunks: &[ExtraChunk]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let spec = WavSpec { sample_rate: RATE, channels, format: SampleFormat::Pcm16 };
    std::fs::write(path, wav_bytes(spec, samples, chunks)).unwrap();
}

/// A quarter second of noise unique to `seed`.
pub fn write_small(path: &Path, seed: u64) {
    write_wav_file(path, &noise(seed, 0.25, 0.3), 1, &[]);
}

pub struct TestLibrary {
    pub dir: tempfile::TempDir,
    pub root: PathBuf,
    pub data_root: PathBuf,
}

impl TestLibrary {
    pub fn new() -> TestLibrary {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Sound Library").join("Fixture Pack");
        std::fs::create_dir_all(&root).unwrap();
        let data_root = dir.path().join("data");
        TestLibrary { dir, root, data_root }
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    pub fn library(&self, sheet: Option<&str>) -> LibraryConfig {
        LibraryConfig {
            id: "fixture".into(),
            name: Some("Fixture Pack".into()),
            root: self.root.clone(),
            sheet: sheet.map(PathBuf::from),
        }
    }

    pub fn config(&self, sheet: Option<&str>) -> Config {
        Config {
            data_root: self.data_root.clone(),
            data_volume: None,
            ledger_path: self.dir.path().join("ledger.sqlite"),
            journal_mode: JournalPref::Wal,
            image_cache_mib: 4,
            worker_socket: None,
            worker_program: None,
            libraries: vec![self.library(sheet)],
        }
    }

    pub fn catalog_path(&self, name: &str) -> PathBuf {
        self.data_root.join("catalog").join(format!("{name}.sqlite"))
    }

    /// Write a CSV spreadsheet with a `Filename` and a `Description` column.
    pub fn write_sheet(&self, name: &str, rows: &[(&str, &str)]) {
        let mut text = String::from("Filename,Description,Category,CatID\n");
        for (file, description) in rows {
            text.push_str(&format!("\"{}\",\"{}\",WATER,WATRTest\n", file, description.replace('"', "\"\"")));
        }
        std::fs::write(self.root.join(name), text).unwrap();
    }
}
