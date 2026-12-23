//! Facial landmark detection step.
//!
//! Uses the MediaPipe face mesh to locate the 68 facial landmarks needed by the next steps.

use super::alignment::{apply_affine_transform, square_crop_transform};
use crate::config::Config;
use crate::models::FaceMesh;
use crate::pipeline::{
    computed_keys, ComputedValue, Landmarks, PipelineContext, Point, ProcessingStep, StepOutcome,
};
use async_trait::async_trait;
use image::DynamicImage;

/// Size of the image given to the model, relative to the face found by Immich.
/// Faces are missed when they are too small in the image.
const FACE_MARGIN: f32 = 1.3;
/// Same, relative to the face found by a first detection. This is the value used by MediaPipe.
const MESH_MARGIN: f32 = 1.5;

/// Maximum difference, in degrees, between the tilt of the eye line and the tilt of the
/// head. The two are measured independently, so a larger one means misplaced eyes.
const MAX_TILT_DIFFERENCE: f32 = 12.0;

/// Points of the face mesh corresponding to the 68 landmarks.
#[rustfmt::skip]
const MESH_POINTS: [usize; 68] = [
    // Outline of the face, from one ear to the other through the chin
    127, 234, 93, 132, 58, 136, 150, 176, 152, 400, 379, 365, 288, 361, 323, 454, 356,
    // Eyebrows
    70, 63, 105, 66, 107, 336, 296, 334, 293, 300,
    // Nose
    168, 197, 5, 4, 75, 97, 2, 326, 305,
    // Eyes
    33, 160, 158, 133, 153, 144, 362, 385, 387, 263, 373, 380,
    // Mouth
    61, 39, 37, 0, 267, 269, 291, 405, 314, 17, 84, 181, 78, 82, 13, 312, 308, 317, 14, 87,
];

/// Detects facial landmarks.
///
/// The model expects an upright face, so a first detection is made with the face found by
/// Immich and the head pose, and a second one with the more precise position it gives.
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
        let head_roll = ctx
            .get_computed(computed_keys::HEAD_POSE)
            .and_then(|v| v.as_head_pose())
            .map(|pose| pose.roll);
        let (center, size) = match ctx
            .get_computed(computed_keys::FACE_RECT)
            .and_then(|v| v.as_face_rect())
        {
            Some(rect) => (
                rect.center(),
                (rect.x2 - rect.x1).max(rect.y2 - rect.y1) * FACE_MARGIN,
            ),
            None => {
                let (width, height) = (image.width() as f32, image.height() as f32);
                (Point::new(width / 2.0, height / 2.0), width.max(height))
            }
        };
        let area = FaceArea {
            center,
            size,
            angle: head_roll.unwrap_or(0.0).to_radians(),
        };

        let detected = FaceMesh::global()
            .and_then(|model| detect_twice(model, image, area))
            .map_err(|e| e.to_string());
        let landmarks = match detected {
            Ok(Some(landmarks)) => landmarks,
            Ok(None) => {
                return StepOutcome::Skip {
                    ctx,
                    reason: "landmarks_failed".to_string(),
                    detail: Some("no face found".to_string()),
                }
            }
            Err(e) => {
                tracing::warn!("Landmark detection failed: {}", e);
                return StepOutcome::Skip {
                    ctx,
                    reason: "landmarks_failed".to_string(),
                    detail: Some(e),
                };
            }
        };

        // The alignment relies on the eyes, so check their position with the head pose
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

/// Square area of an image containing a face.
#[derive(Debug, Clone, Copy)]
struct FaceArea {
    center: Point,
    size: f32,
    /// Tilt of the face, clockwise in radians.
    angle: f32,
}

