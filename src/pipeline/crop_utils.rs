//! Face cropping operations.
//!
//! Extracts and resizes face regions from images using bounding box data.

use crate::error::{Error, Result};
use crate::immich_api::FaceData;
use crate::pipeline::{BoundingBox, Point};
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, RgbImage};
use std::borrow::Cow;

/// Per-edge padding fractions (0.0-1.0) relative to crop size.
#[derive(Debug, Clone, Copy)]
pub struct PaddingEdges {
    pub top: f32,
    pub bottom: f32,
    pub left: f32,
    pub right: f32,
}

impl PaddingEdges {
    /// Total fraction of crop area that is padding.
    pub fn total_fraction(&self) -> f32 {
        // Area = 1 - (1-left-right)*(1-top-bottom)
        let inner_w = (1.0 - self.left - self.right).max(0.0);
        let inner_h = (1.0 - self.top - self.bottom).max(0.0);
        1.0 - inner_w * inner_h
    }
}

/// Square crop region in original image pixels. May extend outside the image.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CropRegion {
    pub x: i32,
    pub y: i32,
    pub size: u32,
}

impl CropRegion {
    /// Map a point from the resized crop back to the original image.
    ///
    /// Integer coordinates are pixel centers, hence the half pixel offsets.
    pub fn to_source(&self, point: Point, resized_size: u32) -> Point {
        let scale = self.size as f32 / resized_size as f32;
        Point::new(
            (point.x + 0.5) * scale - 0.5 + self.x as f32,
            (point.y + 0.5) * scale - 0.5 + self.y as f32,
        )
    }
}

/// Result of cropping a face from an image.
pub struct CropResult {
    /// Position and size of the crop in the original image.
    pub region: CropRegion,
    /// The cropped image resized to output size.
    pub resized: DynamicImage,
    /// The face bounding box in crop coordinates.
    pub face_rect: BoundingBox,
    /// Fraction of the crop area that falls outside the original image (0.0-1.0).
    pub padding_fraction: f32,
    /// Per-edge padding fractions.
    pub padding_edges: PaddingEdges,
}

