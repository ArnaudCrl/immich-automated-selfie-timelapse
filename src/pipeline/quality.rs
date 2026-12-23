//! Quality score used to choose the best photos of a person.

use super::traits::{computed_keys, PipelineContext};
use crate::config::ProcessingConfig;

/// Sharpness giving half of the maximum sharpness score.
const HALF_SHARPNESS: f32 = 300.0;
/// Head rotation, in degrees, for which the pose score reaches 0 with the default limits.
const MAX_POSE_ANGLE: f32 = 30.0;
/// Eye closure for which the eye score reaches 0 with the default limit.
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
    /// The head can turn more and the eyes can be more closed before lowering the score when
    /// `limits` are higher than the default ones, since these photos were explicitly allowed.
    ///
    /// This is a weighted geometric mean: unlike with an average, a photo that is bad in one
    /// way gets a low score even if the rest is good. Missing measures are left out, which is
    /// fine since all the photos of a job go through the same steps.
    pub fn score(&self, neutral_pitch: f32, limits: &ProcessingConfig) -> f32 {
        let max_yaw = (2.0 * limits.head_pose.max_yaw).max(MAX_POSE_ANGLE);
        let max_pitch = limits.head_pose.max_pitch.max(MAX_POSE_ANGLE);
        let pose = self
            .pose
            .map(|(yaw, pitch)| 1.0 - (yaw / max_yaw).hypot((pitch - neutral_pitch) / max_pitch));
        let sharpness = self.sharpness.map(|v| v / (v + HALF_SHARPNESS));

        let max_closed = (1.5 * limits.eye_filter.max_closed).max(MAX_EYES_CLOSED);
        let eyes = self.eyes_closed.map(|v| 1.0 - v / max_closed);

        let (mut sum, mut total_weight) = (0.0, 0.0);
        for (part, weight) in [(pose, 2.0), (sharpness, 1.0), (eyes, 1.0)] {
            if let Some(part) = part {
                sum += weight * part.clamp(MIN_PART, 1.0).ln();
                total_weight += weight;
            }
        }
        // Without any measure, there is no reason to reject the photo
        if total_weight == 0.0 {
            return 1.0;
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

    fn score(metrics: &QualityMetrics, neutral_pitch: f32) -> f32 {
        metrics.score(neutral_pitch, &ProcessingConfig::default())
    }

    #[test]
    fn test_better_photos_score_higher() {
        let good = score(&metrics(500.0, 5.0, 0.0, 0.1), 0.0);
        assert!(good > score(&metrics(100.0, 5.0, 0.0, 0.1), 0.0));
        assert!(good > score(&metrics(500.0, 15.0, 0.0, 0.1), 0.0));
        assert!(good > score(&metrics(500.0, 5.0, 0.0, 0.4), 0.0));
        assert!((0.0..=1.0).contains(&good));
    }

    #[test]
    fn test_pitch_is_relative_to_neutral_pitch() {
        let photo = metrics(500.0, 0.0, -10.0, 0.1);
        assert!(score(&photo, -10.0) > score(&photo, 0.0));
    }

    #[test]
    fn test_higher_limits_allow_more_rotation() {
        let photo = metrics(500.0, 25.0, 0.0, 0.1);
        let mut limits = ProcessingConfig::default();
        limits.head_pose.max_yaw = 45.0;
        assert!(score(&photo, 0.0) < 0.45);
        assert!(photo.score(0.0, &limits) > 0.6);
    }

    #[test]
    fn test_higher_limit_allows_more_closed_eyes() {
        let photo = metrics(500.0, 6.0, 0.0, 0.6);
        let mut limits = ProcessingConfig::default();
        limits.eye_filter.max_closed = 0.7;
        assert!(score(&photo, 0.0) < 0.45);
        assert!(photo.score(0.0, &limits) > 0.6);
    }

    #[test]
    fn test_missing_measures() {
        assert_eq!(score(&QualityMetrics::default(), 0.0), 1.0);
        let only_eyes = QualityMetrics {
            eyes_closed: Some(MAX_EYES_CLOSED / 2.0),
            ..Default::default()
        };
        assert!((score(&only_eyes, 0.0) - 0.5).abs() < 1e-6);
    }
}
