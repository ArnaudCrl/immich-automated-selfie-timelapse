//! Obstructed faces filter step.
//!
//! Finds the parts of the face hidden by something else, such as an object, clothes or
//! another person.

use super::alignment::{apply_affine_transform, calculate_eye_alignment_transform};
use crate::config::{AlignmentConfig, Config};
use crate::error::Result;
use crate::models::face_parser::{is_hair, is_mouth, is_person, FaceParser};
use crate::pipeline::{
    computed_keys, Landmarks, PipelineContext, Point, ProcessingStep, StepOutcome,
};
use async_trait::async_trait;
use image::{DynamicImage, GrayImage, Luma, Rgb};
use imageproc::{drawing::draw_polygon_mut, geometry::convex_hull, point::Point as PixelPoint};

/// Distance between the eyes in the image given to the model, relative to its width.
const EYE_DISTANCE: f32 = 0.25;
/// Landmark at the base of the nose.
const NOSE_BASE: usize = 33;
/// Below this area relative to the face, the mouth is considered hidden.
/// Hands are detected as skin, so this is what reveals a hand over the mouth.
const MIN_MOUTH_AREA: f32 = 0.01;

/// Skips photos where something hides a part of the face.
///
/// Must run after LandmarksStep.
pub struct ObstructionStep;

#[async_trait]
impl ProcessingStep for ObstructionStep {
    fn id(&self) -> &'static str {
        "obstruction"
    }

    fn name(&self) -> &'static str {
        "Obstruction Filter"
    }

    async fn execute(&self, ctx: PipelineContext, config: &Config) -> StepOutcome {
        let model = match FaceParser::global() {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!("Face parsing model not available, skipping check: {}", e);
                return StepOutcome::Continue(ctx);
            }
        };
        let Some(face) = upright_face(&ctx) else {
            tracing::warn!("Landmarks not available for obstruction filter, skipping check");
            return StepOutcome::Continue(ctx);
        };
        let (covered, mouth) = match visibility(model, &face) {
            Ok(v) => v,
            Err(e) => {
                return StepOutcome::Error {
                    ctx,
                    error: e.to_string(),
                }
            }
        };
        tracing::debug!(
            "Asset {} face covered: {:.3}, mouth area: {:.3}",
            ctx.asset_id,
            covered,
            mouth
        );

        let detail = if covered > config.processing.obstruction.max_covered {
            format!("{:.0}% of the face is covered", covered * 100.0)
        } else if mouth < MIN_MOUTH_AREA {
            "the mouth is hidden".to_string()
        } else {
            return StepOutcome::Continue(ctx);
        };
        StepOutcome::Skip {
            ctx,
            reason: "face_obstructed".to_string(),
            detail: Some(detail),
        }
    }

    /// Shows the covered parts of the face in red.
    fn debug_visualize(&self, ctx: &PipelineContext, _config: &Config) -> Option<DynamicImage> {
        let face = upright_face(ctx)?;
        let mut rgb = face.image.to_rgb8();
        let classes = FaceParser::global().ok()?.parse(&rgb).ok()?;
        let mask = outline_mask(&face.points, FaceParser::INPUT_SIZE, FaceParser::INPUT_SIZE);
        for (x, y, pixel) in rgb.enumerate_pixels_mut() {
            let class = classes.get_pixel(
                x * classes.width() / FaceParser::INPUT_SIZE,
                y * classes.height() / FaceParser::INPUT_SIZE,
            )[0];
            if mask.get_pixel(x, y)[0] > 0 && is_covered(class, y as f32 > face.nose_y) {
                *pixel = Rgb([pixel[0] / 2 + 127, pixel[1] / 2, pixel[2] / 2]);
            }
        }
        Some(DynamicImage::ImageRgb8(rgb))
    }
}

/// Upright image of a face for the model.
struct UprightFace {
    image: DynamicImage,
    /// Landmarks in this image.
    points: Vec<Point>,
    /// Vertical position of the base of the nose.
    nose_y: f32,
}

/// Whether a pixel inside the face shows something else than the face.
///
/// Hair in the lower part of the face belongs to someone else, since beards are
/// detected as skin.
fn is_covered(class: u8, below_nose: bool) -> bool {
    !is_person(class) || (below_nose && is_hair(class))
}

