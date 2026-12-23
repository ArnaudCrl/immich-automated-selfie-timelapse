//! Facial landmark detection step.
//!
//! Uses dlib to detect 68 facial landmarks for alignment and eye filtering.

use crate::config::Config;
use crate::models::DlibLandmarks;
use crate::pipeline::{
    computed_keys, ComputedValue, Landmarks, PipelineContext, Point, ProcessingStep, StepOutcome,
};
use async_trait::async_trait;
use image::Rgb;
use imageproc::geometric_transformations::{rotate, Interpolation};
use tokio::task;

/// Head tilt, in degrees, above which the face is straightened before detection.
/// Dlib expects upright faces and misplaces the eyes on strongly tilted heads.
const MAX_UPRIGHT_ROLL: f32 = 10.0;

/// Detects facial landmarks using dlib.
///
/// This step:
/// 1. Straightens tilted faces, using the head pose when available
/// 2. Uses dlib to detect 68 landmarks
/// 3. Stores Landmarks in ctx.computed["landmarks"]
pub struct LandmarksStep;

#[async_trait]
impl ProcessingStep for LandmarksStep {
    fn id(&self) -> &'static str {
        "landmarks"
    }

    fn name(&self) -> &'static str {
        "Landmarks"
    }

    async fn execute(&self, mut ctx: PipelineContext, _config: &Config) -> StepOutcome {
        // Landmarks are always needed for face alignment
        let image = match ctx.require_image("landmark detection") {
            Ok(img) => img,
            Err(e) => return StepOutcome::Error { ctx, error: e },
        };

        // Get the global landmark predictor (loaded once, reused for all images)
        let dlib = match DlibLandmarks::global() {
            Ok(d) => d,
            Err(e) => {
                // If model isn't available, skip this step with a warning
                tracing::warn!("Dlib landmarks model not available: {}", e);
                return StepOutcome::Skip {
                    ctx,
                    reason: "landmarks_failed".to_string(),
                    detail: Some(e.to_string()),
                };
            }
        };

        // Convert to RGB for dlib
        let mut rgb = image.to_rgb8();
        let (width, height) = (rgb.width() as usize, rgb.height() as usize);
        // Get the face rectangle if available
        let face_rect: Option<(i64, i64, i64, i64)> = ctx
            .get_computed(computed_keys::FACE_RECT)
            .and_then(|v| v.as_face_rect())
            .map(|r| (r.x1 as i64, r.y1 as i64, r.x2 as i64, r.y2 as i64));

        // Turn the face upright around its center
        let center = match face_rect {
            Some((x1, y1, x2, y2)) => Point::new((x1 + x2) as f32 / 2.0, (y1 + y2) as f32 / 2.0),
            None => Point::new(width as f32 / 2.0, height as f32 / 2.0),
        };
        let straightening = ctx
            .get_computed(computed_keys::HEAD_POSE)
            .and_then(|v| v.as_head_pose())
            .filter(|pose| pose.roll.abs() > MAX_UPRIGHT_ROLL)
            .map(|pose| -pose.roll.to_radians());
        if let Some(angle) = straightening {
            rgb = rotate(
                &rgb,
                (center.x, center.y),
                angle,
                Interpolation::Bilinear,
                Rgb([0, 0, 0]),
            );
        }
        let pixels = rgb.into_raw();

        // Run dlib operations in a blocking thread to avoid dropping in async context
        let landmarks_result = task::spawn_blocking(move || -> Result<Landmarks, String> {
            let landmarks = dlib
                .detect_landmarks(width, height, &pixels, face_rect)
                .map_err(|e| e.to_string())?;
            match straightening {
                // Back to the coordinates of the original image
                Some(angle) => Landmarks::new(
                    landmarks
                        .points()
                        .iter()
                        .map(|point| rotate_point(*point, center, -angle))
                        .collect(),
                ),
                None => Ok(landmarks),
            }
        })
        .await;

        let landmarks = match landmarks_result {
            Ok(Ok(l)) => l,
            Ok(Err(e)) => {
                return StepOutcome::Skip {
                    ctx,
                    reason: "landmarks_failed".to_string(),
                    detail: Some(e),
                };
            }
            Err(e) => {
                return StepOutcome::Error {
                    ctx,
                    error: format!("Landmark detection task failed: {}", e),
                };
            }
        };

        // Store landmarks
        ctx.set_computed(
            computed_keys::LANDMARKS,
            ComputedValue::Landmarks(Box::new(landmarks)),
        );

        tracing::trace!("Landmarks detected successfully");

        StepOutcome::Continue(ctx)
    }
}

/// Rotate a point clockwise around a center (angle in radians).
fn rotate_point(point: Point, center: Point, angle: f32) -> Point {
    let (sin, cos) = angle.sin_cos();
    let (dx, dy) = (point.x - center.x, point.y - center.y);
    Point::new(
        center.x + dx * cos - dy * sin,
        center.y + dx * sin + dy * cos,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::immich_api::FaceData;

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
    async fn test_no_image_error() {
        let step = LandmarksStep;
        let ctx = make_test_ctx();
        let config = Config::default();

        match step.execute(ctx, &config).await {
            StepOutcome::Error { error, .. } => {
                assert!(error.contains("No image"));
            }
            other => panic!("Expected Error, got {:?}", other),
        }
    }

    #[test]
    fn test_rotate_point_matches_image_rotation() {
        let mut image = image::RgbImage::new(100, 100);
        for (x, y) in [(69, 40), (70, 40), (71, 40), (70, 39), (70, 41)] {
            image.put_pixel(x, y, Rgb([255, 255, 255]));
        }
        let center = Point::new(50.0, 50.0);
        let angle = 0.6;
        let rotated = rotate(
            &image,
            (center.x, center.y),
            angle,
            Interpolation::Bilinear,
            Rgb([0, 0, 0]),
        );

        let point = rotate_point(Point::new(70.0, 40.0), center, angle);
        let pixel = rotated.get_pixel(point.x.round() as u32, point.y.round() as u32);
        assert!(pixel[0] > 100);

        let back = rotate_point(point, center, -angle);
        assert!((back.x - 70.0).abs() < 0.01 && (back.y - 40.0).abs() < 0.01);
    }
}
