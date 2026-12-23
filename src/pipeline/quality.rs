//! Quality score used to choose between photos taken around the same time.

use super::traits::{computed_keys, PipelineContext};

/// Sharpness giving half of the maximum sharpness score.
const HALF_SHARPNESS: f32 = 300.0;
/// Combined yaw and pitch, in degrees, for which the pose score reaches 0.
const MAX_POSE_ANGLE: f32 = 60.0;
/// Eye aspect ratio of wide open eyes.
const OPEN_EYES_RATIO: f32 = 0.3;

/// Score a processed photo between 0 and 1, from the values computed by the pipeline.
///
/// This is the average of the sharpness, head pose, eye openness and face resolution
/// scores. Values that were not computed (disabled steps) are left out, which is fine
/// since all the photos of a job go through the same steps.
pub fn quality_score(ctx: &PipelineContext) -> f32 {
    let float = |key| ctx.get_computed(key).and_then(|v| v.as_float());

    let sharpness = float(computed_keys::BLUR_METRIC).map(|v| v / (v + HALF_SHARPNESS));
    let pose = ctx
        .get_computed(computed_keys::HEAD_POSE)
        .and_then(|v| v.as_head_pose())
        .map(|p| 1.0 - (p.yaw.abs() + p.pitch.abs()) / MAX_POSE_ANGLE);
    let eyes = ctx
        .get_computed(computed_keys::LANDMARKS)
        .and_then(|v| v.as_landmarks())
        .map(|l| {
            let ear = l.eye_aspect_ratio();
            ear.left.min(ear.right) / OPEN_EYES_RATIO
        });
    // A scale above 1 means that the face had to be enlarged
    let resolution = float(computed_keys::CROP_SCALE).map(|scale| 1.0 / scale);

    let scores: Vec<f32> = [sharpness, pose, eyes, resolution]
        .into_iter()
        .flatten()
        .filter(|score| score.is_finite())
        .map(|score| score.clamp(0.0, 1.0))
        .collect();
    if scores.is_empty() {
        return 0.0;
    }
    scores.iter().sum::<f32>() / scores.len() as f32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::immich_api::FaceData;
    use crate::pipeline::{ComputedValue, HeadPose};

    fn score(sharpness: f32, yaw: f32) -> f32 {
        let face_data = FaceData {
            bounding_box_x1: 0.0,
            bounding_box_y1: 0.0,
            bounding_box_x2: 10.0,
            bounding_box_y2: 10.0,
            image_width: 10,
            image_height: 10,
        };
        let mut ctx = PipelineContext::new("id".to_string(), "2024-01-01".to_string(), face_data);
        assert_eq!(quality_score(&ctx), 0.0);

        ctx.set_computed(computed_keys::BLUR_METRIC, ComputedValue::Float(sharpness));
        let pose = HeadPose {
            yaw,
            pitch: 0.0,
            roll: 0.0,
        };
        ctx.set_computed(computed_keys::HEAD_POSE, ComputedValue::HeadPose(pose));
        quality_score(&ctx)
    }

    #[test]
    fn test_prefers_sharp_and_frontal_photos() {
        assert!(score(500.0, 0.0) > score(100.0, 0.0));
        assert!(score(500.0, 0.0) > score(500.0, 15.0));
        assert!((0.0..=1.0).contains(&score(1e9, 90.0)));
    }
}
