//! Selection of the best photos among those that passed the pipeline.
//!
//! Runs once all photos are processed, so the choice does not depend on
//! the order in which the workers finish.

use crate::config::{BurstConfig, ProcessingConfig, QualityConfig, TimeIntervalConfig, TimeRange};
use crate::pipeline::{QualityMetrics, Thumbnail};
use chrono::{DateTime, NaiveDate};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::PathBuf;

/// A processed photo that may be kept in the timelapse.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub asset_id: String,
    pub timestamp: String,
    pub path: PathBuf,
    /// Marked as favorite in Immich.
    pub favorite: bool,
    pub metrics: QualityMetrics,
    /// Quality score between 0 and 1, set by `score_photos`.
    pub quality: f32,
    /// Tiny version of the photo, to recognize copies.
    pub thumbnail: Option<Thumbnail>,
}

/// A photo that was not selected, with the skip reason.
#[derive(Debug)]
pub struct Rejected {
    pub candidate: Candidate,
    pub reason: &'static str,
}

/// Number of photos needed to estimate the usual pitch of a person.
const MIN_PHOTOS_FOR_PITCH: usize = 10;

/// Compute the quality score of each photo.
///
/// The pitch is compared to the usual one of the person, which depends on the shape
/// of the face and is often a few degrees away from 0.
pub fn score_photos(candidates: &mut [Candidate], limits: &ProcessingConfig) {
    let mut pitches: Vec<f32> = candidates
        .iter()
        .filter_map(|c| c.metrics.pose.map(|(_, pitch)| pitch))
        .collect();
    let neutral_pitch = if pitches.len() >= MIN_PHOTOS_FOR_PITCH {
        pitches.sort_by(f32::total_cmp);
        pitches[pitches.len() / 2]
    } else {
        0.0
    };
    for candidate in candidates {
        candidate.quality = candidate.metrics.score(neutral_pitch, limits);
    }
}

/// Choose which photos to leave out.
///
/// Copies of the same photo are removed first. Bursts are then reduced to a single photo,
/// the limit per day/week/month applies, and photos with a low quality are removed from
/// the remaining ones. Favorites come first, then the highest quality.
pub fn reject_extra_photos(
    mut candidates: Vec<Candidate>,
    quality: &QualityConfig,
    burst: &BurstConfig,
    interval: &TimeIntervalConfig,
) -> Vec<Rejected> {
    let mut rejected = Vec::new();
    // The sharpest photo comes first among those with the same date, to keep the best copy
    let sharpness = |c: &Candidate| c.metrics.sharpness.unwrap_or(0.0);
    candidates.sort_by(|a, b| {
        a.timestamp
            .cmp(&b.timestamp)
            .then(sharpness(b).total_cmp(&sharpness(a)))
            .then_with(|| a.asset_id.cmp(&b.asset_id))
    });

    candidates = remove_copies(candidates, &mut rejected);

    if burst.enabled {
        let window_ms = i64::from(burst.window_secs) * 1000;
        let groups = group_bursts(candidates, window_ms);
        candidates = keep_best(groups, 1, "burst", &mut rejected);
    }

    if interval.enabled {
        let mut buckets: HashMap<String, Vec<Candidate>> = HashMap::new();
        for candidate in candidates {
            buckets
                .entry(bucket_key(&candidate.timestamp, interval.time_range))
                .or_default()
                .push(candidate);
        }
        let max_photos = interval.max_photos as usize;
        candidates = keep_best(
            buckets.into_values(),
            max_photos,
            "time_interval",
            &mut rejected,
        );
    }

    // Last, so that the photos kept for each year are not removed by the other limits
    if quality.enabled {
        remove_low_quality(candidates, quality, &mut rejected);
    }

    rejected
}

/// Keep a single version of each photo and move the others to `rejected`.
/// It gets the highest quality of all versions, so that a bad copy does not remove a good photo.
///
/// The first version is kept. Expects photos sorted by time: the oldest one is the best, since copies often get the
/// date they were shared or saved instead of the date the photo was taken.
fn remove_copies(candidates: Vec<Candidate>, rejected: &mut Vec<Rejected>) -> Vec<Candidate> {
    let mut kept: Vec<Candidate> = Vec::new();
    for candidate in candidates {
        let original = kept
            .iter_mut()
            .find(|k| match (&k.thumbnail, &candidate.thumbnail) {
                (Some(a), Some(b)) => a.is_copy_of(b),
                _ => false,
            });
        match original {
            Some(original) => {
                original.favorite |= candidate.favorite;
                original.quality = original.quality.max(candidate.quality);
                rejected.push(Rejected {
                    candidate,
                    reason: "duplicate",
                });
            }
            None => kept.push(candidate),
        }
    }
    kept
}