/// Detect the landmarks in an area, then again in the area of the face that was found.
fn detect_twice(
    model: &FaceMesh,
    image: &DynamicImage,
    area: FaceArea,
) -> crate::error::Result<Option<Landmarks>> {
    let Some(mesh) = detect(model, image, area)? else {
        return Ok(None);
    };
    let Some(mesh) = detect(model, image, face_area(&mesh))? else {
        return Ok(None);
    };
    to_landmarks(&mesh)
        .map(Some)
        .map_err(crate::error::Error::Model)
}

/// Points of the face mesh in the coordinates of the image, or `None` without a face.
fn detect(
    model: &FaceMesh,
    image: &DynamicImage,
    area: FaceArea,
) -> crate::error::Result<Option<Vec<Point>>> {
    let transform = square_crop_transform(area.center, area.size, area.angle, FaceMesh::INPUT_SIZE);
    let Some(inverse) = transform.inverse() else {
        return Ok(None);
    };
    let face = apply_affine_transform(image, &transform, FaceMesh::INPUT_SIZE);
    let mesh = model.detect(&face.to_rgb8())?;
    if !mesh.is_face() {
        return Ok(None);
    }
    let points = mesh.points.iter().map(|p| {
        let (x, y) = inverse.transform_point(p.x, p.y);
        Point::new(x, y)
    });
    Ok(Some(points.collect()))
}

/// Area of a face, turned like the line between its eyes.
fn face_area(mesh: &[Point]) -> FaceArea {
    let middle = |a: usize, b: usize| {
        Point::new((mesh[a].x + mesh[b].x) / 2.0, (mesh[a].y + mesh[b].y) / 2.0)
    };
    let (left, right) = (middle(33, 133), middle(362, 263));
    let angle = (right.y - left.y).atan2(right.x - left.x);
    let (sin, cos) = angle.sin_cos();

    let range = |value: &dyn Fn(&Point) -> f32| {
        mesh.iter()
            .map(value)
            .fold((f32::MAX, f32::MIN), |(min, max), v| {
                (min.min(v), max.max(v))
            })
    };
    let (min_along, max_along) = range(&|p| p.x * cos + p.y * sin);
    let (min_down, max_down) = range(&|p| p.y * cos - p.x * sin);
    let (along, down) = ((min_along + max_along) / 2.0, (min_down + max_down) / 2.0);
    FaceArea {
        center: Point::new(along * cos - down * sin, along * sin + down * cos),
        size: (max_along - min_along).max(max_down - min_down) * MESH_MARGIN,
        angle,
    }
}

fn to_landmarks(mesh: &[Point]) -> Result<Landmarks, String> {
    Landmarks::new(MESH_POINTS.iter().map(|i| mesh[*i]).collect())
}

/// Difference in degrees between the tilt of the eye line and the roll of the head.
fn tilt_difference(landmarks: &Landmarks, roll: f32) -> f32 {
    let left = landmarks.left_eye_center();
    let right = landmarks.right_eye_center();
    let eye_line = (right.y - left.y).atan2(right.x - left.x).to_degrees();
    // Keep the difference between -180 and 180
    ((eye_line - roll + 180.0).rem_euclid(360.0) - 180.0).abs()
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
    fn test_face_area_follows_the_tilt_of_the_eyes() {
        // A face 40 pixels wide and 60 pixels high, turned by 90 degrees around (100, 50)
        let mut mesh = vec![Point::new(100.0, 50.0); 478];
        mesh[33] = Point::new(100.0, 30.0);
        mesh[133] = Point::new(100.0, 40.0);
        mesh[362] = Point::new(100.0, 60.0);
        mesh[263] = Point::new(100.0, 70.0);
        mesh[10] = Point::new(130.0, 50.0);
        mesh[152] = Point::new(70.0, 50.0);

        let area = face_area(&mesh);
        assert!((area.angle.to_degrees() - 90.0).abs() < 0.01);
        assert!((area.center.x - 100.0).abs() < 0.01 && (area.center.y - 50.0).abs() < 0.01);
        assert!((area.size - 60.0 * MESH_MARGIN).abs() < 0.01);
    }
}
