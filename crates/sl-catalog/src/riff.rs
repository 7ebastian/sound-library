//! RIFF/WAVE reader for structure and embedded text (KTD10).
//!
//! Only small text chunks are read: `fmt `, `bext`, `iXML`, `_PMX` (XMP),
//! `LIST/INFO` and `cue `. Audio data and every other chunk, including the
//! `ID3 ` and `SMED` chunks that carry embedded images, are skipped by
//! seeking. All text is untrusted and passes through `sl_core::text`.

use sl_core::text::{decode_fixed, sanitize};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Largest text chunk that is read into memory.
const MAX_TEXT_CHUNK: u64 = 1024 * 1024;
/// Most distinct custom iXML USER tags kept per file.
const MAX_CUSTOM_FIELDS: usize = 48;
const MAX_CUES: usize = 4096;
const MAX_CHUNKS: usize = 4096;

/// Where a metadata value came from, in priority order (lower wins).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Source {
    IxmlUser,
    IxmlSteinberg,
    Xmp,
    Bext,
    Info,
    Sheet,
    Filename,
    Folder,
}

impl Source {
    pub fn as_str(&self) -> &'static str {
        match self {
            Source::IxmlUser => "ixml_user",
            Source::IxmlSteinberg => "ixml_steinberg",
            Source::Xmp => "xmp",
            Source::Bext => "bext",
            Source::Info => "info",
            Source::Sheet => "sheet",
            Source::Filename => "filename",
            Source::Folder => "folder",
        }
    }

    pub fn priority(&self) -> i64 {
        *self as i64 + 1
    }

    /// Sources that are re-read from the file itself on every scan.
    pub const EMBEDDED: [Source; 7] = [
        Source::IxmlUser,
        Source::IxmlSteinberg,
        Source::Xmp,
        Source::Bext,
        Source::Info,
        Source::Filename,
        Source::Folder,
    ];
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldCandidate {
    pub field: String,
    pub source: Source,
    pub value: String,
}

impl FieldCandidate {
    /// A sanitised candidate, or `None` when the value is empty.
    pub fn new(field: &str, source: Source, raw: &str) -> Option<FieldCandidate> {
        sanitize(raw).map(|value| FieldCandidate { field: field.to_string(), source, value })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RiffInfo {
    /// `wav_pcm` or `wav_float`.
    pub format: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub block_align: u16,
    pub frames: u64,
    pub data_offset: u64,
    pub data_bytes: u64,
    pub cue_frames: Vec<u64>,
    pub fields: Vec<FieldCandidate>,
}

#[derive(Debug, thiserror::Error)]
pub enum RiffError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("not_riff_wave")]
    NotRiff,
    #[error("riff_size_mismatch: header declares {declared} bytes, file has {actual}")]
    SizeMismatch { declared: u64, actual: u64 },
    #[error("chunk_overrun: chunk {id:?} at {offset} runs past the end of the file")]
    ChunkOverrun { id: String, offset: u64 },
    #[error("missing_chunk: {0}")]
    MissingChunk(&'static str),
    #[error("unsupported_format: {0}")]
    Unsupported(String),
}

pub fn read_riff(path: &Path) -> Result<RiffInfo, RiffError> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    read_riff_from(&mut file, size)
}