/// Move photos with a low score to `rejected`, except favorites and the best photos of
/// each year, so that years with few photos are not emptied.
fn remove_low_quality(
    candidates: Vec<Candidate>,
    config: &QualityConfig,
    rejected: &mut Vec<Rejected>,
) {
    let mut years: HashMap<String, Vec<Candidate>> = HashMap::new();
    for candidate in candidates {
        let year = candidate.timestamp.get(..4).unwrap_or_default().to_string();
        years.entry(year).or_default().push(candidate);
    }

    for mut year in years.into_values() {
        year.sort_by(best_first);
        for (rank, candidate) in year.into_iter().enumerate() {
            let keep = candidate.favorite
                || candidate.quality >= config.min_score
                || rank < config.min_per_year as usize;
            if !keep {
                rejected.push(Rejected {
                    candidate,
                    reason: "low_quality",
                });
            }
        }
    }
}

/// Keep the `max` best photos of each group and move the others to `rejected`.
fn keep_best(
    groups: impl IntoIterator<Item = Vec<Candidate>>,
    max: usize,
    reason: &'static str,
    rejected: &mut Vec<Rejected>,
) -> Vec<Candidate> {
    let mut kept = Vec::new();
    for mut group in groups {
        group.sort_by(best_first);
        let extra = group.split_off(max.min(group.len()));
        kept.append(&mut group);
        rejected.extend(
            extra
                .into_iter()
                .map(|candidate| Rejected { candidate, reason }),
        );
    }
    kept
}

fn best_first(a: &Candidate, b: &Candidate) -> Ordering {
    b.favorite
        .cmp(&a.favorite)
        .then(b.quality.total_cmp(&a.quality))
        .then_with(|| a.timestamp.cmp(&b.timestamp))
        .then_with(|| a.asset_id.cmp(&b.asset_id))
}

/// Group photos taken less than `window_ms` after the first photo of the group.
/// Expects photos sorted by time. Photos without a valid time are left alone.
fn group_bursts(candidates: Vec<Candidate>, window_ms: i64) -> Vec<Vec<Candidate>> {
    let mut groups: Vec<Vec<Candidate>> = Vec::new();
    let mut group_start: Option<i64> = None;

    for candidate in candidates {
        let time = DateTime::parse_from_rfc3339(&candidate.timestamp)
            .ok()
            .map(|t| t.timestamp_millis());
        match (group_start, time, groups.last_mut()) {
            (Some(start), Some(time), Some(group)) if time - start < window_ms => {
                group.push(candidate);
            }
            _ => {
                group_start = time;
                groups.push(vec![candidate]);
            }
        }
    }
    groups
}

