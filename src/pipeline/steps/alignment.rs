//! Eye-based face alignment step.
//!
//! Aligns faces based on eye positions to ensure consistent eye placement
//! across all images in the timelapse.
//!
//! Uses a single affine transformation matrix that combines rotation, scaling,
//! and translation to align eyes at the desired positions in one operation.

use crate::config::{Config, CropConfig};
use crate::pipeline::{
    computed_keys, ComputedValue, PipelineContext, Point, ProcessingStep, StepOutcome, Thumbnail,
};
use async_trait::async_trait;
use image::{DynamicImage, Rgb, RgbImage};
use std::borrow::Cow;

/// Upper bound on the samples averaged per output pixel, along each axis.
const MAX_SAMPLES_PER_AXIS: u32 = 8;

/// Maximum part of the head that can be outside of the photo, with the default crop settings.
const MAX_MISSING_HEAD: f32 = 0.04;

/// Aligns faces based on eye positions.
///
/// This step:
/// 1. Retrieves landmarks from ctx.computed["landmarks"]
/// 2. Calculates a single affine transformation matrix that:
///    - Rotates to make eyes horizontal
///    - Scales to match desired inter-eye distance
///    - Translates to position eyes at configured target positions
/// 3. Applies the transformation to the original image, so that pixels are only resampled once
pub struct AlignmentStep;

#[async_trait]
impl ProcessingStep for AlignmentStep {
    fn id(&self) -> &'static str {
        "alignment"
    }

    fn name(&self) -> &'static str {
        "Alignment"
    }

    async fn execute(&self, mut ctx: PipelineContext, config: &Config) -> StepOutcome {
        // Get landmarks from previous step (required)
        let landmarks: crate::pipeline::Landmarks = match ctx
            .get_computed(computed_keys::LANDMARKS)
            .and_then(|v| v.as_landmarks())
        {
            Some(l) => l.clone(),
            None => {
                // Landmarks should always be available since LandmarksStep is mandatory
                return StepOutcome::Error {
                    ctx,
                    error: "Landmarks not available for alignment - pipeline misconfigured"
                        .to_string(),
                };
            }
        };

        let image = match ctx.take_image("alignment") {
            Ok(img) => img,
            Err(e) => return StepOutcome::Error { ctx, error: e },
        };

        let output_size = config.processing.output.size;

        // Get eye centers
        let left_eye = landmarks.left_eye_center();
        let right_eye = landmarks.right_eye_center();

        // Guard against coincident eyes (would cause division by zero in transform)
        let eye_distance =
            ((right_eye.x - left_eye.x).powi(2) + (right_eye.y - left_eye.y).powi(2)).sqrt();
        if eye_distance < 1e-6 {
            return StepOutcome::Skip {
                ctx,
                reason: "alignment".to_string(),
                detail: Some("Eye positions are too close together for alignment".to_string()),
            };
        }

        // Sample the original image when available: the resized crop includes a safety
        // margin, so aligning it would enlarge an already reduced image.
        let (image, left_eye, right_eye) = match ctx.source.take() {
            Some((source, region)) => {
                let resized_size = image.width();
                (
                    source,
                    region.to_source(left_eye, resized_size),
                    region.to_source(right_eye, resized_size),
                )
            }
            None => (image, left_eye, right_eye),
        };

        // The missing parts of the image are filled by stretching its edges, which must not
        // replace a part of the head
        if config.processing.crop.enabled {
            let missing = missing_head_part(left_eye, right_eye, image.width(), image.height());
            tracing::debug!("Asset {} head outside: {:.3}", ctx.asset_id, missing);
            if missing > max_missing_head(config.processing.crop.max_padding_percent) {
                ctx.image = Some(image);
                return StepOutcome::Skip {
                    ctx,
                    reason: "head_cut".to_string(),
                    detail: Some(format!(
                        "{:.0}% of the head is outside of the photo",
                        missing * 100.0
                    )),
                };
            }
        }

        // Calculate the transformation matrix
        let transform = calculate_eye_alignment_transform(
            left_eye,
            right_eye,
            output_size,
            &config.processing.alignment,
        );

        // Apply the transformation
        let aligned = apply_affine_transform(&image, &transform, output_size);

        // Computed before the date is added to the image, as copies can have different dates
        ctx.set_computed(
            computed_keys::THUMBNAIL,
            ComputedValue::Thumbnail(Thumbnail::new(&aligned)),
        );
        ctx.image = Some(aligned);

        StepOutcome::Continue(ctx)
    }
}

