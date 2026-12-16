//! Decoding with Symphonia (KTD10). Reads are streamed in bounded blocks and
//! a decode that ends short of the declared length is rejected.

use crate::{DspError, Result};
use std::fs::File;
use std::path::Path;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{Decoder as SymDecoder, DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioInfo {
    pub sample_rate: u32,
    pub channels: usize,
    /// Frame count declared by the container.
    pub frames: u64,
}

impl AudioInfo {
    pub fn duration_s(&self) -> f64 {
        self.frames as f64 / self.sample_rate as f64
    }
}

/// Interleaved `f32` audio at its source rate.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioBuffer {
    pub sample_rate: u32,
    pub channels: usize,
    pub samples: Vec<f32>,
}

impl AudioBuffer {
    pub fn frames(&self) -> u64 {
        if self.channels == 0 {
            0
        } else {
            (self.samples.len() / self.channels) as u64
        }
    }

    /// Interleaved samples for frames `[start, end)`, clamped to the buffer.
    pub fn slice(&self, start: u64, end: u64) -> &[f32] {
        let frames = self.frames();
        let s = start.min(frames) as usize * self.channels;
        let e = end.min(frames) as usize * self.channels;
        &self.samples[s..e.max(s)]
    }

    pub fn to_mono(&self) -> Vec<f32> {
        crate::resample::to_mono(&self.samples, self.channels)
    }
}

/// A streaming decoder that yields interleaved blocks in order.
pub struct Decoder {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn SymDecoder>,
    track_id: u32,
    info: AudioInfo,
    buf: Option<SampleBuffer<f32>>,
    /// Frame index of the next sample `next_block` will return.
    position: u64,
    /// After a seek: frames to drop so the next block starts at the target.
    seek_target: Option<u64>,
}

fn sym_err(e: SymError) -> DspError {
    match e {
        SymError::IoError(io) => DspError::Io(io),
        SymError::Unsupported(s) => DspError::Unsupported(s.to_string()),
        other => DspError::Decode(other.to_string()),
    }
}

impl Decoder {
    pub fn open(path: &Path) -> Result<Decoder> {
        let file = File::open(path)?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let probed = symphonia::default::get_probe()
            .format(&hint, mss, &FormatOptions::default(), &MetadataOptions::default())
            .map_err(sym_err)?;
        let format = probed.format;
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| DspError::Unsupported("no audio track".into()))?;
        let params = track.codec_params.clone();
        let track_id = track.id;
        let sample_rate = params
            .sample_rate
            .ok_or_else(|| DspError::Unsupported("unknown sample rate".into()))?;
        let channels = params
            .channels
            .map(|c| c.count())
            .ok_or_else(|| DspError::Unsupported("unknown channel layout".into()))?;
        let frames = params
            .n_frames
            .ok_or_else(|| DspError::Unsupported("unknown length".into()))?;
        if sample_rate == 0 || channels == 0 {
            return Err(DspError::Unsupported("empty format".into()));
        }
        // A corrupt header must not drive analysis buffer sizes.
        if !(8_000..=384_000).contains(&sample_rate) || channels > 64 {
            return Err(DspError::Unsupported(format!(
                "sample rate {sample_rate} Hz or {channels} channels outside supported range"
            )));
        }
        let decoder = symphonia::default::get_codecs()
            .make(&params, &DecoderOptions::default())
            .map_err(sym_err)?;
        Ok(Decoder {
            format,
            decoder,
            track_id,
            info: AudioInfo { sample_rate, channels, frames },
            buf: None,
            position: 0,
            seek_target: None,
        })
    }

    pub fn info(&self) -> AudioInfo {
        self.info
    }

    /// Frame index of the next sample to be returned.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// Continue decoding from `frame`, sample accurately.
    pub fn seek(&mut self, frame: u64) -> Result<()> {
        if frame > self.info.frames {
            return Err(DspError::InvalidRange(format!(
                "seek to {frame} beyond {} frames",
                self.info.frames
            )));
        }
        self.format
            .seek(SeekMode::Accurate, SeekTo::TimeStamp { ts: frame, track_id: self.track_id })
            .map_err(sym_err)?;
        self.decoder.reset();
        self.seek_target = Some(frame);
        self.position = frame;
        Ok(())
    }

    /// The next interleaved block, or `None` at the end of the stream.
    pub fn next_block(&mut self) -> Result<Option<&[f32]>> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(p) => p,
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return Ok(None)
                }
                Err(e) => return Err(sym_err(e)),
            };
            if packet.track_id() != self.track_id {
                continue;
            }
            let packet_ts = packet.ts();
            let decoded = self.decoder.decode(&packet).map_err(sym_err)?;
            let frames = decoded.frames();
            if frames == 0 {
                continue;
            }
            if self.buf.as_ref().map(|b| b.capacity() < frames * self.info.channels).unwrap_or(true) {
                self.buf = Some(SampleBuffer::<f32>::new(decoded.capacity() as u64, *decoded.spec()));
            }
            let buf = self.buf.as_mut().expect("sample buffer allocated");
            buf.copy_interleaved_ref(decoded);
            let mut skip = 0usize;
            if let Some(target) = self.seek_target {
                if packet_ts + frames as u64 <= target {
                    continue;
                }
                skip = target.saturating_sub(packet_ts) as usize;
                self.seek_target = None;
            }
            let ch = self.info.channels;
            self.position += (frames - skip) as u64;
            let samples = &self.buf.as_ref().expect("sample buffer allocated").samples()[skip * ch..frames * ch];
            return Ok(Some(samples));
        }
    }
}

