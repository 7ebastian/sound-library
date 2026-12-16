//! `sound-library excerpt <region_key>`: cut a playable WAV excerpt from a
//! catalogued region (with optional frame overrides, padding and resampling)
//! into `<data_root>/previews/` or `--out`.

use crate::context::Context;
use serde_json::json;
use sl_core::cache::SizeLimitedCache;
use sl_core::{exit, Config, Envelope, StoreState, Timings};
use sl_dsp::wav::{wav_bytes, WavSpec};
use sl_dsp::{decode_region, resample_interleaved};
use sl_query::{with_settled_catalog, QueryError};
use std::path::{Path, PathBuf};

const EXCERPT_CACHE_MIN_BYTES: u64 = 256 * 1024 * 1024;

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Catalog region key.
    #[arg(value_name = "REGION_KEY")]
    pub region_key: String,

    /// Override start position in source sample frames.
    #[arg(long, value_name = "FRAME")]
    pub start_frame: Option<u64>,

    /// Override end position in source sample frames.
    #[arg(long, value_name = "FRAME")]
    pub end_frame: Option<u64>,

    /// Pad both ends of the excerpt by this many milliseconds (clamped to file bounds).
    #[arg(long, value_name = "MS")]
    pub pad_ms: Option<f64>,

    /// Destination WAV file path (defaults to `<data_root>/previews/`).
    #[arg(long, value_name = "PATH")]
    pub out: Option<PathBuf>,

    /// Output sample rate in Hz (e.g. 48000). Defaults to the source sample rate.
    #[arg(long, value_name = "HZ")]
    pub rate: Option<u32>,
}