/// Maximum part of the head that can be outside of the photo.
///
/// Raising the padding limit above its default raises this one too, up to accepting
/// everything at 100%.
fn max_missing_head(max_padding_percent: f32) -> f32 {
    let default = CropConfig::default().max_padding_percent;
    let raised = ((max_padding_percent - default) / (100.0 - default)).clamp(0.0, 1.0);
    MAX_MISSING_HEAD + (1.0 - MAX_MISSING_HEAD) * raised
}

/// Part of the head that is outside of an image, between 0 and 1.
///
/// The head is approximated from the eyes: it spans 0.9 times their distance on each side,
/// 1.6 times above and 1.7 times below.
fn missing_head_part(left_eye: Point, right_eye: Point, width: u32, height: u32) -> f32 {
    const STEPS: i32 = 40;
    let (dx, dy) = (right_eye.x - left_eye.x, right_eye.y - left_eye.y);
    let center_x = (left_eye.x + right_eye.x) / 2.0;
    let center_y = (left_eye.y + right_eye.y) / 2.0;

    let mut outside = 0;
    for i in 0..STEPS {
        for j in 0..STEPS {
            let along = -0.9 + 1.8 * (i as f32 + 0.5) / STEPS as f32;
            let down = -1.6 + 3.3 * (j as f32 + 0.5) / STEPS as f32;
            let x = center_x + along * dx - down * dy;
            let y = center_y + along * dy + down * dx;
            let inside = x >= 0.0 && y >= 0.0 && x < width as f32 && y < height as f32;
            outside += i32::from(!inside);
        }
    }
    outside as f32 / (STEPS * STEPS) as f32
}

/// 2x3 affine transformation matrix.
/// Represents the transformation: [x', y'] = [[a, b, c], [d, e, f]] * [x, y, 1]
#[derive(Debug, Clone, Copy)]
pub(super) struct AffineMatrix {
    a: f32,
    b: f32,
    c: f32,
    d: f32,
    e: f32,
    f: f32,
}

impl AffineMatrix {
    /// Create a translation matrix.
    fn translation(tx: f32, ty: f32) -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: tx,
            d: 0.0,
            e: 1.0,
            f: ty,
        }
    }

    /// Create a rotation matrix (angle in radians).
    fn rotation(angle: f32) -> Self {
        let cos_a = angle.cos();
        let sin_a = angle.sin();
        Self {
            a: cos_a,
            b: -sin_a,
            c: 0.0,
            d: sin_a,
            e: cos_a,
            f: 0.0,
        }
    }

    /// Create a scale matrix.
    fn scale(s: f32) -> Self {
        Self {
            a: s,
            b: 0.0,
            c: 0.0,
            d: 0.0,
            e: s,
            f: 0.0,
        }
    }

    /// Compose this transformation with another (self * other).
    /// This applies 'other' first, then 'self'.
    fn compose(&self, other: &AffineMatrix) -> AffineMatrix {
        AffineMatrix {
            a: self.a * other.a + self.b * other.d,
            b: self.a * other.b + self.b * other.e,
            c: self.a * other.c + self.b * other.f + self.c,
            d: self.d * other.a + self.e * other.d,
            e: self.d * other.b + self.e * other.e,
            f: self.d * other.c + self.e * other.f + self.f,
        }
    }

    /// The opposite transformation, or `None` if it does not exist.
    pub(super) fn inverse(&self) -> Option<AffineMatrix> {
        let det = self.a * self.e - self.b * self.d;
        if det.abs() < 1e-10 {
            return None;
        }
        Some(AffineMatrix {
            a: self.e / det,
            b: -self.b / det,
            c: (self.b * self.f - self.e * self.c) / det,
            d: -self.d / det,
            e: self.a / det,
            f: (self.d * self.c - self.a * self.f) / det,
        })
    }

    /// Transform a point using this matrix.
    pub(super) fn transform_point(&self, x: f32, y: f32) -> (f32, f32) {
        (
            self.a * x + self.b * y + self.c,
            self.d * x + self.e * y + self.f,
        )
    }
}

