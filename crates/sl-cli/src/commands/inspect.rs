//! `sound-library inspect <region_key>`: bounded numeric acoustic evidence
//! (< 16 KiB JSON) with optional on-demand local waveform, spectrogram and
//! playable WAV excerpt references (R10, R11).

use crate::context::{merge_timings, query_error_envelope, Context};
use sl_core::{Envelope, Timings};
use sl_query::{inspect_region_at, InspectOptions, MAX_INSPECT_JSON_BYTES};

#[derive(clap::Args, Debug)]
pub struct Args {
    /// Catalog region key to inspect.
    #[arg(value_name = "REGION_KEY")]
    pub region_key: String,

    /// Generate (or reuse cached) time-aligned waveform PNG.
    #[arg(long)]
    pub waveform: bool,

    /// Generate (or reuse cached) time-aligned log-frequency spectrogram PNG.
    #[arg(long)]
    pub spectrogram: bool,

    /// Generate (or reuse cached) playable WAV excerpt in the preview cache.
    #[arg(long)]
    pub excerpt: bool,

    /// Decode the region and compute 100 ms sliding-window bed stationarity metrics.
    #[arg(long)]
    pub stationarity: bool,

    /// Maximum number of time bins in band_grid (1..=48).
    #[arg(long, default_value_t = 32, value_name = "N")]
    pub max_grid_bins: usize,
}

pub fn run(ctx: &Context, args: &Args) -> Envelope {
    let mut timings = Timings::new();
    let config = match ctx.config("inspect", &timings) {
        Ok(c) => c,
        Err(env) => return *env,
    };
    if let Err(env) = ctx.ensure_catalog_ready("inspect", &config, &timings) {
        return *env;
    }

    let opts = InspectOptions {
        max_grid_bins: args.max_grid_bins,
        waveform: args.waveform,
        spectrogram: args.spectrogram,
        excerpt: args.excerpt,
        ..InspectOptions::default()
    };

    match inspect_region_at(&config, &args.region_key, &opts) {
        Ok(insp) => {
            merge_timings(&mut timings, &insp.timings_ms);
            let mut env = Envelope::new("inspect");
            env.degraded.extend(insp.degraded.clone());

            let mut v = serde_json::to_value(&insp).unwrap_or_default();
            if let Some(obj) = v.as_object_mut() {
                // Already hoisted onto the outer KTD6 envelope.
                obj.remove("timings_ms");
                obj.remove("degraded");
                if args.stationarity {
                    let audio_path = config
                        .library(&insp.library)
                        .map(|lib| lib.root.join(&insp.rel_path));
                    match audio_path {
                        Some(path) if path.is_file() => {
                            match timings.stage("stationarity", || {
                                sl_dsp::decode_region(&path, insp.start_frame, insp.end_frame)
                            }) {
                                Ok(audio) => {
                                    let st = sl_dsp::measure_bed_stationarity(
                                        &audio.samples,
                                        audio.channels,
                                        audio.sample_rate,
                                    );
                                    if let Ok(sv) = serde_json::to_value(&st) {
                                        obj.insert("stationarity".into(), sv);
                                    }
                                }
                                Err(e) => {
                                    env.degrade(
                                        "stationarity",
                                        "decode_failed",
                                        Some(e.to_string()),
                                    );
                                }
                            }
                        }
                        _ => {
                            env.degrade(
                                "stationarity",
                                "source_unavailable",
                                Some("source audio file is not available on disk".into()),
                            );
                        }
                    }
                }
            }
            env.results.push(v);

            if !args.excerpt {
                env.suggest(
                    format!("sound-library excerpt {}", args.region_key),
                    "cut a playable WAV excerpt",
                );
            }
            env.suggest(
                format!("sound-library similar --region {}", args.region_key),
                "find acoustically and semantically similar regions",
            );
            env.set_timings(&timings);

            // Safety net: keep the complete printed envelope under 16 KiB.
            if env.to_json(false).len() >= MAX_INSPECT_JSON_BYTES {
                if let Some(obj) = env.results.first_mut().and_then(|v| v.as_object_mut()) {
                    obj.remove("band_grid");
                }
            }
            env
        }
        Err(e) => query_error_envelope("inspect", e, &timings),
    }
}
