//! Image operations in physical screen coordinates.
use anyhow::{bail, Result};
use fastshot_capture_core::{Frame, Rect};
use image::{imageops::FilterType, DynamicImage, ImageFormat, RgbaImage};
use serde::Serialize;
use std::io::Cursor;

#[derive(Debug, Serialize)]
pub struct Geometry {
    pub frame_id: u64,
    pub origin_x: i32,
    pub origin_y: i32,
    pub captured_width: u32,
    pub captured_height: u32,
    pub image_width: u32,
    pub image_height: u32,
    pub scale_x: f64,
    pub scale_y: f64,
    pub display_id: usize,
    pub content_changed_at: u64,
    pub confirmed_current_at: u64,
}

pub fn crop(frame: &Frame, region: Option<Rect>) -> Result<(RgbaImage, Rect)> {
    let rect = region.unwrap_or(frame.rect);
    if rect.width == 0 || rect.height == 0 || frame.rect.intersection(rect) != Some(rect) {
        bail!("Region must be nonempty and contained in the display");
    }
    if frame.rgba.len() as u64 != u64::from(frame.rect.width) * u64::from(frame.rect.height) * 4 {
        bail!("Invalid frame buffer");
    }
    let x = (i64::from(rect.x) - i64::from(frame.rect.x)) as u32;
    let y = (i64::from(rect.y) - i64::from(frame.rect.y)) as u32;
    let mut pixels = Vec::with_capacity(rect.width as usize * rect.height as usize * 4);
    for row in y..y + rect.height {
        let start = (row as usize * frame.rect.width as usize + x as usize) * 4;
        pixels.extend_from_slice(&frame.rgba[start..start + rect.width as usize * 4]);
    }
    Ok((
        RgbaImage::from_raw(rect.width, rect.height, pixels)
            .ok_or_else(|| anyhow::anyhow!("Invalid crop"))?,
        rect,
    ))
}

pub fn encode(
    frame: &Frame,
    region: Option<Rect>,
    display_id: usize,
    long_edge: u32,
    tokens: u32,
    format: &str,
) -> Result<(Vec<u8>, Geometry, &'static str)> {
    if long_edge == 0 || tokens == 0 {
        bail!("Image limits must be positive");
    }
    let (img, rect) = crop(frame, region)?;
    let mut scale = (long_edge as f64 / rect.width.max(rect.height) as f64).min(1.0);
    let dimensions = |s: f64| {
        (
            ((rect.width as f64 * s).floor() as u32).max(1),
            ((rect.height as f64 * s).floor() as u32).max(1),
        )
    };
    let (mut w, mut h) = dimensions(scale);
    // Count actual 28-pixel patches, including partial edge patches.
    if w.div_ceil(28) as u64 * h.div_ceil(28) as u64 > u64::from(tokens) {
        let mut low = 0.0;
        let mut high = scale;
        for _ in 0..40 {
            scale = (low + high) / 2.0;
            let (a, b) = dimensions(scale);
            if a.div_ceil(28) as u64 * b.div_ceil(28) as u64 <= u64::from(tokens) {
                low = scale;
            } else {
                high = scale;
            }
        }
        (w, h) = dimensions(low);
    }
    let img = if (w, h) == (rect.width, rect.height) {
        img
    } else {
        image::imageops::resize(&img, w, h, FilterType::Triangle)
    };
    let (fmt, mime) = match format {
        "png" => (ImageFormat::Png, "image/png"),
        "jpeg" | "jpg" => (ImageFormat::Jpeg, "image/jpeg"),
        _ => bail!("Supported formats are png and jpeg"),
    };
    let mut output = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(img).write_to(&mut output, fmt)?;
    let geometry = Geometry {
        frame_id: frame.frame_id,
        origin_x: rect.x,
        origin_y: rect.y,
        captured_width: rect.width,
        captured_height: rect.height,
        image_width: w,
        image_height: h,
        scale_x: rect.width as f64 / w as f64,
        scale_y: rect.height as f64 / h as f64,
        display_id,
        content_changed_at: frame.content_changed_at,
        confirmed_current_at: frame.confirmed_current_at,
    };
    Ok((output.into_inner(), geometry, mime))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crop_and_scale() {
        let frame = Frame {
            rect: Rect {
                x: -2,
                y: 1,
                width: 4,
                height: 2,
            },
            rgba: vec![255; 32].into(),
            frame_id: 1,
            content_changed_at: 0,
            confirmed_current_at: 0,
        };
        let (_, g, _) = encode(
            &frame,
            Some(Rect {
                x: -1,
                y: 1,
                width: 2,
                height: 2,
            }),
            1,
            1,
            1,
            "png",
        )
        .unwrap();
        assert_eq!((g.origin_x, g.image_width, g.scale_x), (-1, 1, 2.0));
        assert!(crop(
            &frame,
            Some(Rect {
                x: 5,
                y: 0,
                width: 1,
                height: 1
            })
        )
        .is_err());
    }
}