/// Transformation that extracts a square area turned clockwise by `angle` radians.
pub(super) fn square_crop_transform(
    center: Point,
    size: f32,
    angle: f32,
    output_size: u32,
) -> AffineMatrix {
    let output_size = output_size as f32;
    AffineMatrix::translation(output_size / 2.0, output_size / 2.0)
        .compose(&AffineMatrix::scale(output_size / size))
        .compose(&AffineMatrix::rotation(-angle))
        .compose(&AffineMatrix::translation(-center.x, -center.y))
}

/// Calculate the affine transformation matrix to align eyes at desired positions.
///
/// This implements the same algorithm as the Python example:
/// 1. Calculate target eye positions based on config
/// 2. Compute rotation angle to make eyes horizontal
/// 3. Compute scale to match desired inter-eye distance
/// 4. Combine translation, rotation, scale, and final translation into one matrix
pub(super) fn calculate_eye_alignment_transform(
    left_eye: Point,
    right_eye: Point,
    output_size: u32,
    alignment_config: &crate::config::AlignmentConfig,
) -> AffineMatrix {
    let output_size_f = output_size as f32;

    // Calculate target eye positions from the single eye_distance setting
    let left_eye_x = alignment_config.left_eye_x();
    let left_eye_y = alignment_config.left_eye_y();

    let left_eye_target = Point::new(output_size_f * left_eye_x, output_size_f * left_eye_y);
    let right_eye_target = Point::new(
        output_size_f * (1.0 - left_eye_x),
        output_size_f * left_eye_y,
    );

    // Calculate angles
    let current_angle = (right_eye.y - left_eye.y).atan2(right_eye.x - left_eye.x);
    let target_angle =
        (right_eye_target.y - left_eye_target.y).atan2(right_eye_target.x - left_eye_target.x);
    let rotation_angle = target_angle - current_angle;

    // Calculate scale
    let current_eye_distance =
        ((right_eye.x - left_eye.x).powi(2) + (right_eye.y - left_eye.y).powi(2)).sqrt();
    let target_eye_distance = ((right_eye_target.x - left_eye_target.x).powi(2)
        + (right_eye_target.y - left_eye_target.y).powi(2))
    .sqrt();
    let scale = target_eye_distance / current_eye_distance;

    // Eye centers
    let center = Point::new(
        (left_eye.x + right_eye.x) / 2.0,
        (left_eye.y + right_eye.y) / 2.0,
    );
    let target_center = Point::new(
        (left_eye_target.x + right_eye_target.x) / 2.0,
        (left_eye_target.y + right_eye_target.y) / 2.0,
    );

    // Build the transformation matrix by composing:
    // 1. Translate to origin (center of eyes)
    // 2. Rotate
    // 3. Scale
    // 4. Translate to target position
    let m1 = AffineMatrix::translation(-center.x, -center.y);
    let m2 = AffineMatrix::rotation(rotation_angle);
    let m3 = AffineMatrix::scale(scale);
    let m4 = AffineMatrix::translation(target_center.x, target_center.y);

    // Compose: M = M4 * M3 * M2 * M1
    // This means we apply M1 first, then M2, then M3, then M4
    m4.compose(&m3.compose(&m2.compose(&m1)))
}

