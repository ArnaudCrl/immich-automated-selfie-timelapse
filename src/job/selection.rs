//! Selection of the best photos among those that passed the pipeline.
//!
//! Runs once all photos are processed, so the choice does not depend on
//! the order in which the workers finish.

use crate::config::{BurstConfig, TimeIntervalConfig, TimeRange};
use crate::pipeline::Thumbnail;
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
    /// Quality score between 0 and 1.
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

/// Choose which photos to leave out.
///
/// Copies of the same photo are removed first. Bursts are then reduced to a single photo, and the limit per day/week/month
/// applies to the remaining ones. Favorites come first, then the highest quality.
pub fn reject_extra_photos(
    mut candidates: Vec<Candidate>,
    burst: &BurstConfig,
    interval: &TimeIntervalConfig,
) -> Vec<Rejected> {
    let mut rejected = Vec::new();
    candidates.sort_by(|a, b| (&a.timestamp, &a.asset_id).cmp(&(&b.timestamp, &b.asset_id)));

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
        keep_best(
            buckets.into_values(),
            max_photos,
            "time_interval",
            &mut rejected,
        );
    }

    rejected
}

/// Keep a single version of each photo and move the others to `rejected`.
///
/// Expects photos sorted by time. The oldest version is kept, since copies often get the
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
            quality,
            thumbnail: None,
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
        let rejected = reject_extra_photos(issue_40_photos(), &burst(true), &interval(false, 1));
        assert_eq!(
            rejected_ids(&rejected),
            [("1", "burst"), ("3", "burst"), ("4", "burst")]
        );
    }

    #[test]
    fn test_daily_limit_applies_after_burst() {
        let rejected = reject_extra_photos(issue_40_photos(), &burst(true), &interval(true, 1));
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
        let rejected = reject_extra_photos(photos, &burst(false), &interval(true, 1));
        assert!(rejected.iter().all(|r| r.candidate.asset_id != "4"));
        assert_eq!(rejected.len(), 4);
    }

    #[test]
    fn test_limit_is_per_day() {
        let photos = vec![
            photo("a", "2024-01-01T12:00:00.000Z", 0.5),
            photo("b", "2024-01-02T12:00:00.000Z", 0.1),
        ];
        assert!(reject_extra_photos(photos, &burst(true), &interval(true, 1)).is_empty());
    }

    #[test]
    fn test_nothing_rejected_when_disabled() {
        assert!(
            reject_extra_photos(issue_40_photos(), &burst(false), &interval(false, 1)).is_empty()
        );
    }

    #[test]
    fn test_invalid_timestamps_are_not_bursts() {
        let photos = vec![photo("a", "a", 0.5), photo("b", "b", 0.5)];
        assert!(reject_extra_photos(photos, &burst(true), &interval(false, 1)).is_empty());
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

        let rejected = reject_extra_photos(photos.clone(), &burst(false), &interval(false, 1));
        assert_eq!(rejected_ids(&rejected), [("copy", "duplicate")]);

        // The favorite status of the copy is not lost
        let rejected = reject_extra_photos(photos, &burst(false), &interval(true, 1));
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
