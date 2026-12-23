//! Closed eyes filter step.

use super::alignment::{apply_affine_transform, calculate_eye_alignment_transform};
use crate::config::{AlignmentConfig, Config};
use crate::models::FaceMesh;
use crate::pipeline::{
    computed_keys, ComputedValue, PipelineContext, Point, ProcessingStep, StepOutcome,
};
use async_trait::async_trait;
use image::DynamicImage;

/// Distance between the eyes in the image given to the model, relative to its width.
const EYE_DISTANCE: f32 = 0.25;

/// Filters images where the eyes are closed or looking down.
///
/// Must run after LandmarksStep.
pub struct EyeFilterStep;

#[async_trait]
impl ProcessingStep for EyeFilterStep {
    fn id(&self) -> &'static str {
        "eye_filter"
    }

    fn name(&self) -> &'static str {
        "Eye Filter"
    }

    async fn execute(&self, mut ctx: PipelineContext, config: &Config) -> StepOutcome {
        let model = match FaceMesh::global() {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!("Face mesh model not available, skipping check: {}", e);
                return StepOutcome::Continue(ctx);
            }
        };
        let Some(face) = upright_face(&ctx) else {
            tracing::warn!("Landmarks not available for eye filter, skipping check");
            return StepOutcome::Continue(ctx);
        };
        let closed = match model.eyes_closed(&face.to_rgb8()) {
            Ok(v) => v,
            Err(e) => {
                return StepOutcome::Error {
                    ctx,
                    error: e.to_string(),
                }
            }
        };
        tracing::debug!("Asset {} eyes closed: {:.2}", ctx.asset_id, closed);
        ctx.set_computed(computed_keys::EYES_CLOSED, ComputedValue::Float(closed));

        let max_closed = config.processing.eye_filter.max_closed;
        if closed > max_closed {
            return StepOutcome::Skip {
                ctx,
                reason: "eyes_closed".to_string(),
                detail: Some(format!("{:.2} (max: {:.2})", closed, max_closed)),
            };
        }
        StepOutcome::Continue(ctx)
    }

    fn debug_visualize(&self, ctx: &PipelineContext, _config: &Config) -> Option<DynamicImage> {
        upright_face(ctx)
    }
}

/// Upright image of the face, as expected by the model.
fn upright_face(ctx: &PipelineContext) -> Option<DynamicImage> {
    let resized = ctx.image.as_ref()?;
    let landmarks = ctx
        .get_computed(computed_keys::LANDMARKS)
        .and_then(|v| v.as_landmarks())?;
    let (left, right) = (landmarks.left_eye_center(), landmarks.right_eye_center());

    // Use the original image when available, since eyes are small in the resized crop
    let (image, left, right) = match &ctx.source {
        Some((source, region)) => (
            source,
            region.to_source(left, resized.width()),
            region.to_source(right, resized.width()),
        ),
        None => (resized, left, right),
    };
    align_face(image, left, right)
}

fn align_face(image: &DynamicImage, left: Point, right: Point) -> Option<DynamicImage> {
    if (right.x - left.x).hypot(right.y - left.y) < 1e-6 {
        return None;
    }
    let transform = calculate_eye_alignment_transform(
        left,
        right,
        FaceMesh::INPUT_SIZE,
        &AlignmentConfig {
            eye_distance: EYE_DISTANCE,
        },
    );
    Some(apply_affine_transform(
        image,
        &transform,
        FaceMesh::INPUT_SIZE,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_align_face() {
        let image = DynamicImage::new_rgb8(100, 100);
        let face = align_face(&image, Point::new(40.0, 50.0), Point::new(60.0, 50.0)).unwrap();
        assert_eq!(face.width(), FaceMesh::INPUT_SIZE);
        assert_eq!(face.height(), FaceMesh::INPUT_SIZE);
    }

    #[test]
    fn test_align_face_without_distance_between_eyes() {
        let image = DynamicImage::new_rgb8(100, 100);
        assert!(align_face(&image, Point::new(50.0, 50.0), Point::new(50.0, 50.0)).is_none());
    }
}