/// Format facts without decoding audio.
pub fn probe(path: &Path) -> Result<AudioInfo> {
    Ok(Decoder::open(path)?.info())
}

/// Decode a whole file. Fails when the stream ends short of the declared length.
pub fn decode_file(path: &Path) -> Result<AudioBuffer> {
    let mut dec = Decoder::open(path)?;
    let info = dec.info();
    let mut samples = Vec::with_capacity((info.frames as usize).saturating_mul(info.channels));
    while let Some(block) = dec.next_block()? {
        samples.extend_from_slice(block);
    }
    let got = (samples.len() / info.channels) as u64;
    if got != info.frames {
        return Err(DspError::Truncated { expected: info.frames, got });
    }
    Ok(AudioBuffer { sample_rate: info.sample_rate, channels: info.channels, samples })
}

/// Decode source frames `[start_frame, end_frame)` at the source rate.
pub fn decode_region(path: &Path, start_frame: u64, end_frame: u64) -> Result<AudioBuffer> {
    let mut dec = Decoder::open(path)?;
    decode_region_with(&mut dec, start_frame, end_frame)
}

/// As [`decode_region`], reusing an open decoder for several regions of one file.
pub fn decode_region_with(dec: &mut Decoder, start_frame: u64, end_frame: u64) -> Result<AudioBuffer> {
    let info = dec.info();
    if start_frame > end_frame || end_frame > info.frames {
        return Err(DspError::InvalidRange(format!(
            "[{start_frame}, {end_frame}) outside {} frames",
            info.frames
        )));
    }
    let want = (end_frame - start_frame) as usize * info.channels;
    let mut samples = Vec::with_capacity(want);
    if want > 0 {
        dec.seek(start_frame)?;
        while samples.len() < want {
            match dec.next_block()? {
                Some(block) => {
                    let take = block.len().min(want - samples.len());
                    samples.extend_from_slice(&block[..take]);
                }
                None => break,
            }
        }
    }
    if samples.len() != want {
        return Err(DspError::Truncated {
            expected: end_frame - start_frame,
            got: (samples.len() / info.channels) as u64,
        });
    }
    Ok(AudioBuffer { sample_rate: info.sample_rate, channels: info.channels, samples })
}
