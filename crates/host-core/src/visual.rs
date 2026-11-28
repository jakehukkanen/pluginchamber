use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::HostError;
use crate::types::Region;

#[derive(Debug, Clone)]
pub struct ImageBuffer {
    pub width: u32,
    pub height: u32,
    /// Packed RGBA8888 pixels (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PixelDiffResult {
    pub width: u32,
    pub height: u32,
    pub changed_pixels: usize,
    pub total_pixels: usize,
    pub changed_ratio: f64,
    pub mean_abs_diff: f64,
    pub max_channel_diff: u8,
    pub changed_bbox: Option<Region>,
}

impl ImageBuffer {
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self, HostError> {
        let expected = (width as usize)
            .saturating_mul(height as usize)
            .saturating_mul(4);
        if rgba.len() != expected {
            return Err(HostError::GuiError(format!(
                "invalid RGBA buffer length: got {}, expected {} ({width}x{height}x4)",
                rgba.len(),
                expected
            )));
        }
        Ok(Self {
            width,
            height,
            rgba,
        })
    }

    pub fn crop(&self, region: Region) -> Result<Self, HostError> {
        if region.width == 0 || region.height == 0 {
            return Err(HostError::InvalidArgument(
                "crop region must have non-zero width and height".into(),
            ));
        }
        let end_x = region.x.saturating_add(region.width);
        let end_y = region.y.saturating_add(region.height);
        if end_x > self.width || end_y > self.height {
            return Err(HostError::InvalidArgument(format!(
                "crop region ({}, {}, {}x{}) out of bounds for {}x{}",
                region.x, region.y, region.width, region.height, self.width, self.height
            )));
        }

        let mut out = Vec::with_capacity((region.width * region.height * 4) as usize);
        let row_stride = (self.width * 4) as usize;
        let crop_stride = (region.width * 4) as usize;
        for row in region.y..end_y {
            let start = (row as usize) * row_stride + (region.x as usize) * 4;
            out.extend_from_slice(&self.rgba[start..start + crop_stride]);
        }

        Ok(Self {
            width: region.width,
            height: region.height,
            rgba: out,
        })
    }

    /// Returns `true` if every pixel in the image has the exact same RGB value
    /// (for example solid black or uninitialized solid color).
    pub fn is_uniform_color(&self) -> bool {
        if self.rgba.len() < 4 {
            return true;
        }
        let first = &self.rgba[0..3];
        self.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| &px[0..3] == first)
    }

    pub fn to_png_bytes(&self) -> Result<Vec<u8>, HostError> {
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(Cursor::new(&mut out), self.width, self.height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder
                .write_header()
                .map_err(|e| HostError::GuiError(format!("PNG header error: {e}")))?;
            writer
                .write_image_data(&self.rgba)
                .map_err(|e| HostError::GuiError(format!("PNG encode error: {e}")))?;
        }
        Ok(out)
    }

    pub fn save_png(&self, path: &Path) -> Result<(), HostError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let bytes = self.to_png_bytes()?;
        std::fs::write(path, bytes)?;
        Ok(())
    }
}

/// Compare two screenshots (optionally restricted to `region`) and return
/// pixel difference metrics. A pixel counts as changed when any RGB channel
/// differs by strictly more than `channel_threshold` (default 0).
pub fn pixel_diff(
    before: &ImageBuffer,
    after: &ImageBuffer,
    region: Option<Region>,
    channel_threshold: u8,
) -> Result<PixelDiffResult, HostError> {
    let (a, b) = match region {
        Some(r) => (before.crop(r)?, after.crop(r)?),
        None => {
            if before.width != after.width || before.height != after.height {
                return Err(HostError::InvalidArgument(format!(
                    "screenshot size mismatch: {}x{} vs {}x{}",
                    before.width, before.height, after.width, after.height
                )));
            }
            (before.clone(), after.clone())
        }
    };

    let width = a.width;
    let height = a.height;
    let total_pixels = (width as usize) * (height as usize);

    let mut changed_pixels = 0usize;
    let mut sum_abs_diff = 0u64;
    let mut max_channel_diff = 0u8;
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    for y in 0..height {
        for x in 0..width {
            let idx = ((y * width + x) * 4) as usize;
            let dr = a.rgba[idx].abs_diff(b.rgba[idx]);
            let dg = a.rgba[idx + 1].abs_diff(b.rgba[idx + 1]);
            let db = a.rgba[idx + 2].abs_diff(b.rgba[idx + 2]);
            let px_max = dr.max(dg).max(db);
            if px_max > max_channel_diff {
                max_channel_diff = px_max;
            }
            sum_abs_diff += dr as u64 + dg as u64 + db as u64;
            if px_max > channel_threshold {
                changed_pixels += 1;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }

    let changed_ratio = if total_pixels > 0 {
        changed_pixels as f64 / total_pixels as f64
    } else {
        0.0
    };
    let mean_abs_diff = if total_pixels > 0 {
        sum_abs_diff as f64 / (total_pixels as f64 * 3.0)
    } else {
        0.0
    };
    let changed_bbox = if changed_pixels > 0 {
        let offset_x = region.map(|r| r.x).unwrap_or(0);
        let offset_y = region.map(|r| r.y).unwrap_or(0);
        Some(Region {
            x: offset_x + min_x,
            y: offset_y + min_y,
            width: max_x - min_x + 1,
            height: max_y - min_y + 1,
        })
    } else {
        None
    };

    Ok(PixelDiffResult {
        width,
        height,
        changed_pixels,
        total_pixels,
        changed_ratio,
        mean_abs_diff,
        max_channel_diff,
        changed_bbox,
    })
}

#[derive(Default)]
pub struct ScreenshotStore {
    next_id: u64,
    images: HashMap<String, ImageBuffer>,
}

impl ScreenshotStore {
    pub fn insert(&mut self, custom_id: Option<String>, image: ImageBuffer) -> String {
        let id = custom_id.unwrap_or_else(|| {
            self.next_id += 1;
            format!("shot_{}", self.next_id)
        });
        self.images.insert(id.clone(), image);
        id
    }

    pub fn get(&self, id: &str) -> Result<&ImageBuffer, HostError> {
        self.images
            .get(id)
            .ok_or_else(|| HostError::ScreenshotNotFound(id.to_string()))
    }
}
