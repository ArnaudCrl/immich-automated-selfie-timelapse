//! ML model wrappers for face processing.
//!
//! This module provides wrappers for machine learning models used in the
//! face processing pipeline.

pub mod dlib_landmarks;
pub mod dmhead;
pub mod sunglasses;

pub use dlib_landmarks::DlibLandmarks;
pub use dmhead::DMHeadModel;
pub use sunglasses::SunglassesModel;

use crate::error::{Error, Result};
use ort::session::{builder::GraphOptimizationLevel, Session};
use std::path::Path;

/// Load an ONNX model.
fn load_session(path: &Path) -> Result<Session> {
    Session::builder()
        .and_then(|builder| builder.with_optimization_level(GraphOptimizationLevel::Level3))
        .and_then(|builder| builder.commit_from_file(path))
        .map_err(|e| {
            Error::Model(format!(
                "Failed to load model from {}: {}",
                path.display(),
                e
            ))
        })
}