fn upright_face(ctx: &PipelineContext) -> Option<UprightFace> {
    let resized = ctx.image.as_ref()?;
    let landmarks: &Landmarks = ctx
        .get_computed(computed_keys::LANDMARKS)
        .and_then(|v| v.as_landmarks())?;

    // Use the original image when available, like the alignment
    let (image, to_image): (&DynamicImage, Box<dyn Fn(Point) -> Point>) = match &ctx.source {
        Some((source, region)) => (
            source,
            Box::new(|point| region.to_source(point, resized.width())),
        ),
        None => (resized, Box::new(|point| point)),
    };

    let left_eye = to_image(landmarks.left_eye_center());
    let right_eye = to_image(landmarks.right_eye_center());
    if (right_eye.x - left_eye.x).hypot(right_eye.y - left_eye.y) < 1e-6 {
        return None;
    }
    let transform = calculate_eye_alignment_transform(
        left_eye,
        right_eye,
        FaceParser::INPUT_SIZE,
        &AlignmentConfig {
            eye_distance: EYE_DISTANCE,
        },
    );
    let points: Vec<Point> = landmarks
        .points()
        .iter()
        .map(|point| {
            let point = to_image(*point);
            let (x, y) = transform.transform_point(point.x, point.y);
            Point::new(x, y)
        })
        .collect();

    Some(UprightFace {
        image: apply_affine_transform(image, &transform, FaceParser::INPUT_SIZE),
        nose_y: points[NOSE_BASE].y,
        points,
    })
}

/// Mask of the area inside the points, for an image of the given size.
fn outline_mask(outline: &[Point], width: u32, height: u32) -> GrayImage {
    let input_size = FaceParser::INPUT_SIZE as f32;
    let points: Vec<PixelPoint<i32>> = outline
        .iter()
        .map(|p| {
            PixelPoint::new(
                (p.x * width as f32 / input_size).round() as i32,
                (p.y * height as f32 / input_size).round() as i32,
            )
        })
        .collect();
    let hull = convex_hull(points);

    let mut mask = GrayImage::new(width, height);
    // Polygons need at least 3 distinct points
    if hull.len() > 2 {
        draw_polygon_mut(&mut mask, &hull, Luma([255]));
    }
    mask
}

/// Part of the face that is covered, and area of the mouth relative to the face.
/// The mouths of other people around the face are ignored.
fn visibility(model: &FaceParser, face: &UprightFace) -> Result<(f32, f32)> {
    let classes = model.parse(&face.image.to_rgb8())?;
    let mask = outline_mask(&face.points, classes.width(), classes.height());
    let nose_y = face.nose_y * classes.height() as f32 / FaceParser::INPUT_SIZE as f32;
    Ok(measure(&classes, &mask, nose_y))
}

fn measure(classes: &GrayImage, mask: &GrayImage, nose_y: f32) -> (f32, f32) {
    let (mut face, mut covered, mut mouth) = (0u32, 0u32, 0u32);
    for ((_, y, class), inside) in classes.enumerate_pixels().zip(mask.pixels()) {
        let inside = inside[0] > 0;
        face += u32::from(inside);
        covered += u32::from(inside && is_covered(class[0], y as f32 > nose_y));
        mouth += u32::from(inside && is_mouth(class[0]));
    }
    let face = face.max(1) as f32;
    (covered as f32 / face, mouth as f32 / face)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_measure_ignores_pixels_outside_of_face() {
        // Skin, clothes and lips, then background and the lips of someone else
        let classes = GrayImage::from_raw(5, 1, vec![1, 16, 12, 0, 12]).unwrap();
        let mask = GrayImage::from_raw(5, 1, vec![255, 255, 255, 0, 0]).unwrap();
        let (covered, mouth) = measure(&classes, &mask, 0.0);
        assert!((covered - 1.0 / 3.0).abs() < 1e-6);
        assert!((mouth - 1.0 / 3.0).abs() < 1e-6);
    }

    #[test]
    fn test_hair_covers_only_the_lower_part_of_the_face() {
        // Hair, skin, lips and hair from top to bottom
        let classes = GrayImage::from_raw(1, 4, vec![17, 1, 12, 17]).unwrap();
        let mask = GrayImage::from_pixel(1, 4, Luma([255]));
        let (covered, _) = measure(&classes, &mask, 1.5);
        assert!((covered - 0.25).abs() < 1e-6);
    }

    #[test]
    fn test_outline_mask_scales_to_output() {
        let outline = [
            Point::new(128.0, 128.0),
            Point::new(384.0, 128.0),
            Point::new(384.0, 384.0),
            Point::new(128.0, 384.0),
        ];
        let mask = outline_mask(&outline, 128, 128);
        assert_eq!(mask.get_pixel(64, 64)[0], 255);
        assert_eq!(mask.get_pixel(20, 64)[0], 0);
    }

    #[test]
    fn test_outline_mask_without_area() {
        let mask = outline_mask(&[Point::new(10.0, 10.0); 5], 64, 64);
        assert!(mask.pixels().all(|p| p[0] == 0));
    }
}
