//! Small binary image classifiers.
//!
//! Model sources (MIT):
//! - Sunglasses: https://github.com/PINTO0309/SGC
//! - Open eyes: https://github.com/PINTO0309/OCEC
//!
//! Input: RGB image scaled to [0, 1]
//! Output: probability

use crate::error::{Error, Result};
use crate::models::load_session;
use image::{imageops::FilterType, DynamicImage};
use ort::session::Session;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

static SUNGLASSES: OnceLock<Result<Classifier>> = OnceLock::new();
static OPEN_EYE: OnceLock<Result<Classifier>> = OnceLock::new();

/// ONNX model returning a single probability for an image.
pub struct Classifier {
    session: Mutex<Session>,
    width: u32,
    height: u32,
}

impl Classifier {
    /// Probability that the person is wearing sunglasses, from an image of the head.
    pub fn sunglasses() -> Result<&'static Classifier> {
        Self::global(&SUNGLASSES, "models/sgc_is_s_48x48.onnx", 48, 48)
    }

    /// Probability that an eye is open, from an image of the eye.
    pub fn open_eye() -> Result<&'static Classifier> {
        Self::global(&OPEN_EYE, "models/ocec_s.onnx", 40, 24)
    }

    /// Get a global instance, loading the model on first use.
    fn global(
        cell: &'static OnceLock<Result<Classifier>>,
        path: &str,
        width: u32,
        height: u32,
    ) -> Result<&'static Classifier> {
        cell.get_or_init(|| {
            Ok(Self {
                session: Mutex::new(load_session(Path::new(path))?),
                width,
                height,
            })
        })
        .as_ref()
        .map_err(|e| Error::Model(e.to_string()))
    }

    /// Run the model on an image, which is resized to the size expected by the model.
    pub fn probability(&self, image: &DynamicImage) -> Result<f32> {
        let rgb = image
            .resize_exact(self.width, self.height, FilterType::Triangle)
            .to_rgb8();

        // Interleaved RGB to planar (NCHW)
        let input: Vec<f32> = (0..3)
            .flat_map(|channel| rgb.pixels().map(move |p| f32::from(p[channel]) / 255.0))
            .collect();
        let shape = [1, 3, self.height as usize, self.width as usize];
        let tensor = ort::value::Tensor::from_array((shape, input))
            .map_err(|e| Error::Model(format!("Failed to create input tensor: {}", e)))?;

        let mut session = self
            .session
            .lock()
            .map_err(|e| Error::Model(format!("Failed to lock session: {}", e)))?;
        let outputs = session
            .run(ort::inputs![tensor])
            .map_err(|e| Error::Model(format!("Classifier inference failed: {}", e)))?;
        let (_shape, data) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| Error::Model(format!("Failed to extract output tensor: {}", e)))?;

        data.first()
            .copied()
            .ok_or_else(|| Error::Model("Classifier returned no value".to_string()))
    }
}
