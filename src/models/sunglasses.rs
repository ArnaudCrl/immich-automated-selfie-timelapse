//! SGC sunglasses classifier wrapper.
//!
//! Model source: https://github.com/PINTO0309/SGC (MIT)
//! Input: 48x48 RGB image of the head, scaled to [0, 1]
//! Output: probability that the person is wearing sunglasses

use crate::error::{Error, Result};
use crate::models::load_session;
use image::{imageops::FilterType, DynamicImage};
use ort::session::Session;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

/// Global model instance, loaded lazily on first use.
static SUNGLASSES_MODEL: OnceLock<Result<SunglassesModel>> = OnceLock::new();

/// ONNX model detecting sunglasses.
pub struct SunglassesModel {
    session: Mutex<Session>,
}

impl SunglassesModel {
    /// Model input size (width and height).
    const INPUT_SIZE: u32 = 48;
    const MODEL_PATH: &'static str = "models/sgc_is_s_48x48.onnx";

    /// Get or initialize the global model instance.
    pub fn global() -> Result<&'static SunglassesModel> {
        SUNGLASSES_MODEL
            .get_or_init(|| {
                let path = Path::new(Self::MODEL_PATH);
                if !path.exists() {
                    return Err(Error::Model(format!(
                        "Sunglasses model not found at {}. \
                         Download from: https://github.com/PINTO0309/SGC/releases",
                        path.display()
                    )));
                }
                Ok(Self {
                    session: Mutex::new(load_session(path)?),
                })
            })
            .as_ref()
            .map_err(|e| Error::Model(e.to_string()))
    }

    /// Estimate the probability that the person is wearing sunglasses.
    pub fn probability(&self, head: &DynamicImage) -> Result<f32> {
        let size = Self::INPUT_SIZE;
        let rgb = head
            .resize_exact(size, size, FilterType::Triangle)
            .to_rgb8();

        // Interleaved RGB to planar (NCHW)
        let input: Vec<f32> = (0..3)
            .flat_map(|channel| rgb.pixels().map(move |p| f32::from(p[channel]) / 255.0))
            .collect();
        let tensor = ort::value::Tensor::from_array(([1, 3, size as usize, size as usize], input))
            .map_err(|e| Error::Model(format!("Failed to create input tensor: {}", e)))?;

        let mut session = self
            .session
            .lock()
            .map_err(|e| Error::Model(format!("Failed to lock session: {}", e)))?;
        let outputs = session
            .run(ort::inputs![tensor])
            .map_err(|e| Error::Model(format!("Sunglasses inference failed: {}", e)))?;
        let (_shape, data) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| Error::Model(format!("Failed to extract output tensor: {}", e)))?;

        data.first()
            .copied()
            .ok_or_else(|| Error::Model("Sunglasses model returned no value".to_string()))
    }
}