/// Apply an affine transformation to an image.
///
/// Uses inverse mapping to avoid holes in the output. Coordinates outside the image
/// replicate the edge pixels. When the image is reduced, several samples are averaged
/// per output pixel to avoid aliasing; otherwise bicubic interpolation keeps it sharp.
pub(super) fn apply_affine_transform(
    image: &DynamicImage,
    transform: &AffineMatrix,
    output_size: u32,
) -> DynamicImage {
    let rgb: Cow<'_, RgbImage> = match image.as_rgb8() {
        Some(r) => Cow::Borrowed(r),
        None => Cow::Owned(image.to_rgb8()),
    };

    // We need the inverse transform to do inverse mapping
    let Some(inv_transform) = transform.inverse() else {
        // Degenerate transform, return black image
        return DynamicImage::ImageRgb8(RgbImage::new(output_size, output_size));
    };

    // Source pixels covered by one output pixel, along each axis
    let reduction = (inv_transform.a * inv_transform.e - inv_transform.b * inv_transform.d)
        .abs()
        .sqrt();
    let samples = (reduction.ceil() as u32).clamp(1, MAX_SAMPLES_PER_AXIS);

    let output = RgbImage::from_fn(output_size, output_size, |x, y| {
        if samples == 1 {
            let (src_x, src_y) = inv_transform.transform_point(x as f32, y as f32);
            return to_pixel(sample_bicubic(&rgb, src_x, src_y));
        }

        let mut sum = [0.0f32; 3];
        for sy in 0..samples {
            for sx in 0..samples {
                let offset = |s: u32| (s as f32 + 0.5) / samples as f32 - 0.5;
                let (src_x, src_y) =
                    inv_transform.transform_point(x as f32 + offset(sx), y as f32 + offset(sy));
                let value = sample_bilinear(&rgb, src_x, src_y);
                for c in 0..3 {
                    sum[c] += value[c];
                }
            }
        }
        let count = (samples * samples) as f32;
        to_pixel(sum.map(|v| v / count))
    });

    DynamicImage::ImageRgb8(output)
}

fn to_pixel(value: [f32; 3]) -> Rgb<u8> {
    Rgb(value.map(|v| v.round().clamp(0.0, 255.0) as u8))
}

/// Get a pixel, replicating the edges for coordinates outside the image.
fn pixel_clamped(image: &RgbImage, x: i32, y: i32) -> [f32; 3] {
    let x = x.clamp(0, image.width() as i32 - 1) as u32;
    let y = y.clamp(0, image.height() as i32 - 1) as u32;
    image.get_pixel(x, y).0.map(f32::from)
}

fn sample_bilinear(image: &RgbImage, x: f32, y: f32) -> [f32; 3] {
    let (x0, y0) = (x.floor(), y.floor());
    let (dx, dy) = (x - x0, y - y0);
    weighted_sum(
        image,
        x0 as i32,
        y0 as i32,
        &[1.0 - dx, dx],
        &[1.0 - dy, dy],
    )
}

/// Bicubic interpolation with the Catmull-Rom kernel.
fn sample_bicubic(image: &RgbImage, x: f32, y: f32) -> [f32; 3] {
    let weights = |t: f32| {
        [
            ((-0.5 * t + 1.0) * t - 0.5) * t,
            (1.5 * t - 2.5) * t * t + 1.0,
            ((-1.5 * t + 2.0) * t + 0.5) * t,
            (0.5 * t - 0.5) * t * t,
        ]
    };
    let (x0, y0) = (x.floor(), y.floor());
    weighted_sum(
        image,
        x0 as i32 - 1,
        y0 as i32 - 1,
        &weights(x - x0),
        &weights(y - y0),
    )
}

