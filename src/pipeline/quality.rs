//! Quality score used to choose the best photos of a person.

use super::traits::{computed_keys, PipelineContext};

/// Sharpness giving half of the maximum sharpness score.
const HALF_SHARPNESS: f32 = 300.0;
/// Head rotation, in degrees, for which the pose score reaches 0.
const MAX_POSE_ANGLE: f32 = 30.0;
/// Eye closure for which the eye score reaches 0.
const MAX_EYES_CLOSED: f32 = 0.55;
/// Lowest value of each part of the score. Avoids a null score because of a single
/// measure, so that the worst photos can still be compared.
const MIN_PART: f32 = 0.05;

/// Measures of a processed photo. Those of disabled steps are missing.
#[derive(Debug, Clone, Default)]
pub struct QualityMetrics {
    pub sharpness: Option<f32>,
    /// Yaw and pitch of the head, in degrees.
    pub pose: Option<(f32, f32)>,
    /// How closed the eyes are, from 0 to 1.
    pub eyes_closed: Option<f32>,
}

impl QualityMetrics {
    pub fn from_context(ctx: &PipelineContext) -> Self {
        let float = |key| {
            ctx.get_computed(key)
                .and_then(|v| v.as_float())
                .filter(|v| v.is_finite())
        };
        Self {
            sharpness: float(computed_keys::BLUR_METRIC),
            pose: ctx
                .get_computed(computed_keys::HEAD_POSE)
                .and_then(|v| v.as_head_pose())
                .map(|pose| (pose.yaw, pose.pitch)),
            eyes_closed: float(computed_keys::EYES_CLOSED),
        }
    }

    /// Score between 0 and 1, where `neutral_pitch` is the usual pitch of the person.
    ///
    /// This is a weighted geometric mean: unlike with an average, a photo that is bad in one
    /// way gets a low score even if the rest is good. Missing measures are left out, which is
    /// fine since all the photos of a job go through the same steps.
    pub fn score(&self, neutral_pitch: f32) -> f32 {
        let pose = self
            .pose
            .map(|(yaw, pitch)| 1.0 - yaw.hypot(pitch - neutral_pitch) / MAX_POSE_ANGLE);
        let sharpness = self.sharpness.map(|v| v / (v + HALF_SHARPNESS));

        let eyes = self.eyes_closed.map(|v| 1.0 - v / MAX_EYES_CLOSED);

        let (mut sum, mut total_weight) = (0.0, 0.0);
        for (part, weight) in [(pose, 2.0), (sharpness, 1.0), (eyes, 1.0)] {
            if let Some(part) = part {
                sum += weight * part.clamp(MIN_PART, 1.0).ln();
                total_weight += weight;
            }
        }
        if total_weight == 0.0 {
            return 0.0;
        }
        (sum / total_weight).exp()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(sharpness: f32, yaw: f32, pitch: f32, eyes_closed: f32) -> QualityMetrics {
        QualityMetrics {
            sharpness: Some(sharpness),
            pose: Some((yaw, pitch)),
            eyes_closed: Some(eyes_closed),
        }
    }

    #[test]
    fn test_better_photos_score_higher() {
        let good = metrics(500.0, 5.0, 0.0, 0.1).score(0.0);
        assert!(good > metrics(100.0, 5.0, 0.0, 0.1).score(0.0));
        assert!(good > metrics(500.0, 15.0, 0.0, 0.1).score(0.0));
        assert!(good > metrics(500.0, 5.0, 0.0, 0.4).score(0.0));
        assert!((0.0..=1.0).contains(&good));
    }

    #[test]
    fn test_pitch_is_relative_to_neutral_pitch() {
        let photo = metrics(500.0, 0.0, -10.0, 0.1);
        assert!(photo.score(-10.0) > photo.score(0.0));
    }

    #[test]
    fn test_missing_measures() {
        assert_eq!(QualityMetrics::default().score(0.0), 0.0);
        let only_eyes = QualityMetrics {
            eyes_closed: Some(MAX_EYES_CLOSED / 2.0),
            ..Default::default()
        };
        assert!((only_eyes.score(0.0) - 0.5).abs() < 1e-6);
    }
}
