//! Facts the review page needs about each preview file: length, waveform
//! peaks and a measured level, plus the gain offsets that match one group of
//! previews for listening. The offsets are for the page only and never touch
//! a file.

use sl_dsp::Decoder;
use sl_ledger::Loudness;
use std::path::Path;
use std::process::{Command, Stdio};

/// Longest preview the page will load. Previews are decoded whole, here and
/// in the browser.
pub const MAX_PREVIEW_SECONDS: f64 = 300.0;
/// (min, max) pairs kept per file for the waveform.
pub const PEAK_PAIRS: usize = 1200;
/// A level-match offset never attenuates further than this.
pub const MAX_ATTENUATION_DB: f64 = 24.0;

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` GUID for `WAVE_FORMAT_EXTENSIBLE`.
const IEEE_FLOAT_SUBFORMAT: [u8; 16] = [
    0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00,
    0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71,
];

#[derive(Debug, thiserror::Error)]
pub enum MediaError {
    #[error("{0} is not a file")]
    Missing(String),
    #[error("{name} could not be decoded: {message}")]
    Decode { name: String, message: String },
    #[error("{name} runs {seconds:.0} s; previews are limited to {MAX_PREVIEW_SECONDS:.0} s")]
    TooLong { name: String, seconds: f64 },
    #[error("{0} holds no audio")]
    Empty(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioFacts {
    pub duration_s: f64,
    pub sample_rate: u32,
    pub channels: u16,
    /// Integrated loudness in LUFS, when the file is long and loud enough to have one.
    pub lufs_i: Option<f64>,
    /// RMS level in dBFS, `None` for silence.
    pub rms_db: Option<f64>,
    /// Signed (min, max) pairs across the file, all channels together.
    pub peaks: Vec<i8>,
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

/// Decode a preview (WAV, m4a, webm, ogg, opus, mp3, flac) and measure it.
///
/// Uses `sl_dsp::Decoder` first and falls back to `ffmpeg` when Symphonia
/// cannot open or decode a compressed container or codec.
pub fn describe(path: &Path) -> Result<AudioFacts, MediaError> {
    let name = file_name(path);
    if !path.is_file() {
        return Err(MediaError::Missing(name));
    }
    let decoded = match decode_with_dsp(path, &name) {
        Ok(pcm) => pcm,
        Err(MediaError::Decode { message: dsp_error, .. }) => {
            match decode_with_ffmpeg(path, &name) {
                Ok(pcm) => pcm,
                Err(MediaError::Decode { message: ff_error, .. }) => {
                    return Err(MediaError::Decode {
                        name,
                        message: format!("{dsp_error}; ffmpeg fallback failed: {ff_error}"),
                    });
                }
                Err(other) => return Err(other),
            }
        }
        Err(other) => return Err(other),
    };
    build_facts(name, decoded.samples, decoded.sample_rate, decoded.channels)
}

struct DecodedPcm {
    samples: Vec<f32>,
    sample_rate: u32,
    channels: usize,
}

fn decode_with_dsp(path: &Path, name: &str) -> Result<DecodedPcm, MediaError> {
    let decode = |e: sl_dsp::DspError| MediaError::Decode { name: name.to_string(), message: e.to_string() };
    let mut decoder = Decoder::open(path).map_err(decode)?;
    let info = decoder.info();
    if info.duration_s() > MAX_PREVIEW_SECONDS {
        return Err(MediaError::TooLong { name: name.to_string(), seconds: info.duration_s() });
    }
    let limit = (MAX_PREVIEW_SECONDS * info.sample_rate as f64) as usize * info.channels;
    let mut samples: Vec<f32> = Vec::with_capacity((info.frames as usize).saturating_mul(info.channels).min(limit));
    // Compressed files can decode a few frames more or fewer than the header
    // declares, so the decoded length is the one that counts.
    while let Some(block) = decoder.next_block().map_err(decode)? {
        samples.extend_from_slice(block);
        if samples.len() > limit {
            return Err(MediaError::TooLong { name: name.to_string(), seconds: MAX_PREVIEW_SECONDS });
        }
    }
    Ok(DecodedPcm { samples, sample_rate: info.sample_rate, channels: info.channels })
}

fn decode_with_ffmpeg(path: &Path, name: &str) -> Result<DecodedPcm, MediaError> {
    // Cap decoding just past MAX_PREVIEW_SECONDS so huge files cannot exhaust
    // memory, while still letting us detect and report MediaError::TooLong.
    let cap = format!("{:.3}", MAX_PREVIEW_SECONDS + 1.0);
    let output = Command::new("ffmpeg")
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(path)
        .args(["-t", &cap, "-vn", "-sn", "-dn", "-f", "wav", "-acodec", "pcm_f32le", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| MediaError::Decode { name: name.to_string(), message: format!("could not run ffmpeg: {e}") })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let message = if stderr.is_empty() {
            format!("ffmpeg exited with status {}", output.status)
        } else {
            stderr
        };
        return Err(MediaError::Decode { name: name.to_string(), message });
    }
    let pcm = parse_f32le_wav(&output.stdout)
        .map_err(|message| MediaError::Decode { name: name.to_string(), message })?;
    let limit = (MAX_PREVIEW_SECONDS * pcm.sample_rate as f64) as usize * pcm.channels;
    if pcm.samples.len() > limit {
        let seconds = (pcm.samples.len() / pcm.channels) as f64 / pcm.sample_rate as f64;
        return Err(MediaError::TooLong { name: name.to_string(), seconds });
    }
    Ok(pcm)
}

/// Parse a RIFF/WAV byte stream containing interleaved `pcm_f32le` samples.
/// Tolerates streaming `0xFFFFFFFF` chunk sizes produced by `ffmpeg ... pipe:1`
/// and both `WAVE_FORMAT_IEEE_FLOAT` (3) and `WAVE_FORMAT_EXTENSIBLE` (0xFFFE).
fn parse_f32le_wav(bytes: &[u8]) -> Result<DecodedPcm, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("ffmpeg output is not a RIFF/WAVE stream".into());
    }
    let mut sample_rate: Option<u32> = None;
    let mut channels: Option<usize> = None;
    let mut data_slice: Option<&[u8]> = None;

    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([bytes[pos + 4], bytes[pos + 5], bytes[pos + 6], bytes[pos + 7]]);
        pos += 8;

        if id == b"data" {
            let end = if size == u32::MAX {
                bytes.len()
            } else {
                pos.saturating_add(size as usize).min(bytes.len())
            };
            data_slice = Some(&bytes[pos..end]);
            if sample_rate.is_some() || size == u32::MAX {
                break;
            }
            let padded = (size as usize).saturating_add(size as usize & 1);
            pos = pos.saturating_add(padded);
            continue;
        }

        if size == u32::MAX {
            return Err("unexpected streaming size on non-data WAV chunk".into());
        }
        let chunk_len = size as usize;
        let Some(chunk_end) = pos.checked_add(chunk_len) else {
            return Err("WAV chunk size overflow".into());
        };
        if chunk_end > bytes.len() {
            return Err("truncated WAV chunk in ffmpeg output".into());
        }
        let payload = &bytes[pos..chunk_end];

        if id == b"fmt " {
            if payload.len() < 16 {
                return Err("WAV fmt chunk is too short".into());
            }
            let audio_format = u16::from_le_bytes([payload[0], payload[1]]);
            let ch = u16::from_le_bytes([payload[2], payload[3]]) as usize;
            let sr = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
            let bits = u16::from_le_bytes([payload[14], payload[15]]);
            let is_f32 = match audio_format {
                WAVE_FORMAT_IEEE_FLOAT => true,
                WAVE_FORMAT_EXTENSIBLE => payload.len() >= 40 && payload[24..40] == IEEE_FLOAT_SUBFORMAT,
                _ => false,
            };
            if !is_f32 || bits != 32 {
                return Err(format!("expected 32-bit IEEE float WAV, got format 0x{audio_format:04x} ({bits}-bit)"));
            }
            if ch == 0 || sr == 0 {
                return Err("WAV fmt chunk reports zero channels or sample rate".into());
            }
            channels = Some(ch);
            sample_rate = Some(sr);
        }

        pos = chunk_end.saturating_add(chunk_len & 1);
    }

    let sample_rate = sample_rate.ok_or_else(|| "WAV stream missing fmt chunk".to_string())?;
    let channels = channels.ok_or_else(|| "WAV stream missing channel count".to_string())?;
    let data = data_slice.ok_or_else(|| "WAV stream missing data chunk".to_string())?;

    let mut samples: Vec<f32> = data
        .chunks_exact(4)
        .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    let complete_samples = (samples.len() / channels) * channels;
    samples.truncate(complete_samples);

    Ok(DecodedPcm { samples, sample_rate, channels })
}

fn build_facts(name: String, samples: Vec<f32>, sample_rate: u32, channels: usize) -> Result<AudioFacts, MediaError> {
    let frames = samples.len() / channels;
    if frames == 0 {
        return Err(MediaError::Empty(name));
    }
    let measured = sl_dsp::measure(&samples, channels, sample_rate);
    Ok(AudioFacts {
        duration_s: frames as f64 / sample_rate as f64,
        sample_rate,
        channels: channels as u16,
        lufs_i: measured.lufs_i,
        rms_db: measured.rms_db,
        peaks: peaks(&samples, channels, PEAK_PAIRS),
    })
}

/// Reduce interleaved samples to at most `pairs` signed (min, max) pairs.
pub fn peaks(samples: &[f32], channels: usize, pairs: usize) -> Vec<i8> {
    let channels = channels.max(1);
    let frames = samples.len() / channels;
    let pairs = pairs.min(frames);
    let mut out = Vec::with_capacity(pairs * 2);
    for i in 0..pairs {
        let start = i * frames / pairs;
        let end = ((i + 1) * frames / pairs).max(start + 1);
        let (mut lo, mut hi) = (0.0f32, 0.0f32);
        for v in &samples[start * channels..end * channels] {
            lo = lo.min(*v);
            hi = hi.max(*v);
        }
        out.push((lo.clamp(-1.0, 1.0) * 127.0).round() as i8);
        out.push((hi.clamp(-1.0, 1.0) * 127.0).round() as i8);
    }
    out
}

/// Level and gain offset for each file of one group heard against each other.
///
/// Every file is matched down to the quietest one, so an offset never boosts
/// and cannot clip. Integrated loudness is the basis when every audible file
/// has one; otherwise RMS, which is defined for short events too. A silent
/// file gets no level and no offset.
pub fn match_levels(group: &[&AudioFacts]) -> Vec<(Option<Loudness>, Option<f64>)> {
    let audible: Vec<&&AudioFacts> = group.iter().filter(|f| f.rms_db.is_some()).collect();
    let use_lufs = !audible.is_empty() && audible.iter().all(|f| f.lufs_i.is_some());
    let level = |f: &AudioFacts| if use_lufs { f.lufs_i } else { f.rms_db };
    let basis = if use_lufs { "lufs_i" } else { "rms" };
    let quietest = audible.iter().filter_map(|f| level(f)).fold(f64::INFINITY, f64::min);
    group
        .iter()
        .map(|f| match level(f) {
            Some(db) => {
                let gain = (quietest - db).max(-MAX_ATTENUATION_DB);
                let round = |v: f64| (v * 100.0).round() / 100.0;
                (Some(Loudness { basis: basis.to_string(), db: round(db) }), Some(round(gain)))
            }
            None => (None, None),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(lufs_i: Option<f64>, rms_db: Option<f64>) -> AudioFacts {
        AudioFacts { duration_s: 1.0, sample_rate: 48_000, channels: 1, lufs_i, rms_db, peaks: vec![] }
    }

    #[test]
    fn levels_match_down_to_the_quietest_file() {
        let (a, b, c) = (facts(Some(-18.0), Some(-20.0)), facts(Some(-23.5), Some(-26.0)), facts(Some(-20.0), Some(-21.0)));
        let out = match_levels(&[&a, &b, &c]);
        assert_eq!(out.iter().map(|(_, g)| g.unwrap()).collect::<Vec<_>>(), [-5.5, 0.0, -3.5]);
        assert!(out.iter().all(|(l, _)| l.as_ref().unwrap().basis == "lufs_i"));
    }

    #[test]
    fn short_events_fall_back_to_rms_and_silence_is_left_alone() {
        let (a, b, silent) = (facts(None, Some(-12.0)), facts(Some(-20.0), Some(-15.0)), facts(None, None));
        let out = match_levels(&[&a, &b, &silent]);
        assert_eq!(out[0].1, Some(-3.0));
        assert_eq!(out[1].1, Some(0.0));
        assert_eq!(out[0].0.as_ref().unwrap().basis, "rms");
        assert_eq!(out[2], (None, None));
    }

    #[test]
    fn a_far_quieter_file_does_not_bury_the_others() {
        let (a, b) = (facts(Some(-14.0), Some(-16.0)), facts(Some(-60.0), Some(-62.0)));
        assert_eq!(match_levels(&[&a, &b])[0].1, Some(-MAX_ATTENUATION_DB));
    }

    #[test]
    fn peaks_keep_the_extremes_of_every_channel() {
        let samples = [0.0, 0.5, -1.0, 0.25, 0.1, -0.1, 0.2, 1.0];
        assert_eq!(peaks(&samples, 2, 2), vec![-127, 64, -13, 127]);
        assert_eq!(peaks(&samples, 2, 100).len(), 8, "never more pairs than frames");
    }

    #[test]
    fn parses_streaming_f32le_wav_with_fact_and_odd_chunks() {
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&u32::MAX.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        // fmt chunk (18 bytes, IEEE float stereo 48kHz)
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&18u32.to_le_bytes());
        wav.extend_from_slice(&WAVE_FORMAT_IEEE_FLOAT.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 8).to_le_bytes());
        wav.extend_from_slice(&8u16.to_le_bytes());
        wav.extend_from_slice(&32u16.to_le_bytes());
        wav.extend_from_slice(&0u16.to_le_bytes());
        // fact chunk (4 bytes)
        wav.extend_from_slice(b"fact");
        wav.extend_from_slice(&4u32.to_le_bytes());
        wav.extend_from_slice(&2u32.to_le_bytes());
        // odd-length JUNK chunk (3 bytes + 1 pad byte)
        wav.extend_from_slice(b"JUNK");
        wav.extend_from_slice(&3u32.to_le_bytes());
        wav.extend_from_slice(b"abc\0");
        // streaming data chunk
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&u32::MAX.to_le_bytes());
        let expected = [0.25f32, -0.5, 0.75, -1.0];
        for s in expected {
            wav.extend_from_slice(&s.to_le_bytes());
        }

        let pcm = parse_f32le_wav(&wav).unwrap();
        assert_eq!(pcm.sample_rate, 48_000);
        assert_eq!(pcm.channels, 2);
        assert_eq!(pcm.samples, expected);
    }

    #[test]
    fn parses_extensible_f32le_wav_for_multichannel() {
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&u32::MAX.to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&40u32.to_le_bytes());
        wav.extend_from_slice(&WAVE_FORMAT_EXTENSIBLE.to_le_bytes());
        wav.extend_from_slice(&6u16.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 24).to_le_bytes());
        wav.extend_from_slice(&24u16.to_le_bytes());
        wav.extend_from_slice(&32u16.to_le_bytes());
        wav.extend_from_slice(&22u16.to_le_bytes()); // cbSize
        wav.extend_from_slice(&32u16.to_le_bytes()); // wValidBitsPerSample
        wav.extend_from_slice(&0x3fu32.to_le_bytes()); // dwChannelMask
        wav.extend_from_slice(&IEEE_FLOAT_SUBFORMAT);
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&u32::MAX.to_le_bytes());
        let frame = [0.1f32, 0.2, 0.3, 0.4, 0.5, 0.6];
        for s in frame {
            wav.extend_from_slice(&s.to_le_bytes());
        }
        let pcm = parse_f32le_wav(&wav).unwrap();
        assert_eq!(pcm.sample_rate, 48_000);
        assert_eq!(pcm.channels, 6);
        assert_eq!(pcm.samples, frame);
    }
}