fn read_exact_at<R: Read + Seek>(r: &mut R, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
    r.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

fn u16le(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}

fn u32le(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

pub fn read_riff_from<R: Read + Seek>(r: &mut R, file_size: u64) -> Result<RiffInfo, RiffError> {
    if file_size < 12 {
        return Err(RiffError::NotRiff);
    }
    let head = read_exact_at(r, 0, 12)?;
    if &head[0..4] == b"RF64" || &head[0..4] == b"BW64" {
        return Err(RiffError::Unsupported("rf64".into()));
    }
    if &head[0..4] != b"RIFF" || &head[8..12] != b"WAVE" {
        return Err(RiffError::NotRiff);
    }
    let declared = u32le(&head, 4) as u64 + 8;
    // Some commercial library exporters (e.g. Soundminer / UCS tools) write the full
    // file size into the RIFF size field instead of `file_size - 8`, leaving `declared == file_size + 8`.
    // Inner chunk bounds (`body + size > file_size`) still catch any genuine truncation below.
    if declared != file_size && declared != file_size.saturating_add(8) {
        return Err(RiffError::SizeMismatch { declared, actual: file_size });
    }

    let mut info = RiffInfo::default();
    let mut have_fmt = false;
    let mut have_data = false;
    let mut pos = 12u64;
    let mut chunks = 0usize;
    while pos + 8 <= file_size && chunks < MAX_CHUNKS {
        chunks += 1;
        let header = read_exact_at(r, pos, 8)?;
        let id: [u8; 4] = [header[0], header[1], header[2], header[3]];
        let size = u32le(&header, 4) as u64;
        let body = pos + 8;
        if body + size > file_size {
            return Err(RiffError::ChunkOverrun {
                id: String::from_utf8_lossy(&id).into_owned(),
                offset: pos,
            });
        }
        let read_text = |r: &mut R| -> std::io::Result<Vec<u8>> {
            read_exact_at(r, body, size.min(MAX_TEXT_CHUNK) as usize)
        };
        match &id {
            b"fmt " if size >= 16 => {
                let b = read_exact_at(r, body, size.min(40) as usize)?;
                let mut tag = u16le(&b, 0);
                info.channels = u16le(&b, 2);
                info.sample_rate = u32le(&b, 4);
                info.block_align = u16le(&b, 12);
                info.bits_per_sample = u16le(&b, 14);
                if tag == 0xFFFE && b.len() >= 26 {
                    // WAVE_FORMAT_EXTENSIBLE: the real tag opens the sub-format GUID.
                    tag = u16le(&b, 24);
                }
                info.format = match tag {
                    1 => "wav_pcm".to_string(),
                    3 => "wav_float".to_string(),
                    other => return Err(RiffError::Unsupported(format!("format tag {other}"))),
                };
                have_fmt = true;
            }
            b"data" => {
                if !have_data {
                    info.data_offset = body;
                    info.data_bytes = size;
                    have_data = true;
                }
            }
            b"bext" => {
                let b = read_exact_at(r, body, size.min(602) as usize)?;
                parse_bext(&b, &mut info.fields);
            }
            b"iXML" => {
                let b = read_text(r)?;
                parse_ixml(&String::from_utf8_lossy(&b), &mut info.fields);
            }
            b"_PMX" => {
                let b = read_text(r)?;
                parse_xmp(&String::from_utf8_lossy(&b), &mut info.fields);
            }
            b"LIST" if size >= 4 => {
                let kind = read_exact_at(r, body, 4)?;
                if &kind == b"INFO" {
                    let b = read_text(r)?;
                    parse_info(&b[4..], &mut info.fields);
                }
            }
            b"cue " if size >= 4 => {
                let b = read_text(r)?;
                let count = (u32le(&b, 0) as usize).min(MAX_CUES);
                for i in 0..count {
                    let at = 4 + i * 24;
                    if at + 24 > b.len() {
                        break;
                    }
                    // dwSampleOffset: the frame inside the data chunk.
                    info.cue_frames.push(u32le(&b, at + 20) as u64);
                }
            }
            _ => {}
        }
        pos = body + size + (size & 1);
    }

    if !have_fmt {
        return Err(RiffError::MissingChunk("fmt"));
    }
    if !have_data {
        return Err(RiffError::MissingChunk("data"));
    }
    if info.channels == 0 || info.sample_rate == 0 || info.block_align == 0 {
        return Err(RiffError::Unsupported("empty format".into()));
    }
    // A corrupt header must not drive analysis buffer sizes.
    if !(8_000..=384_000).contains(&info.sample_rate) || info.channels > 64 {
        return Err(RiffError::Unsupported(format!(
            "sample rate {} Hz or {} channels outside supported range",
            info.sample_rate, info.channels
        )));
    }
    let bits_ok = match info.format.as_str() {
        "wav_pcm" => matches!(info.bits_per_sample, 8 | 16 | 24 | 32),
        _ => matches!(info.bits_per_sample, 32 | 64),
    };
    if !bits_ok {
        return Err(RiffError::Unsupported(format!(
            "{} at {} bits",
            info.format, info.bits_per_sample
        )));
    }
    info.frames = info.data_bytes / info.block_align as u64;
    info.cue_frames.retain(|c| *c <= info.frames);
    info.cue_frames.sort_unstable();
    info.cue_frames.dedup();
    Ok(info)
}

fn push(out: &mut Vec<FieldCandidate>, field: &str, source: Source, raw: &str) {
    if let Some(c) = FieldCandidate::new(field, source, raw) {
        if !out.contains(&c) {
            out.push(c);
        }
    }
}

fn parse_bext(b: &[u8], out: &mut Vec<FieldCandidate>) {
    let field = |from: usize, to: usize| -> String {
        if b.len() >= to {
            decode_fixed(&b[from..to])
        } else if b.len() > from {
            decode_fixed(&b[from..])
        } else {
            String::new()
        }
    };
    push(out, "description", Source::Bext, &field(0, 256));
    push(out, "originator", Source::Bext, &field(256, 288));
    push(out, "originator_reference", Source::Bext, &field(288, 320));
    push(out, "origination_date", Source::Bext, &field(320, 330));
}

fn parse_info(mut b: &[u8], out: &mut Vec<FieldCandidate>) {
    while b.len() >= 8 {
        let id = [b[0], b[1], b[2], b[3]];
        let size = u32le(b, 4) as usize;
        let end = (8 + size).min(b.len());
        let text = decode_fixed(&b[8..end]);
        let field = match &id {
            b"INAM" => Some("fx_name"),
            b"ICMT" => Some("description"),
            b"IGNR" => Some("category"),
            b"IART" => Some("designer"),
            b"IPRD" => Some("library"),
            b"ICOP" => Some("copyright"),
            b"ICRD" => Some("release_date"),
            b"IKEY" => Some("keywords"),
            b"ISBJ" => Some("description"),
            _ => None,
        };
        if let Some(field) = field {
            push(out, field, Source::Info, &text);
        }
        let next = 8 + size + (size & 1);
        if next >= b.len() {
            break;
        }
        b = &b[next..];
    }
}

// ---- A small tolerant XML tokenizer, enough for iXML and XMP -------------

#[derive(Debug, PartialEq)]
enum Token {
    Open(String),
    Close(String),
    Text(String),
}

fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        let semi = tail.char_indices().take(12).find(|(_, c)| *c == ';').map(|(i, _)| i);
        let replaced = semi.and_then(|semi| {
            let ent = &tail[1..semi];
            let ch = match ent {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ => {
                    let code = if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
                        u32::from_str_radix(hex, 16).ok()
                    } else if let Some(dec) = ent.strip_prefix('#') {
                        dec.parse().ok()
                    } else {
                        None
                    };
                    code.and_then(char::from_u32)
                }
            };
            ch.map(|c| (c, semi))
        });
        match replaced {
            Some((c, semi)) => {
                out.push(c);
                rest = &tail[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn tokenize(input: &str) -> Vec<Token> {
    const MAX_TOKENS: usize = 20_000;
    let mut out = Vec::new();
    let mut rest = input;
    while !rest.is_empty() && out.len() < MAX_TOKENS {
        match rest.find('<') {
            None => {
                out.push(Token::Text(unescape(rest)));
                break;
            }
            Some(lt) => {
                if lt > 0 {
                    out.push(Token::Text(unescape(&rest[..lt])));
                }
                let tail = &rest[lt..];
                if let Some(body) = tail.strip_prefix("<!--") {
                    rest = body.find("-->").map(|e| &body[e + 3..]).unwrap_or("");
                } else if let Some(body) = tail.strip_prefix("<![CDATA[") {
                    match body.find("]]>") {
                        Some(e) => {
                            out.push(Token::Text(body[..e].to_string()));
                            rest = &body[e + 3..];
                        }
                        None => rest = "",
                    }
                } else if tail.starts_with("<?") || tail.starts_with("<!") {
                    rest = tail.find('>').map(|e| &tail[e + 1..]).unwrap_or("");
                } else {
                    let Some(gt) = tail.find('>') else { break };
                    let inner = &tail[1..gt];
                    rest = &tail[gt + 1..];
                    if let Some(name) = inner.strip_prefix('/') {
                        out.push(Token::Close(name.trim().to_string()));
                    } else {
                        let self_closing = inner.ends_with('/');
                        let name: String = inner
                            .trim_end_matches('/')
                            .split(|c: char| c.is_whitespace())
                            .next()
                            .unwrap_or("")
                            .to_string();
                        if name.is_empty() {
                            continue;
                        }
                        out.push(Token::Open(name.clone()));
                        if self_closing {
                            out.push(Token::Close(name));
                        }
                    }
                }
            }
        }
    }
    out
}

fn ixml_user_field(tag: &str) -> Option<String> {
    let known = match tag {
        "CATID" => "cat_id",
        "CATEGORY" => "category",
        "SUBCATEGORY" => "sub_category",
        "FXNAME" => "fx_name",
        "KEYWORDS" => "keywords",
        "DESCRIPTION" => "description",
        "LIBRARY" => "library",
        "DESIGNER" => "designer",
        "MANUFACTURER" => "manufacturer",
        "NOTES" => "notes",
        "CATEGORYFULL" => "category_full",
        "VENDORCATEGORY" => "vendor_category",
        "USERCATEGORY" => "user_category",
        "SOURCE" => "source",
        "RELEASEDATE" => "release_date",
        "SHOW" => "show",
        "LOCATION" => "location",
        "MICROPHONE" => "microphone",
        "MICPERSPECTIVE" => "mic_perspective",
        "RECMEDIUM" => "rec_medium",
        "RECTYPE" => "rec_type",
        "SHORTID" => "short_id",
        "LONGID" => "long_id",
        "URL" => "url",
        // Housekeeping tags that carry no searchable description.
        "EMBEDDER" | "RATING" | "TRACK" | "VOLUME" | "OPENTIER" | "TRACKYEAR" => return None,
        _ => "",
    };
    if !known.is_empty() {
        return Some(known.to_string());
    }
    let custom: String = tag
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(40)
        .collect::<String>()
        .to_ascii_lowercase();
    if custom.is_empty() {
        None
    } else {
        Some(format!("user_{custom}"))
    }
}

fn parse_ixml(text: &str, out: &mut Vec<FieldCandidate>) {
    let mut stack: Vec<String> = Vec::new();
    let mut attr_name: Option<String> = None;
    let mut attr_value: Option<String> = None;
    let mut custom = 0usize;
    for token in tokenize(text) {
        match token {
            Token::Open(name) => {
                let name = name.to_ascii_uppercase();
                if name == "ATTR" {
                    attr_name = None;
                    attr_value = None;
                }
                stack.push(name);
            }
            Token::Close(name) => {
                let name = name.to_ascii_uppercase();
                if name == "ATTR" {
                    if let (Some(n), Some(v)) = (attr_name.take(), attr_value.take()) {
                        let field = match n.as_str() {
                            "MediaComment" => Some("description"),
                            "SmfSongName" => Some("fx_name"),
                            "MusicalInstrument" => Some("keywords"),
                            "MusicalCategory" => Some("sub_category"),
                            "MediaCategoryPost" => Some("category"),
                            "MediaLibrary" => Some("library"),
                            "MediaLibraryManufacturerName" => Some("manufacturer"),
                            "AudioSoundEditor" => Some("designer"),
                            _ => None,
                        };
                        if let Some(field) = field {
                            push(out, field, Source::IxmlSteinberg, &v);
                        }
                    }
                }
                // Tolerate unbalanced documents: pop back to the matching tag.
                if let Some(at) = stack.iter().rposition(|s| *s == name) {
                    stack.truncate(at);
                }
            }
            Token::Text(t) => {
                if t.trim().is_empty() {
                    continue;
                }
                let depth = stack.len();
                if depth >= 2 && stack[depth - 2] == "USER" {
                    if let Some(field) = ixml_user_field(&stack[depth - 1]) {
                        if field.starts_with("user_") {
                            custom += 1;
                            if custom > MAX_CUSTOM_FIELDS {
                                continue;
                            }
                        }
                        push(out, &field, Source::IxmlUser, &t);
                    }
                } else if depth >= 2 && stack[depth - 2] == "ATTR" {
                    match stack[depth - 1].as_str() {
                        "NAME" => attr_name = Some(t.trim().to_string()),
                        "VALUE" => attr_value = Some(t),
                        _ => {}
                    }
                } else if depth == 2 && stack[0] == "BWFXML" && stack[1] == "NOTE" {
                    push(out, "notes", Source::IxmlUser, &t);
                }
            }
        }
    }
}

fn parse_xmp(text: &str, out: &mut Vec<FieldCandidate>) {
    let mut stack: Vec<String> = Vec::new();
    for token in tokenize(text) {
        match token {
            Token::Open(name) => stack.push(name),
            Token::Close(name) => {
                if let Some(at) = stack.iter().rposition(|s| *s == name) {
                    stack.truncate(at);
                }
            }
            Token::Text(t) => {
                if t.trim().is_empty() {
                    continue;
                }
                // The property is the nearest ancestor outside the rdf containers.
                let Some(prop) = stack.iter().rev().find(|s| !s.starts_with("rdf:")) else { continue };
                let field = match prop.as_str() {
                    "dc:description" => "description",
                    "dc:title" => "fx_name",
                    "dc:subject" => "keywords",
                    "dc:creator" | "xmpDM:artist" => "designer",
                    "xmpDM:genre" => "category_full",
                    "xmpDM:album" => "library",
                    "xmpDM:comment" | "xmpDM:logComment" => "notes",
                    _ => continue,
                };
                push(out, field, Source::Xmp, &t);
            }
        }
    }
}

/// UCS-style hints from a file name: `CatID_Vendor - FX Name.wav` or
/// `CatID_FXName_Creator_Source.wav`.
pub fn filename_hints(filename: &str) -> Vec<FieldCandidate> {
    let mut out = Vec::new();
    let stem = match filename.rfind('.') {
        Some(dot) if dot > 0 => &filename[..dot],
        _ => filename,
    };
    let Some((head, rest)) = stem.split_once('_') else {
        return out;
    };
    // A CatID is an upper-case category code followed by a capitalised
    // sub-category code, such as WATRTurb or AMBUndwtr.
    let upper = head.chars().take_while(|c| c.is_ascii_uppercase()).count();
    let looks_like_cat_id = head.len() >= 5
        && head.len() <= 12
        && head.chars().all(|c| c.is_ascii_alphanumeric())
        && (3..=6).contains(&upper)
        && head[upper - 1..].chars().skip(1).any(|c| c.is_ascii_lowercase());
    if !looks_like_cat_id {
        return out;
    }
    push(&mut out, "cat_id", Source::Filename, head);
    if let Some((vendor, name)) = rest.split_once(" - ") {
        push(&mut out, "vendor_category", Source::Filename, vendor);
        push(&mut out, "fx_name", Source::Filename, name);
    } else {
        let name = rest.split('_').next().unwrap_or(rest);
        push(&mut out, "fx_name", Source::Filename, name);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizer_handles_entities_comments_and_cdata() {
        let t = tokenize("<a x=\"1\"><!-- c --><b>R&amp;D &#65;&#x42;</b><c/><![CDATA[<raw>]]></a>");
        assert_eq!(
            t,
            vec![
                Token::Open("a".into()),
                Token::Open("b".into()),
                Token::Text("R&D AB".into()),
                Token::Close("b".into()),
                Token::Open("c".into()),
                Token::Close("c".into()),
                Token::Text("<raw>".into()),
                Token::Close("a".into()),
            ]
        );
    }

    #[test]
    fn filename_hints_follow_ucs_shape() {
        let h = filename_hints("WATRTurb_Example - Basin Swirl.wav");
        let get = |f: &str| h.iter().find(|c| c.field == f).map(|c| c.value.as_str());
        assert_eq!(get("cat_id"), Some("WATRTurb"));
        assert_eq!(get("fx_name"), Some("Basin Swirl"));
        assert_eq!(get("vendor_category"), Some("Example"));
        assert!(filename_hints("holiday_recording_final.wav").is_empty());
        assert!(filename_hints("no-underscore.wav").is_empty());
    }

    #[test]
    fn xmp_properties_map_to_fields() {
        let xmp = r#"<x:xmpmeta><rdf:RDF><rdf:Description>
            <dc:description><rdf:Alt><rdf:li xml:lang="x-default">soft spray</rdf:li></rdf:Alt></dc:description>
            <xmpDM:genre>WATER-SPRAY</xmpDM:genre></rdf:Description></rdf:RDF></x:xmpmeta>"#;
        let mut out = Vec::new();
        parse_xmp(xmp, &mut out);
        assert!(out.contains(&FieldCandidate { field: "description".into(), source: Source::Xmp, value: "soft spray".into() }));
        assert!(out.contains(&FieldCandidate { field: "category_full".into(), source: Source::Xmp, value: "WATER-SPRAY".into() }));
    }
}
