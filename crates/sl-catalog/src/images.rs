//! Waveform and spectrogram images for a region, generated on demand into
//! the size-limited image cache under the data root. Images never leave this
//! machine; callers hand out the local path.

use crate::{Catalog, CatalogError, RegionRecord, Result};
use serde::Serialize;
use sl_core::cache::SizeLimitedCache;
use sl_core::{Config, StoreState};
use sl_dsp::{decode_region, spectrogram_png, waveform_png, ImageMeta, ImageOptions};
use std::path::PathBuf;

/// Bump when rendering changes, so cached images are not reused.
const RENDER_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageKind {
    Waveform,
    Spectrogram,
}

impl ImageKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            ImageKind::Waveform => "waveform",
            ImageKind::Spectrogram => "spectrogram",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RegionImage {
    /// Local file under the data root.
    pub path: PathBuf,
    pub meta: ImageMeta,
    pub cached: bool,
}

fn meta_for(region: &RegionRecord, kind: ImageKind, opts: &ImageOptions, width: u32, height: u32) -> ImageMeta {
    let frames = region.end_frame - region.start_frame;
    let nyquist = region.sample_rate as f32 / 2.0;
    let spectro = kind == ImageKind::Spectrogram;
    ImageMeta {
        kind: kind.as_str().to_string(),
        width,
        height,
        sample_rate: region.sample_rate,
        start_frame: region.start_frame,
        end_frame: region.end_frame,
        frames_per_px: frames as f64 / width as f64,
        f_min_hz: if spectro { opts.f_min_hz.clamp(1.0, nyquist.min(20_000.0) / 2.0) } else { 0.0 },
        f_max_hz: if spectro { nyquist.min(20_000.0) } else { 0.0 },
        db_floor: opts.db_floor,
        db_ceil: opts.db_ceil,
    }
}

/// Render, or fetch from the cache, an image of one region. The image's time
/// axis starts at the region's start frame, like its numeric grid.
pub fn region_image(
    catalog: &Catalog,
    config: &Config,
    region: &RegionRecord,
    kind: ImageKind,
    opts: &ImageOptions,
) -> Result<RegionImage> {
    if config.data_root_state() == StoreState::VolumeAbsent {
        return Err(CatalogError::Unavailable("the data volume is not mounted".into()));
    }
    let cache = SizeLimitedCache::new(config.image_cache_dir(), config.image_cache_bytes());
    let width = opts.width.clamp(1, sl_dsp::spectrogram::MAX_IMAGE_WIDTH);
    let height = opts.height.clamp(8, sl_dsp::spectrogram::MAX_IMAGE_HEIGHT);
    let key = format!(
        "{}-{}-{}x{}-{}-{}-{}-v{}",
        region.key.replace(':', "_"),
        kind.as_str(),
        width,
        height,
        opts.db_floor as i32,
        opts.db_ceil as i32,
        opts.f_min_hz as i32,
        RENDER_VERSION
    );
    if let Some(path) = cache.get(&key, "png") {
        let mut meta = meta_for(region, kind, opts, width, height);
        if kind == ImageKind::Waveform {
            // The waveform height is a whole number of lanes per channel.
            let lane = (height as usize / region.channels.max(1) as usize).max(2);
            meta.height = (lane * region.channels.max(1) as usize) as u32;
        }
        return Ok(RegionImage { path, meta, cached: true });
    }
    let file = catalog
        .file(region.file_id)?
        .ok_or_else(|| CatalogError::Other(format!("region {} has no file", region.id)))?;
    let path = catalog
        .resolve_path(config, &file)
        .ok_or_else(|| CatalogError::Unavailable("the region's file is not on disk".into()))?;
    let audio = decode_region(&path, region.start_frame, region.end_frame)
        .map_err(|e| CatalogError::Other(format!("decode: {e}")))?;
    let render = match kind {
        ImageKind::Waveform => waveform_png,
        ImageKind::Spectrogram => spectrogram_png,
    };
    let (png, meta) = render(&audio.samples, audio.channels, audio.sample_rate, region.start_frame, opts)
        .map_err(|e| CatalogError::Other(e.to_string()))?;
    let path = cache.put(&key, "png", &png)?;
    Ok(RegionImage { path, meta, cached: false })
}
