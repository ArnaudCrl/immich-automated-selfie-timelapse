//! Tiny version of a photo, used to recognize copies of the same photo.

use image::{imageops::FilterType, DynamicImage};

const SIZE: u32 = 32;
/// Minimum correlation between copies. Compressed or resized copies are above 0.995,
/// while photos taken one second apart are below 0.985.
const MIN_CORRELATION: f32 = 0.99;
/// Maximum average difference between copies, out of 255.
const MAX_DIFFERENCE: f32 = 4.0;

/// Tiny grayscale version of an aligned photo.
#[derive(Debug, Clone)]
pub struct Thumbnail {
    pixels: Vec<f32>,
    mean: f32,
}

impl Thumbnail {
    pub fn new(image: &DynamicImage) -> Self {
        let pixels: Vec<f32> = image
            .resize_exact(SIZE, SIZE, FilterType::Triangle)
            .to_luma8()
            .pixels()
            .map(|p| f32::from(p[0]))
            .collect();
        let mean = pixels.iter().sum::<f32>() / pixels.len() as f32;
        Self { pixels, mean }
    }

    /// Whether both come from the same photo, even if it was compressed or resized.
    pub fn is_copy_of(&self, other: &Thumbnail) -> bool {
        // Cheap check first, since the average difference is at least as large
        if (self.mean - other.mean).abs() > MAX_DIFFERENCE {
            return false;
        }

        let (mut difference, mut product, mut norm_a, mut norm_b) = (0.0, 0.0, 0.0, 0.0);
        for (a, b) in self.pixels.iter().zip(&other.pixels) {
            difference += (a - b).abs();
            let (a, b) = (a - self.mean, b - other.mean);
            product += a * b;
            norm_a += a * a;
            norm_b += b * b;
        }
        difference / self.pixels.len() as f32 <= MAX_DIFFERENCE
            && product >= MIN_CORRELATION * (norm_a * norm_b).sqrt()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage};

    /// Smooth pattern with details at the given position.
    fn image(size: u32, shift: f32) -> DynamicImage {
        DynamicImage::ImageRgb8(RgbImage::from_fn(size, size, |x, y| {
            let (x, y) = (x as f32 / size as f32, y as f32 / size as f32);
            let value = 128.0 + 60.0 * ((x + shift) * 20.0).sin() + 50.0 * (y * 15.0).cos();
            Rgb([value as u8; 3])
        }))
    }

    #[test]
    fn test_resized_photo_is_a_copy() {
        let original = Thumbnail::new(&image(512, 0.0));
        assert!(original.is_copy_of(&original));
        assert!(original.is_copy_of(&Thumbnail::new(&image(300, 0.0))));
    }

    #[test]
    fn test_slightly_different_photo_is_not_a_copy() {
        let original = Thumbnail::new(&image(512, 0.0));
        assert!(!original.is_copy_of(&Thumbnail::new(&image(512, 0.02))));
    }
}