pub fn run(ctx: &Context, args: &Args) -> Envelope {
    let mut timings = Timings::new();
    let config = match ctx.config("excerpt", &timings) {
        Ok(c) => c,
        Err(env) => return *env,
    };

    if let Some(pad_ms) = args.pad_ms {
        if !pad_ms.is_finite() || pad_ms < 0.0 {
            let mut env = Envelope::failure(
                "excerpt",
                "invalid_request",
                "--pad-ms must be a finite non-negative number",
                exit::USAGE,
            );
            env.set_timings(&timings);
            return env;
        }
    }
    if let Some(rate) = args.rate {
        if !(8_000..=384_000).contains(&rate) {
            let mut env = Envelope::failure(
                "excerpt",
                "invalid_request",
                "--rate must be between 8000 and 384000 Hz",
                exit::USAGE,
            );
            env.set_timings(&timings);
            return env;
        }
    }
    if let Some(out) = &args.out {
        if path_inside_any_library(out, &config) {
            let mut env = Envelope::failure(
                "excerpt",
                "invalid_request",
                "--out must not write inside a configured library root",
                exit::USAGE,
            );
            env.set_timings(&timings);
            return env;
        }
    }
    if let Err(env) = ctx.ensure_catalog_ready("excerpt", &config, &timings) {
        return *env;
    }

    let lookup = timings.stage("catalog_lookup", || {
        with_settled_catalog(&config.catalog_path(), |catalog| {
            let region = catalog
                .region_by_key(&args.region_key)?
                .ok_or_else(|| {
                    QueryError::NotFound(format!("no catalog region with key '{}'", args.region_key))
                })?;
            let file = catalog.file(region.file_id)?.ok_or_else(|| {
                QueryError::NotFound(format!("region '{}' has no file record", args.region_key))
            })?;
            let src_path = catalog.resolve_path(&config, &file);
            Ok((region, file, src_path))
        })
    });

    let (region, file, src_path) = match lookup {
        Ok(v) => v,
        Err(QueryError::NotFound(msg)) => {
            let mut env = Envelope::failure("excerpt", "not_found", msg, exit::ERROR);
            env.set_timings(&timings);
            return env;
        }
        Err(e) => {
            let mut env = Envelope::failure("excerpt", "catalog_failed", e.to_string(), exit::ERROR);
            env.set_timings(&timings);
            return env;
        }
    };

    let Some(src_path) = src_path.filter(|p| p.is_file()) else {
        let mut env = Envelope::failure(
            "excerpt",
            "source_unavailable",
            "the region's source audio file is not on disk (library may be offline)",
            exit::UNAVAILABLE,
        );
        env.degrade(format!("library:{}", file.library_id), "offline", None);
        env.set_timings(&timings);
        return env;
    };

    let mut start = args.start_frame.unwrap_or(region.start_frame);
    let mut end = args.end_frame.unwrap_or(region.end_frame);
    let file_frames = file.frames.unwrap_or(region.end_frame.max(end));
    if let Some(pad_ms) = args.pad_ms {
        let pad_frames = ((pad_ms / 1000.0) * region.sample_rate as f64).round() as u64;
        start = start.saturating_sub(pad_frames);
        end = end.saturating_add(pad_frames).min(file_frames);
    }
    if start >= end {
        let mut env = Envelope::failure(
            "excerpt",
            "invalid_range",
            format!("start frame {start} must be below end frame {end}"),
            exit::USAGE,
        );
        env.set_timings(&timings);
        return env;
    }

    let decoded = match timings.stage("decode", || decode_region(&src_path, start, end)) {
        Ok(audio) => audio,
        Err(e) => {
            let mut env = Envelope::failure("excerpt", "decode_failed", e.to_string(), exit::ERROR);
            env.set_timings(&timings);
            return env;
        }
    };

    let channels = decoded.channels as u16;
    let (out_samples, out_rate) = match args.rate {
        Some(target) if target != decoded.sample_rate => {
            let resampled = timings.stage("resample", || {
                resample_interleaved(&decoded.samples, decoded.channels, decoded.sample_rate, target)
            });
            (resampled, target)
        }
        _ => (decoded.samples, decoded.sample_rate),
    };
    let out_frames = (out_samples.len() / channels.max(1) as usize) as u64;
    let duration_s = ((out_frames as f64 / out_rate.max(1) as f64) * 1000.0).round() / 1000.0;

    let (bytes, digest) = timings.stage("encode", || {
        let spec = WavSpec::pcm24(out_rate, channels);
        let bytes = wav_bytes(spec, &out_samples, &[]);
        let digest = blake3::hash(&bytes).to_hex().to_string();
        (bytes, digest)
    });

    let written_path = timings.stage("write", || -> Result<PathBuf, (String, i32)> {
        if let Some(out) = &args.out {
            write_atomic(out, &bytes).map_err(|e| (format!("could not write excerpt: {e}"), exit::ERROR))?;
            Ok(out.clone())
        } else {
            if config.data_root_state() == StoreState::VolumeAbsent {
                return Err(("the data volume is not mounted".into(), exit::UNAVAILABLE));
            }
            let cache = SizeLimitedCache::new(
                config.store_dir("previews"),
                config.image_cache_bytes().max(EXCERPT_CACHE_MIN_BYTES),
            );
            let key = format!(
                "excerpt-{}-{}-{}-{}hz",
                region.key.replace(':', "_"),
                start,
                end,
                out_rate
            );
            cache
                .put(&key, "wav", &bytes)
                .map_err(|e| (format!("could not cache excerpt: {e}"), exit::ERROR))
        }
    });

    let out_path = match written_path {
        Ok(p) => p,
        Err((msg, code)) => {
            let mut env = Envelope::failure("excerpt", "write_failed", msg, code);
            env.set_timings(&timings);
            return env;
        }
    };

    let mut env = Envelope::new("excerpt");
    if region.stale {
        env.degrade(
            "region",
            "stale",
            Some("the source file changed after this region was analysed".into()),
        );
    }
    env.push_result(&json!({
        "region_key": region.key,
        "library": file.library_id,
        "rel_path": file.rel_path,
        "source_content_hash": region.content_hash,
        "source_start_frame": start,
        "source_end_frame": end,
        "source_sample_rate": decoded.sample_rate,
        "path": out_path,
        "sample_rate": out_rate,
        "channels": channels,
        "frames": out_frames,
        "duration_s": duration_s,
        "bytes": bytes.len(),
        "blake3": digest,
    }));
    env.set_timings(&timings);
    env
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "excerpt.wav".into());
    let tmp = path.with_file_name(format!(".{name}.tmp-{}", std::process::id()));
    let res = std::fs::write(&tmp, bytes).and_then(|_| std::fs::rename(&tmp, path));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn path_inside_any_library(path: &Path, config: &Config) -> bool {
    config.library_containing(path).is_some()
}