/// Weighted sum of a block of pixels starting at (x, y).
fn weighted_sum(image: &RgbImage, x: i32, y: i32, wx: &[f32], wy: &[f32]) -> [f32; 3] {
    let mut sum = [0.0f32; 3];
    for (j, wy) in wy.iter().enumerate() {
        for (i, wx) in wx.iter().enumerate() {
            let pixel = pixel_clamped(image, x + i as i32, y + j as i32);
            for c in 0..3 {
                sum[c] += pixel[c] * wx * wy;
            }
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::immich_api::FaceData;
    use image::RgbImage;

    fn make_test_ctx() -> PipelineContext {
        let face_data = FaceData {
            bounding_box_x1: 0.0,
            bounding_box_y1: 0.0,
            bounding_box_x2: 100.0,
            bounding_box_y2: 100.0,
            image_width: 100,
            image_height: 100,
        };
        PipelineContext::new("test".to_string(), "2024-01-01".to_string(), face_data)
    }

    #[tokio::test]
    async fn test_no_landmarks_errors() {
        let step = AlignmentStep;
        let ctx = make_test_ctx();
        let config = Config::default();

        // Create a dummy image but no landmarks
        let img = DynamicImage::ImageRgb8(RgbImage::new(100, 100));
        let ctx = ctx.with_image(img);

        match step.execute(ctx, &config).await {
            StepOutcome::Error { error, .. } => {
                assert!(error.contains("Landmarks not available"));
            }
            other => panic!("Expected Error without landmarks, got {:?}", other),
        }
    }

    fn gradient_image(size: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_fn(size, size, |x, y| {
            Rgb([(x * 2) as u8, (y * 2) as u8, 100])
        }))
    }

    #[test]
    fn test_square_crop_transform() {
        let transform = square_crop_transform(Point::new(50.0, 40.0), 20.0, 0.5, 200);
        let (x, y) = transform.transform_point(50.0, 40.0);
        assert!((x - 100.0).abs() < 0.01 && (y - 100.0).abs() < 0.01);
        // A line tilted by the same angle becomes horizontal
        let (sin, cos) = 0.5f32.sin_cos();
        let (x, y) = transform.transform_point(50.0 + 10.0 * cos, 40.0 + 10.0 * sin);
        assert!((x - 200.0).abs() < 0.01 && (y - 100.0).abs() < 0.01);

        let (x, y) = transform.inverse().unwrap().transform_point(200.0, 100.0);
        assert!((x - 50.0 - 10.0 * cos).abs() < 0.01 && (y - 40.0 - 10.0 * sin).abs() < 0.01);
    }

    #[test]
    fn test_max_missing_head_follows_padding_limit() {
        assert_eq!(max_missing_head(10.0), MAX_MISSING_HEAD);
        assert_eq!(max_missing_head(30.0), MAX_MISSING_HEAD);
        assert!(max_missing_head(50.0) > 0.2);
        assert_eq!(max_missing_head(100.0), 1.0);
    }

    #[test]
    fn test_missing_head_part() {
        let missing = |x: f32, y: f32| {
            missing_head_part(Point::new(x - 10.0, y), Point::new(x + 10.0, y), 200, 200)
        };
        assert_eq!(missing(100.0, 100.0), 0.0);
        // The image starts at the eyes: 1.6 out of 3.3 is missing
        assert!((missing(100.0, 0.0) - 1.6 / 3.3).abs() < 0.03);
        assert!((missing(0.0, 100.0) - 0.5).abs() < 0.03);
    }

    #[test]
    fn test_identity_transform_preserves_pixels() {
        let image = gradient_image(100);
        let output = apply_affine_transform(&image, &AffineMatrix::scale(1.0), 100);
        assert_eq!(output.to_rgb8(), image.to_rgb8());
    }

    #[test]
    fn test_reduction_averages_fine_detail() {
        // One pixel wide stripes must turn into flat gray, not into aliased stripes
        let image = DynamicImage::ImageRgb8(RgbImage::from_fn(400, 400, |x, _| {
            Rgb([if x % 2 == 0 { 0 } else { 200 }; 3])
        }));
        let output = apply_affine_transform(&image, &AffineMatrix::scale(0.25), 100).to_rgb8();
        for x in 10..90 {
            let value = output.get_pixel(x, 50)[0];
            assert!((90..=110).contains(&value), "aliasing at {x}: {value}");
        }
    }

    #[test]
    fn test_transform_places_eyes_on_target() {
        let config = crate::config::AlignmentConfig::default();
        let (left, right) = (Point::new(310.0, 420.0), Point::new(395.0, 455.0));
        let transform = calculate_eye_alignment_transform(left, right, 512, &config);

        let (lx, ly) = transform.transform_point(left.x, left.y);
        let (rx, ry) = transform.transform_point(right.x, right.y);
        assert!((lx - 512.0 * config.left_eye_x()).abs() < 0.01);
        assert!((rx - 512.0 * (1.0 - config.left_eye_x())).abs() < 0.01);
        assert!((ly - 512.0 * config.left_eye_y()).abs() < 0.01);
        assert!((ry - ly).abs() < 0.01);
    }
}
