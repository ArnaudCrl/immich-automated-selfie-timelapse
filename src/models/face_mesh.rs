//! MediaPipe face mesh and expression models.
//!
//! Model source: https://ai.google.dev/edge/mediapipe/solutions/vision/face_landmarker
//! (Apache 2.0), converted to ONNX.
//!
//! The first model finds 478 points in a 256x256 RGB image of an upright face. The second
//! one estimates the strength of 52 expressions from some of these points.

use crate::error::{Error, Result};
use crate::models::load_session;
use crate::pipeline::Point;
use image::RgbImage;
use ort::session::Session;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

static FACE_MESH: OnceLock<Result<FaceMesh>> = OnceLock::new();

const POINT_COUNT: usize = 478;
/// Points used by the expression model, from `face_blendshapes_graph.cc` in MediaPipe.
#[rustfmt::skip]
const EXPRESSION_POINTS: [usize; 146] = [
    0, 1, 4, 5, 6, 7, 8, 10, 13, 14, 17, 21, 33, 37, 39, 40, 46, 52, 53, 54, 55, 58, 61,
    63, 65, 66, 67, 70, 78, 80, 81, 82, 84, 87, 88, 91, 93, 95, 103, 105, 107, 109, 127,
    132, 133, 136, 144, 145, 146, 148, 149, 150, 152, 153, 154, 155, 157, 158, 159, 160,
    161, 162, 163, 168, 172, 173, 176, 178, 181, 185, 191, 195, 197, 234, 246, 249, 251,
    263, 267, 269, 270, 276, 282, 283, 284, 285, 288, 291, 293, 295, 296, 297, 300, 308,
    310, 311, 312, 314, 317, 318, 321, 323, 324, 332, 334, 336, 338, 356, 361, 362, 365,
    373, 374, 375, 377, 378, 379, 380, 381, 382, 384, 385, 386, 387, 388, 389, 390, 397,
    398, 400, 402, 405, 409, 415, 454, 466, 468, 469, 470, 471, 472, 473, 474, 475, 476, 477,
];
/// Expressions `eyeBlinkLeft` and `eyeBlinkRight`.
const BLINK: [usize; 2] = [9, 10];

/// Face mesh and expression models.
pub struct FaceMesh {
    mesh: Mutex<Session>,
    expressions: Mutex<Session>,
}

impl FaceMesh {
    /// Width and height of the images expected by the model.
    pub const INPUT_SIZE: u32 = 256;

    /// Get the global instance, loading the models on first use.
    pub fn global() -> Result<&'static FaceMesh> {
        FACE_MESH
            .get_or_init(|| {
                Ok(Self {
                    mesh: Mutex::new(load_session(Path::new("models/face_mesh.onnx"))?),
                    expressions: Mutex::new(load_session(Path::new(
                        "models/face_expressions.onnx",
                    ))?),
                })
            })
            .as_ref()
            .map_err(|e| Error::Model(e.to_string()))
    }

    /// Find the points of an upright face.
    pub fn detect(&self, face: &RgbImage) -> Result<Mesh> {
        let size = Self::INPUT_SIZE as usize;
        if face.dimensions() != (Self::INPUT_SIZE, Self::INPUT_SIZE) {
            return Err(Error::Model(format!(
                "Face mesh expects a {size}x{size} image, got {:?}",
                face.dimensions()
            )));
        }

        let pixels: Vec<f32> = face
            .as_raw()
            .iter()
            .map(|v| f32::from(*v) / 255.0)
            .collect();
        let outputs = run(&self.mesh, vec![1, size, size, 3], pixels)?;
        // Each point has 3 coordinates
        let (points, presence) = match outputs.as_slice() {
            [points, presence, ..] if points.len() == POINT_COUNT * 3 && !presence.is_empty() => {
                (points, presence[0])
            }
            _ => return Err(Error::Model("Unexpected face mesh output".to_string())),
        };
        Ok(Mesh {
            points: points
                .as_chunks::<3>()
                .0
                .iter()
                .map(|[x, y, _]| Point::new(*x, *y))
                .collect(),
            presence,
        })
    }

    /// How closed the eyes are, from 0 (wide open) to 1, in an image of an upright face.
    pub fn eyes_closed(&self, face: &RgbImage) -> Result<f32> {
        let mesh = self.detect(face)?;
        let coordinates: Vec<f32> = EXPRESSION_POINTS
            .iter()
            .flat_map(|i| [mesh.points[*i].x, mesh.points[*i].y])
            .collect();
        let shape = vec![1, EXPRESSION_POINTS.len(), 2];
        let outputs = run(&self.expressions, shape, coordinates)?;
        let expressions = outputs.first().map(Vec::as_slice).unwrap_or_default();
        match (expressions.get(BLINK[0]), expressions.get(BLINK[1])) {
            (Some(left), Some(right)) => Ok((left + right) / 2.0),
            _ => Err(Error::Model(
                "Unexpected face expressions output".to_string(),
            )),
        }
    }
}

/// Points of a face, in the coordinates of the image given to the model.
pub struct Mesh {
    pub points: Vec<Point>,
    /// Positive when the image contains a face (log-odds).
    presence: f32,
}

impl Mesh {
    /// Whether the image contains a face. The points are meaningless otherwise.
    pub fn is_face(&self) -> bool {
        self.presence > 0.0
    }
}

/// Run a model with a single input and return its outputs.
fn run(session: &Mutex<Session>, shape: Vec<usize>, input: Vec<f32>) -> Result<Vec<Vec<f32>>> {
    let tensor = ort::value::Tensor::from_array((shape, input))
        .map_err(|e| Error::Model(format!("Failed to create input tensor: {}", e)))?;
    let mut session = session
        .lock()
        .map_err(|e| Error::Model(format!("Failed to lock session: {}", e)))?;
    let outputs = session
        .run(ort::inputs![tensor])
        .map_err(|e| Error::Model(format!("Face mesh inference failed: {}", e)))?;
    (0..outputs.len())
        .map(|i| {
            outputs[i]
                .try_extract_tensor::<f32>()
                .map(|(_shape, data)| data.to_vec())
                .map_err(|e| Error::Model(format!("Failed to extract output tensor: {}", e)))
        })
        .collect()
}