/// Crop and resize the face from an image using bounding box.
/// Returns CropResult containing cropped images and face rectangle in crop coordinates.
///
/// This is a simplified version that just uses the bounding box.
/// A full implementation would use facial landmarks for alignment.
pub fn crop_face_with_intermediate(
    img: &DynamicImage,
    face_data: &FaceData,
    output_size: u32,
    eye_distance: f32,
) -> Result<CropResult> {
    let (img_width, img_height) = img.dimensions();

    // Scale bounding box from metadata dimensions to actual image dimensions.
    // Immich stores bounding box as pixel coordinates relative to image_width/image_height,
    // but the loaded image may have different dimensions (e.g., if downloaded at different resolution).
    let scale_x = img_width as f32 / face_data.image_width as f32;
    let scale_y = img_height as f32 / face_data.image_height as f32;

    let x1 = (face_data.bounding_box_x1 * scale_x) as u32;
    let y1 = (face_data.bounding_box_y1 * scale_y) as u32;
    let x2 = (face_data.bounding_box_x2 * scale_x) as u32;
    let y2 = (face_data.bounding_box_y2 * scale_y) as u32;

    let face_width = x2.saturating_sub(x1);
    let face_height = y2.saturating_sub(y1);

    if face_width == 0 || face_height == 0 {
        return Err(Error::ImageProcessing(
            "Invalid face bounding box".to_string(),
        ));
    }

    // Derive crop size from eye_distance so the initial crop captures
    // the right amount of context for the alignment step.
    const IPD_RATIO: f32 = 0.37;
    const SAFETY_MARGIN: f32 = 1.30;

    let face_size = face_width.max(face_height) as f32;
    let estimated_ipd = IPD_RATIO * face_width as f32;
    let ideal_crop = (estimated_ipd / eye_distance) * SAFETY_MARGIN;
    let crop_size = ideal_crop.max(face_size * 1.5).max(10.0).round() as u32;

    // Calculate center of face
    let center_x = (x1 + x2) / 2;
    let center_y = (y1 + y2) / 2;

    // Ideal crop region centered on the face (may extend outside image bounds)
    let ideal_x1 = center_x as i32 - crop_size as i32 / 2;
    let ideal_y1 = center_y as i32 - crop_size as i32 / 2;

    // Calculate what fraction of the crop area falls outside the image bounds.
    let overlap_x1 = (ideal_x1).max(0) as u64;
    let overlap_y1 = (ideal_y1).max(0) as u64;
    let overlap_x2 = ((ideal_x1 + crop_size as i32) as u64).min(img_width as u64);
    let overlap_y2 = ((ideal_y1 + crop_size as i32) as u64).min(img_height as u64);
    let overlap_area =
        overlap_x2.saturating_sub(overlap_x1) * overlap_y2.saturating_sub(overlap_y1);
    let total_area = crop_size as u64 * crop_size as u64;
    let padding_fraction = 1.0 - (overlap_area as f32 / total_area as f32);

    // Per-edge padding as fraction of crop size
    let cs = crop_size as f32;
    let padding_edges = PaddingEdges {
        left: (-ideal_x1).max(0) as f32 / cs,
        top: (-ideal_y1).max(0) as f32 / cs,
        right: ((ideal_x1 + crop_size as i32) - img_width as i32).max(0) as f32 / cs,
        bottom: ((ideal_y1 + crop_size as i32) - img_height as i32).max(0) as f32 / cs,
    };

    // Crop with replicate-fill: always keeps the face centered by extending
    // edge pixels at image borders instead of shifting the crop window.
    let cropped = crop_with_replicate_fill(img, ideal_x1, ideal_y1, crop_size);

    // Resize to output size
    let resized = cropped.resize_exact(output_size, output_size, FilterType::Lanczos3);

    // Face coordinates relative to the crop origin (face is always centered)
    let face_rect = BoundingBox {
        x1: (x1 as i32 - ideal_x1) as f32,
        y1: (y1 as i32 - ideal_y1) as f32,
        x2: (x2 as i32 - ideal_x1) as f32,
        y2: (y2 as i32 - ideal_y1) as f32,
    };

    Ok(CropResult {
        region: CropRegion {
            x: ideal_x1,
            y: ideal_y1,
            size: crop_size,
        },
        resized,
        face_rect,
        padding_fraction,
        padding_edges,
    })
}

/// Crop a region from an image, filling out-of-bounds areas with replicated edge pixels.
///
/// When the crop region extends past the image borders, edge pixels are repeated
/// (e.g., column -1 uses column 0, column -2 uses column 0, etc.).
fn crop_with_replicate_fill(
    img: &DynamicImage,
    x_offset: i32,
    y_offset: i32,
    size: u32,
) -> DynamicImage {
    // Avoid allocation if the image is already RGB8
    let rgb: Cow<'_, RgbImage> = match img.as_rgb8() {
        Some(r) => Cow::Borrowed(r),
        None => Cow::Owned(img.to_rgb8()),
    };
    let (w, h) = (rgb.width() as i32, rgb.height() as i32);

    let out = RgbImage::from_fn(size, size, |px, py| {
        let sx = replicate_coord(x_offset + px as i32, w);
        let sy = replicate_coord(y_offset + py as i32, h);
        *rgb.get_pixel(sx as u32, sy as u32)
    });

    DynamicImage::ImageRgb8(out)
}

/// Clamp a coordinate into the valid range [0, len) using replicate/edge boundary.
///
/// For a dimension of length `len`:
/// - Coordinates in `[0, len)` map to themselves.
/// - Negative coordinates clamp to 0.
/// - Coordinates >= len clamp to len-1.
fn replicate_coord(c: i32, len: i32) -> i32 {
    if len <= 1 {
        return 0;
    }
    c.clamp(0, len - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_crop_region_to_source() {
        let region = CropRegion {
            x: -20,
            y: 40,
            size: 200,
        };
        // The center of the resized crop maps to the center of the region
        let center = region.to_source(Point::new(49.5, 49.5), 100);
        assert_eq!((center.x, center.y), (79.5, 139.5));
    }
}
