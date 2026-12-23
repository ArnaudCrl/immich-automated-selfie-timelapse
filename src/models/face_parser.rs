//! Face parsing model wrapper.
//!
//! Assigns a class (skin, nose, hair, clothes...) to each pixel of a face image.
//!
//! Model source: https://github.com/yakhyo/face-parsing (SegFormer-B0, MIT)
//! Input: 512x512 RGB image, normalized with the ImageNet mean and deviation
//! Output: one score per class and pixel

use crate::error::{Error, Result};
use crate::models::load_session;
use image::{GrayImage, Luma, RgbImage};
use ort::session::Session;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

static FACE_PARSER: OnceLock<Result<FaceParser>> = OnceLock::new();

const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
const DEVIATION: [f32; 3] = [0.229, 0.224, 0.225];

/// Classes that belong to the person: skin, brows, eyes, glasses, ears, nose, mouth, lips,
/// neck and hair. The others are the background, earrings, necklaces, clothes and hats.
const PERSON_CLASSES: [u8; 14] = [1, 2, 3, 4, 5, 6, 7, 8, 10, 11, 12, 13, 14, 17];
const MOUTH_CLASSES: [u8; 3] = [11, 12, 13];

/// Whether a class belongs to the person, as opposed to something in front of the face.
pub fn is_person(class: u8) -> bool {
    PERSON_CLASSES.contains(&class)
}

/// Whether a class is hair.
pub fn is_hair(class: u8) -> bool {
    class == 17
}

/// Whether a class is the mouth or the lips.
pub fn is_mouth(class: u8) -> bool {
    MOUTH_CLASSES.contains(&class)
}

/// Face parsing model.
pub struct FaceParser {
    session: Mutex<Session>,
}

impl FaceParser {
    /// Width and height of the images expected by the model.
    pub const INPUT_SIZE: u32 = 512;

    /// Get the global instance, loading the model on first use.
    pub fn global() -> Result<&'static FaceParser> {
        FACE_PARSER
            .get_or_init(|| {
                Ok(Self {
                    session: Mutex::new(load_session(Path::new("models/segformer_b0.onnx"))?),
                })
            })
            .as_ref()
            .map_err(|e| Error::Model(e.to_string()))
    }

    /// Get the class of each pixel of an upright face image.
    ///
    /// The result can be smaller than the image.
    pub fn parse(&self, image: &RgbImage) -> Result<GrayImage> {
        let size = Self::INPUT_SIZE as usize;
        if image.dimensions() != (Self::INPUT_SIZE, Self::INPUT_SIZE) {
            return Err(Error::Model(format!(
                "Face parsing expects a {size}x{size} image, got {:?}",
                image.dimensions()
            )));
        }

        // Interleaved RGB to planar (NCHW)
        let input: Vec<f32> = (0..3)
            .flat_map(|channel| {
                image.pixels().map(move |p| {
                    (f32::from(p[channel]) / 255.0 - MEAN[channel]) / DEVIATION[channel]
                })
            })
            .collect();
        let tensor = ort::value::Tensor::from_array(([1, 3, size, size], input))
            .map_err(|e| Error::Model(format!("Failed to create input tensor: {}", e)))?;

        let mut session = self
            .session
            .lock()
            .map_err(|e| Error::Model(format!("Failed to lock session: {}", e)))?;
        let outputs = session
            .run(ort::inputs![tensor])
            .map_err(|e| Error::Model(format!("Face parsing failed: {}", e)))?;
        let (shape, scores) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| Error::Model(format!("Failed to extract output tensor: {}", e)))?;

        match shape[..] {
            [1, classes, height, width] if classes > 0 && height > 0 && width > 0 => Ok(
                best_classes(scores, classes as usize, width as u32, height as u32),
            ),
            _ => Err(Error::Model(format!(
                "Unexpected face parsing output shape: {:?}",
                shape
            ))),
        }
    }
}

/// Class with the highest score for each pixel, from planar scores.
fn best_classes(scores: &[f32], classes: usize, width: u32, height: u32) -> GrayImage {
    let pixels = (width * height) as usize;
    GrayImage::from_fn(width, height, |x, y| {
        let pixel = (y * width + x) as usize;
        let score = |class: usize| scores[class * pixels + pixel];
        let best = (1..classes).fold(0, |best, class| {
            if score(class) > score(best) {
                class
            } else {
                best
            }
        });
        Luma([best as u8])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_best_classes() {
        // Two pixels, three classes
        let scores = [0.1, 0.9, 0.5, 0.2, 0.3, 0.8];
        let classes = best_classes(&scores, 3, 2, 1);
        assert_eq!(classes.into_raw(), vec![1, 0]);
    }
}
