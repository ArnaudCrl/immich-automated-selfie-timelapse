//! Single asset processing logic.
//!
//! Contains the logic for processing individual images through the pipeline,
//! including downloading, running the pipeline, and saving results.

use crate::config::Config;
use crate::immich_api::{Asset, FaceData, ImmichClient};
use crate::pipeline::{Pipeline, PipelineContext, PipelineResult};
use crate::web::AtomicSkipStats;

use super::TimeIntervalTracker;

use bytes::Bytes;
use image::codecs::jpeg::JpegEncoder;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Output directories for a processing job.
#[derive(Debug, Clone)]
pub struct OutputDirs {
    /// Directory for final processed images (used for video)
    pub images: PathBuf,
    /// Path for output video
    pub video: PathBuf,
    /// Optional debug directories for visualizing processing stages.
    pub debug: Option<DebugDirs>,
}

/// Debug output base directory for visualizing processing stages.
/// Subdirectories are created on-demand by the pipeline for each step:
/// - `{step_id}/passed/` - Images that passed the step
/// - `{step_id}/failed/` - Images that failed/skipped at the step
#[derive(Debug, Clone)]
pub struct DebugDirs {
    /// Base directory for debug output (e.g., `output/PersonName/debug`)
    pub base: PathBuf,
}

/// Result of processing a single asset.
///
/// Fields are kept for debugging/logging purposes even if not currently read.
#[derive(Debug)]
#[allow(dead_code)]
pub enum AssetProcessResult {
    /// Successfully processed.
    Success { asset_id: String },
    /// Skipped for some reason.
    Skipped { asset_id: String, reason: String },
    /// Error during processing.
    Error { asset_id: String, error: String },
    /// Cancelled by user.
    Cancelled { asset_id: String },
}

/// Quality of the saved frames. They are compressed again when the video is encoded,
/// so this is higher than the default (75) to avoid accumulating artifacts.
const JPEG_QUALITY: u8 = 95;

/// Timestamp used for sorting, naming, date overlay and time interval limits.
///
/// Prefers the local time where the photo was taken: `file_created_at` is in UTC,
/// which gives the wrong day for photos taken around midnight.
fn asset_timestamp(asset: &Asset) -> String {
    asset
        .local_date_time
        .as_ref()
        .or(asset.file_created_at.as_ref())
        .unwrap_or(&asset.id)
        .clone()
}

/// Process a single asset using the pipeline.
///
/// This function handles:
/// 1. Downloading the image from Immich
/// 2. Running it through the processing pipeline
/// 3. Saving the result to disk
#[allow(clippy::too_many_arguments)]
pub async fn process_single_asset(
    client: &ImmichClient,
    config: &Config,
    asset: &Asset,
    face_data: &FaceData,
    output_dirs: &OutputDirs,
    cancel_token: &CancellationToken,
    skip_stats: &Arc<AtomicSkipStats>,
    pipeline: &Pipeline,
    time_interval: Option<&Arc<TimeIntervalTracker>>,
) -> AssetProcessResult {
    let asset_id = &asset.id;

    let timestamp = asset_timestamp(asset);

    // Create pipeline context
    let mut ctx = PipelineContext::new(asset_id.clone(), timestamp.clone(), face_data.clone());

    // Early check: skip if the time slot is already full (avoids wasting processing time)
    if let Some(tracker) = time_interval {
        if tracker.is_full(&timestamp) {
            tracing::debug!(
                "Asset {} skipped early: time slot already full (timestamp: {})",
                asset_id,
                timestamp
            );
            skip_stats.increment("time_interval");
            return AssetProcessResult::Skipped {
                asset_id: asset_id.clone(),
                reason: "Time interval too short".to_string(),
            };
        }
    }

    // Check before download (potentially slow)
    if cancel_token.is_cancelled() {
        return AssetProcessResult::Cancelled {
            asset_id: asset_id.clone(),
        };
    }

    // Download image (preview or original based on config)
    let download_result = if config.processing.use_preview {
        client.download_asset_preview(asset_id).await
    } else {
        client.download_asset(asset_id).await
    };
    let image_bytes: Bytes = match download_result {
        Ok(bytes) => bytes,
        Err(e) => {
            skip_stats.increment("download_failed");
            return AssetProcessResult::Error {
                asset_id: asset_id.clone(),
                error: e.to_string(),
            };
        }
    };

    // Set raw bytes on context
    ctx = ctx.with_bytes(image_bytes);

    // Determine debug directory
    let debug_dir = output_dirs.debug.as_ref().map(|d| d.base.clone());

    // Execute the pipeline
    let result = pipeline
        .execute(ctx, config, cancel_token, skip_stats, debug_dir.as_ref())
        .await;

    match result {
        PipelineResult::Success {
            image,
            asset_id,
            timestamp,
            ..
        } => {
            // Check photo limit before saving
            if let Some(tracker) = time_interval {
                if !tracker.try_claim(&timestamp) {
                    tracing::debug!(
                        "Asset {} skipped: time interval too short (timestamp: {})",
                        asset_id,
                        timestamp
                    );
                    skip_stats.increment("time_interval");
                    return AssetProcessResult::Skipped {
                        asset_id,
                        reason: "Time interval too short".to_string(),
                    };
                }
            }

            // Sanitize timestamp for filename
            let safe_timestamp: String = timestamp
                .chars()
                .map(|c| {
                    if c.is_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();

            let filename = format!("{}_{}.jpg", safe_timestamp, asset_id);
            let output_path = output_dirs.images.join(&filename);

            // Encode image in a blocking task (CPU-bound JPEG compression)
            let encoded = tokio::task::spawn_blocking(move || {
                let mut buffer = Cursor::new(Vec::new());
                image
                    .write_with_encoder(JpegEncoder::new_with_quality(&mut buffer, JPEG_QUALITY))
                    .map(|_| buffer.into_inner())
            })
            .await;

            let jpeg_bytes = match encoded {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(e)) => {
                    return AssetProcessResult::Error {
                        asset_id,
                        error: format!("Failed to encode image: {}", e),
                    };
                }
                Err(e) => {
                    return AssetProcessResult::Error {
                        asset_id,
                        error: format!("Image encoding task panicked: {}", e),
                    };
                }
            };

            if let Err(e) = tokio::fs::write(&output_path, jpeg_bytes).await {
                return AssetProcessResult::Error {
                    asset_id,
                    error: format!("Failed to save image: {}", e),
                };
            }

            skip_stats.increment_kept();
            AssetProcessResult::Success { asset_id }
        }
        PipelineResult::Skipped {
            asset_id, reason, ..
        } => AssetProcessResult::Skipped { asset_id, reason },
        PipelineResult::Error { asset_id, error } => AssetProcessResult::Error { asset_id, error },
        PipelineResult::Cancelled { asset_id } => AssetProcessResult::Cancelled { asset_id },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_asset_timestamp_prefers_local_time() {
        let mut asset = Asset {
            id: "id".to_string(),
            device_asset_id: None,
            original_file_name: None,
            file_created_at: Some("2024-01-01T23:30:00.000Z".to_string()),
            local_date_time: Some("2024-01-02T00:30:00.000Z".to_string()),
        };
        assert_eq!(asset_timestamp(&asset), "2024-01-02T00:30:00.000Z");

        asset.local_date_time = None;
        assert_eq!(asset_timestamp(&asset), "2024-01-01T23:30:00.000Z");
    }
}
