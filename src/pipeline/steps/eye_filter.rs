//! Closed eyes filter step.
//!
//! Classifies each eye as open or closed. The eyes are located from the facial landmarks,
//! which are not precise enough to measure how open the eyes are.

use crate::config::Config;
use crate::error::Result;
use crate::models::Classifier;
use crate::pipeline::{
    computed_keys, ComputedValue, Landmarks, PipelineContext, Point, ProcessingStep, StepOutcome,
};
use async_trait::async_trait;
use image::{imageops, DynamicImage, RgbImage};

/// Widths of the areas given to the model, relative to the width of the eye.
/// The model is sensitive to the exact framing, so its results are averaged.
const EYE_WIDTH_RATIOS: [f32; 4] = [1.0, 1.1, 1.2, 1.3];
/// Aspect ratio of the images expected by the model (40x24).
const EYE_ASPECT: f32 = 40.0 / 24.0;

/// Filters images where the eyes appear closed.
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
        let image = match ctx.require_image("closed eyes detection") {
            Ok(img) => img,
            Err(e) => return StepOutcome::Error { ctx, error: e },
        };
        let landmarks = match ctx
            .get_computed(computed_keys::LANDMARKS)
            .and_then(|v| v.as_landmarks())
        {
            Some(lm) => lm,
            None => {
                tracing::warn!("Landmarks not available for eye filter, skipping check");
                return StepOutcome::Continue(ctx);
            }
        };
        let model = match Classifier::open_eye() {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!("Eye model not available, skipping check: {}", e);
                return StepOutcome::Continue(ctx);
            }
        };

        let probabilities: Result<Vec<f32>> = EYE_WIDTH_RATIOS
            .iter()
            .flat_map(|ratio| eye_images(&ctx, image, landmarks, *ratio))
            .map(|eye| model.probability(&eye))
            .collect();
        let open = match probabilities {
            Ok(p) => p.iter().sum::<f32>() / p.len() as f32,
            Err(e) => {
                return StepOutcome::Error {
                    ctx,
                    error: e.to_string(),
                }
            }
        };
        tracing::debug!("Asset {} eyes open: {:.2}", ctx.asset_id, open);
        ctx.set_computed(computed_keys::EYES_OPEN, ComputedValue::Float(open));

        let min_open = config.processing.eye_filter.min_open_probability;
        if open < min_open {
            return StepOutcome::Skip {
                ctx,
                reason: "eyes_closed".to_string(),
                detail: Some(format!(
                    "open probability {:.2} below threshold {:.2}",
                    open, min_open
                )),
            };
        }

        StepOutcome::Continue(ctx)
    }

    /// Both eyes side by side, in the largest area seen by the model.
    fn debug_visualize(&self, ctx: &PipelineContext, _config: &Config) -> Option<DynamicImage> {
        const WIDTH: u32 = 240;
        const HEIGHT: u32 = 144;

        let landmarks = ctx
            .get_computed(computed_keys::LANDMARKS)
            .and_then(|v| v.as_landmarks())?;
        let mut output = RgbImage::new(WIDTH * 2, HEIGHT);
        for (i, eye) in eye_images(ctx, ctx.image.as_ref()?, landmarks, EYE_WIDTH_RATIOS[3])
            .iter()
            .enumerate()
        {
            let eye = eye.resize_exact(WIDTH, HEIGHT, imageops::FilterType::Triangle);
            imageops::replace(&mut output, &eye.to_rgb8(), i as i64 * i64::from(WIDTH), 0);
        }
        Some(DynamicImage::ImageRgb8(output))
    }
}

/// Crop the area around each eye.
///
/// Uses the original image when available, since eyes are small in the resized crop.
fn eye_images(
    ctx: &PipelineContext,
    image: &DynamicImage,
    landmarks: &Landmarks,
    width_ratio: f32,
) -> [DynamicImage; 2] {
    landmarks.eyes().map(|eye| match &ctx.source {
        Some((source, region)) => {
            let eye: Vec<Point> = eye
                .iter()
                .map(|point| region.to_source(*point, image.width()))
                .collect();
            crop_eye(source, &eye, width_ratio)
        }
        None => crop_eye(image, eye, width_ratio),
    })
}

fn crop_eye(image: &DynamicImage, eye: &[Point], width_ratio: f32) -> DynamicImage {
    let (x, y, width, height) = eye_area(eye, width_ratio);
    // crop_imm limits the area to the image, but the size must not be 0
    image.crop_imm(
        x.min(image.width().saturating_sub(1)),
        y.min(image.height().saturating_sub(1)),
        width,
        height,
    )
}

/// Area (x, y, width, height) centered on an eye.
fn eye_area(points: &[Point], width_ratio: f32) -> (u32, u32, u32, u32) {
    let range = |values: &dyn Fn(&Point) -> f32| {
        points
            .iter()
            .map(values)
            .fold((f32::MAX, f32::MIN), |(lo, hi), v| (lo.min(v), hi.max(v)))
    };
    let (left, right) = range(&|p| p.x);
    let (top, bottom) = range(&|p| p.y);

    let width = (right - left) * width_ratio;
    let height = width / EYE_ASPECT;
    let x = (left + right - width) / 2.0;
    let y = (top + bottom - height) / 2.0;
    (
        x.max(0.0).round() as u32,
        y.max(0.0).round() as u32,
        (width.round() as u32).max(1),
        (height.round() as u32).max(1),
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
    async fn test_no_landmarks_continues() {
        let step = EyeFilterStep;
        let ctx = make_test_ctx().with_image(DynamicImage::new_rgb8(100, 100)); // No landmarks set
        let mut config = Config::default();
        config.processing.eye_filter.enabled = true;

        match step.execute(ctx, &config).await {
            StepOutcome::Continue(_) => {} // Expected - gracefully handles missing landmarks
            other => panic!("Expected Continue when no landmarks, got {:?}", other),
        }
    }

    #[test]
    fn test_eye_area_is_centered_on_eye() {
        let points = [
            Point::new(100.0, 50.0),
            Point::new(150.0, 40.0),
            Point::new(200.0, 60.0),
        ];
        assert_eq!(eye_area(&points, 1.3), (85, 11, 130, 78));
    }

    #[test]
    fn test_crop_eye_outside_of_image() {
        let image = DynamicImage::new_rgb8(100, 100);
        let eye = crop_eye(&image, &[Point::new(500.0, -20.0); 6], 1.3);
        assert_eq!((eye.width(), eye.height()), (1, 1));
    }
}