/// Compute the day/week/month a timestamp belongs to.
fn bucket_key(timestamp: &str, time_range: TimeRange) -> String {
    // Parse date from ISO 8601 timestamp (e.g. "2024-01-15" or "2024-01-15T12:34:56Z")
    let date_str = timestamp.get(..10).unwrap_or(timestamp);
    let date = NaiveDate::parse_from_str(date_str, "%Y-%m-%d").unwrap_or_default();

    let format = match time_range {
        TimeRange::Day => "%Y-%m-%d",
        TimeRange::Week => "%G-W%V",
        TimeRange::Month => "%Y-%m",
    };
    date.format(format).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn photo(id: &str, timestamp: &str, quality: f32) -> Candidate {
        Candidate {
            asset_id: id.to_string(),
            timestamp: timestamp.to_string(),
            path: PathBuf::from(id),
            favorite: false,
            metrics: QualityMetrics::default(),
            quality,
            thumbnail: None,
        }
    }

    fn quality(enabled: bool) -> QualityConfig {
        QualityConfig {
            enabled,
            min_score: 0.5,
            min_per_year: 2,
        }
    }

    fn burst(enabled: bool) -> BurstConfig {
        BurstConfig {
            enabled,
            window_secs: 5,
        }
    }

    fn interval(enabled: bool, max_photos: u32) -> TimeIntervalConfig {
        TimeIntervalConfig {
            enabled,
            max_photos,
            time_range: TimeRange::Day,
        }
    }

    fn rejected_ids(rejected: &[Rejected]) -> Vec<(&str, &str)> {
        let mut ids: Vec<_> = rejected
            .iter()
            .map(|r| (r.candidate.asset_id.as_str(), r.reason))
            .collect();
        ids.sort();
        ids
    }

    /// Example given in issue #40.
    fn issue_40_photos() -> Vec<Candidate> {
        vec![
            photo("5", "2024-01-01T12:00:20.000Z", 0.88),
            photo("1", "2024-01-01T12:00:00.000Z", 0.82),
            photo("4", "2024-01-01T12:00:18.000Z", 0.65),
            photo("2", "2024-01-01T12:00:02.000Z", 0.91),
            photo("3", "2024-01-01T12:00:04.000Z", 0.77),
        ]
    }

    #[test]
    fn test_burst_keeps_best_photo() {
        let rejected = reject_extra_photos(
            issue_40_photos(),
            &quality(false),
            &burst(true),
            &interval(false, 1),
        );
        assert_eq!(
            rejected_ids(&rejected),
            [("1", "burst"), ("3", "burst"), ("4", "burst")]
        );
    }

    #[test]
    fn test_daily_limit_applies_after_burst() {
        let rejected = reject_extra_photos(
            issue_40_photos(),
            &quality(false),
            &burst(true),
            &interval(true, 1),
        );
        assert_eq!(
            rejected_ids(&rejected),
            [
                ("1", "burst"),
                ("3", "burst"),
                ("4", "burst"),
                ("5", "time_interval")
            ]
        );
    }

    #[test]
    fn test_favorite_wins_over_quality() {
        let mut photos = issue_40_photos();
        photos[2].favorite = true;
        let rejected =
            reject_extra_photos(photos, &quality(false), &burst(false), &interval(true, 1));
        assert!(rejected.iter().all(|r| r.candidate.asset_id != "4"));
        assert_eq!(rejected.len(), 4);
    }

    #[test]
    fn test_limit_is_per_day() {
        let photos = vec![
            photo("a", "2024-01-01T12:00:00.000Z", 0.5),
            photo("b", "2024-01-02T12:00:00.000Z", 0.1),
        ];
        assert!(
            reject_extra_photos(photos, &quality(false), &burst(true), &interval(true, 1))
                .is_empty()
        );
    }

    #[test]
    fn test_nothing_rejected_when_disabled() {
        assert!(reject_extra_photos(
            issue_40_photos(),
            &quality(false),
            &burst(false),
            &interval(false, 1)
        )
        .is_empty());
    }

    #[test]
    fn test_invalid_timestamps_are_not_bursts() {
        let photos = vec![photo("a", "a", 0.5), photo("b", "b", 0.5)];
        assert!(
            reject_extra_photos(photos, &quality(false), &burst(true), &interval(false, 1))
                .is_empty()
        );
    }

    #[test]
    fn test_low_quality_keeps_best_photos_of_each_year() {
        let mut photos = vec![
            photo("a1", "2004-01-01T12:00:00.000Z", 0.1),
            photo("a2", "2004-01-02T12:00:00.000Z", 0.2),
            photo("b1", "2005-01-01T12:00:00.000Z", 0.9),
            photo("b2", "2005-01-02T12:00:00.000Z", 0.6),
            photo("b3", "2005-01-03T12:00:00.000Z", 0.4),
            photo("b4", "2005-01-04T12:00:00.000Z", 0.3),
        ];
        photos[5].favorite = true;
        let rejected =
            reject_extra_photos(photos, &quality(true), &burst(false), &interval(false, 1));
        assert_eq!(rejected_ids(&rejected), [("b3", "low_quality")]);
    }

    #[test]
    fn test_daily_limit_does_not_reduce_the_photos_kept_each_year() {
        // The best photos of the year are from the same day
        let photos = vec![
            photo("a", "2004-01-01T12:00:00.000Z", 0.4),
            photo("b", "2004-01-01T13:00:00.000Z", 0.3),
            photo("c", "2004-02-01T12:00:00.000Z", 0.2),
            photo("d", "2004-03-01T12:00:00.000Z", 0.1),
        ];
        let rejected =
            reject_extra_photos(photos, &quality(true), &burst(false), &interval(true, 1));
        assert_eq!(
            rejected_ids(&rejected),
            [("b", "time_interval"), ("d", "low_quality")]
        );
    }

    #[test]
    fn test_sharpest_copy_is_kept_when_dates_are_equal() {
        let mut photos = vec![
            photo("a", "2024-01-01T12:00:00.000Z", 0.5),
            photo("b", "2024-01-01T12:00:00.000Z", 0.5),
        ];
        for (photo, sharpness) in photos.iter_mut().zip([100.0, 400.0]) {
            photo.metrics.sharpness = Some(sharpness);
            let image = image::GrayImage::from_fn(64, 64, |x, y| image::Luma([(x * 3 + y) as u8]));
            photo.thumbnail = Some(Thumbnail::new(&image.into()));
        }
        let rejected =
            reject_extra_photos(photos, &quality(false), &burst(false), &interval(false, 1));
        assert_eq!(rejected_ids(&rejected), [("a", "duplicate")]);
    }

    #[test]
    fn test_oldest_copy_gets_the_quality_of_the_best_one() {
        let mut photos = vec![
            photo("old", "2024-01-01T12:00:00.000Z", 0.3),
            photo("sharp", "2024-01-02T12:00:00.000Z", 0.7),
        ];
        for photo in &mut photos {
            let image = image::GrayImage::from_fn(64, 64, |x, y| image::Luma([(x * 3 + y) as u8]));
            photo.thumbnail = Some(Thumbnail::new(&image.into()));
        }
        let config = QualityConfig {
            min_per_year: 0,
            ..quality(true)
        };
        let rejected = reject_extra_photos(photos, &config, &burst(false), &interval(false, 1));
        assert_eq!(rejected_ids(&rejected), [("sharp", "duplicate")]);
    }

    #[test]
    fn test_score_uses_the_usual_pitch() {
        let mut photos: Vec<Candidate> = (0..10)
            .map(|i| {
                let mut photo = photo(&i.to_string(), "2024-01-01T12:00:00.000Z", 0.0);
                photo.metrics.pose = Some((0.0, if i == 0 { 5.0 } else { -10.0 }));
                photo
            })
            .collect();
        score_photos(&mut photos, &ProcessingConfig::default());
        assert!((photos[1].quality - 1.0).abs() < 1e-6);
        assert!((photos[0].quality - 0.5).abs() < 1e-6);

        // Not enough photos to know the usual pitch
        score_photos(&mut photos[..5], &ProcessingConfig::default());
        assert!(photos[1].quality < photos[0].quality);
    }

    #[test]
    fn test_oldest_copy_is_kept() {
        let gradient = |scale: u32| {
            let image = image::GrayImage::from_fn(64, 64, |x, y| {
                image::Luma([((x * scale + y) % 256) as u8])
            });
            Some(Thumbnail::new(&image.into()))
        };
        let mut photos = vec![
            photo("copy", "2024-06-29T12:00:00.000Z", 0.9),
            photo("original", "2008-07-09T12:00:00.000Z", 0.5),
            photo("other", "2008-07-09T12:00:00.000Z", 0.4),
        ];
        photos[0].thumbnail = gradient(3);
        photos[0].favorite = true;
        photos[1].thumbnail = gradient(3);
        photos[2].thumbnail = gradient(1);

        let rejected = reject_extra_photos(
            photos.clone(),
            &quality(false),
            &burst(false),
            &interval(false, 1),
        );
        assert_eq!(rejected_ids(&rejected), [("copy", "duplicate")]);

        // The favorite status of the copy is not lost
        let rejected =
            reject_extra_photos(photos, &quality(false), &burst(false), &interval(true, 1));
        assert_eq!(
            rejected_ids(&rejected),
            [("copy", "duplicate"), ("other", "time_interval")]
        );
    }

    #[test]
    fn test_week_key_uses_iso_year() {
        assert_eq!(bucket_key("2024-12-30", TimeRange::Week), "2025-W01");
    }
}
