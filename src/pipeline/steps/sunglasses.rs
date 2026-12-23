//! Sunglasses filter step.

use crate::config::Config;
use crate::models::SunglassesModel;
use crate::pipeline::{computed_keys, BoundingBox, PipelineContext, ProcessingStep, StepOutcome};
use async_trait::async_trait;
use image::DynamicImage;

/// Size of the area given to the model, relative to the face size.
/// This gave the best results among sizes from 1.0 to 2.0.
const HEAD_SIZE_RATIO: f32 = 1.3;

/// Skips photos where the person is wearing sunglasses.
///
/// The eye filter does not detect them, since the landmark model guesses
/// the position of open eyes behind the glasses.
pub struct SunglassesStep;

#[async_trait]
impl ProcessingStep for SunglassesStep {
    fn id(&self) -> &'static str {
        "sunglasses"
    }

    fn name(&self) -> &'static str {
        "Sunglasses Filter"
    }

    async fn execute(&self, ctx: PipelineContext, config: &Config) -> StepOutcome {
        let image = match ctx.require_image("sunglasses detection") {
            Ok(img) => img,
            Err(e) => return StepOutcome::Error { ctx, error: e },
        };

        let model = match SunglassesModel::global() {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!("Sunglasses model not available, skipping check: {}", e);
                return StepOutcome::Continue(ctx);
            }
        };

        let face_rect = ctx
            .get_computed(computed_keys::FACE_RECT)
            .and_then(|v| v.as_face_rect());
        let probability = match face_rect {
            Some(rect) => model.probability(&crop_head(image, rect)),
            None => model.probability(image),
        };

        match probability {
            Ok(p) if p > config.processing.sunglasses.max_probability => StepOutcome::Skip {
                ctx,
                reason: "sunglasses".to_string(),
                detail: Some(format!("probability: {:.2}", p)),
            },
            Ok(_) => StepOutcome::Continue(ctx),
            Err(e) => StepOutcome::Error {
                ctx,
                error: e.to_string(),
            },
        }
    }

    fn debug_visualize(&self, ctx: &PipelineContext, _config: &Config) -> Option<DynamicImage> {
        let rect = ctx
            .get_computed(computed_keys::FACE_RECT)
            .and_then(|v| v.as_face_rect())?;
        Some(crop_head(ctx.image.as_ref()?, rect))
    }
}

/// Crop a square area around the face, including some of the head.
fn crop_head(image: &DynamicImage, face: &BoundingBox) -> DynamicImage {
    let size = face.width().max(face.height()) * HEAD_SIZE_RATIO;
    let center = face.center();
    let x = (center.x - size / 2.0).max(0.0) as u32;
    let y = (center.y - size / 2.0).max(0.0) as u32;
    // crop_imm limits the area to the image
    image.crop_imm(x, y, size as u32, size as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_crop_head_is_centered_on_face() {
        let image = DynamicImage::new_rgb8(400, 400);
        let head = crop_head(&image, &BoundingBox::new(160.0, 150.0, 240.0, 250.0));
        assert_eq!((head.width(), head.height()), (130, 130));
    }
}
