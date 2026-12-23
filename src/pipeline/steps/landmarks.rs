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

/// Maximum difference, in degrees, between the tilt of the eye line and the tilt of the
/// head. The two are measured independently, so a larger one means misplaced eyes.
const MAX_TILT_DIFFERENCE: f32 = 12.0;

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

        // The alignment relies on the eyes, so check their position with the head pose
        let head_roll = ctx
            .get_computed(computed_keys::HEAD_POSE)
            .and_then(|v| v.as_head_pose())
            .map(|pose| pose.roll);
        if let Some(roll) = head_roll {
            let difference = tilt_difference(&landmarks, roll);
            tracing::debug!("Asset {} tilt difference: {:.1}", ctx.asset_id, difference);
            if difference > MAX_TILT_DIFFERENCE {
                return StepOutcome::Skip {
                    ctx,
                    reason: "eyes_misplaced".to_string(),
                    detail: Some(format!(
                        "the eye line is {:.0}° off the tilt of the head",
                        difference
                    )),
                };
            }
        }

        // Store landmarks
        ctx.set_computed(
            computed_keys::LANDMARKS,
            ComputedValue::Landmarks(Box::new(landmarks)),
        );

        tracing::trace!("Landmarks detected successfully");

        StepOutcome::Continue(ctx)
    }
}

/// Difference in degrees between the tilt of the eye line and the roll of the head.
fn tilt_difference(landmarks: &Landmarks, roll: f32) -> f32 {
    let left = landmarks.left_eye_center();
    let right = landmarks.right_eye_center();
    let eye_line = (right.y - left.y).atan2(right.x - left.x).to_degrees();
    // Keep the difference between -180 and 180
    ((eye_line - roll + 180.0).rem_euclid(360.0) - 180.0).abs()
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
    fn test_tilt_difference() {
        // Eyes on a line going down to the right by 45 degrees
        let mut points = vec![Point::new(0.0, 0.0); 68];
        points[42..48].fill(Point::new(10.0, 10.0));
        let landmarks = Landmarks::new(points).unwrap();
        assert!((tilt_difference(&landmarks, 40.0) - 5.0).abs() < 0.01);
        assert!((tilt_difference(&landmarks, -170.0) - 145.0).abs() < 0.01);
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
