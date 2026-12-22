use c64_dithering::dithering::bayer::{Bayer2x2, Bayer4x4, DitherPattern};

use crate::image_container::{bit_char::BitCharImage, resize::resize_box, Image};

use super::ImageConverter;

/// Ordered dithering pattern used while interpreting an image as text-mode data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DitheringMode {
    /// No ordered dithering: single-colour uses the 127 cutoff, multicolour
    /// snaps to the palette colour with the nearest luminance.
    #[default]
    None,
    /// Bayer 2x2 ordered dithering, applied per pixel.
    Bayer2x2,
    /// Bayer 4x4 ordered dithering, applied per pixel.
    Bayer4x4,
}

impl DitheringMode {
    pub(crate) fn threshold(&self, x: usize, y: usize) -> u8 {
        match self {
            DitheringMode::None => 127,
            DitheringMode::Bayer2x2 => Bayer2x2 {}.threshold(x, y),
            DitheringMode::Bayer4x4 => Bayer4x4 {}.threshold(x, y),
        }
    }
}

pub struct DitheredText {
    pub dithering: DitheringMode,
}

impl DitheredText {
    pub fn new(dithering: DitheringMode) -> Self {
        Self { dithering }
    }

    fn convert_320x200(&self, input: &dyn Image) -> BitCharImage {
        let mut bit_char_image = BitCharImage::new(320 / 8, 200 / 8);

        // Single-colour text is a 320x200 one-bit-per-pixel raster, so the
        // dither decision is made per pixel: the pixel's luma is compared
        // with the threshold at its own position. Without dithering the
        // threshold is the flat 127 cut-off; the Bayer patterns tile over the
        // pixel grid for fine-grained ordered dithering.
        for y in 0..200 {
            for x in 0..320 {
                let c = input.get_pixel_color(x, y);
                if c.luminance() > self.dithering.threshold(x, y) {
                    bit_char_image.set_pixel_color(x, y);
                }
            }
        }

        bit_char_image
    }
}

impl Default for DitheredText {
    fn default() -> Self {
        Self::new(DitheringMode::None)
    }
}

impl ImageConverter for DitheredText {
    type ResultType = BitCharImage;

    fn convert(&self, input: &dyn crate::image_container::Image) -> Self::ResultType {
        match (input.width(), input.height()) {
            (320, 200) => self.convert_320x200(input),
            (160, 100) => {
                let rescaled = resize_box(input, 320, 200);
                self.convert_320x200(&rescaled)
            }
            (width, height) => {
                panic!("Only images with resolution of 320x200 or 160x100 are supported, got {width}x{height}.")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use c64_colors::colors::SRGB;

    use crate::image_container::{Image, SRGBImageContainer};

    use super::*;

    fn image(width: usize, height: usize, pixel: impl Fn(usize, usize) -> SRGB) -> SRGBImageContainer {
        let mut buffer = Vec::with_capacity(width * height);
        for y in 0..height {
            for x in 0..width {
                buffer.push(pixel(x, y));
            }
        }
        SRGBImageContainer { width, height, buffer }
    }

    #[test]
    fn convert_320x200_preserves_single_pixel_detail() {
        let input = image(320, 200, |x, y| {
            if x == 1 && y == 2 {
                SRGB::from_rgb(255, 255, 255)
            } else {
                SRGB::from_rgb(0, 0, 0)
            }
        });
        let result = DitheredText::default().convert(&input);

        assert_eq!(result.width(), 320);
        assert_eq!(result.height(), 200);
        assert!(result.get_pixel_color(1, 2).r > 0x7F);
        assert!(result.get_pixel_color(0, 2).r <= 0x7F);
        assert!(result.get_pixel_color(2, 2).r <= 0x7F);
        assert!(result.get_pixel_color(1, 1).r <= 0x7F);
        assert!(result.get_pixel_color(1, 3).r <= 0x7F);
    }

    #[test]
    fn convert_160x100_box_rescales_to_320x200() {
        let input = image(160, 100, |x, y| {
            if x == 3 && y == 4 {
                SRGB::from_rgb(255, 255, 255)
            } else {
                SRGB::from_rgb(0, 0, 0)
            }
        });
        let result = DitheredText::default().convert(&input);

        assert_eq!(result.width(), 320);
        assert_eq!(result.height(), 200);
        for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            assert!(result.get_pixel_color(3 * 2 + dx, 4 * 2 + dy).r > 0x7F);
        }
        assert!(result.get_pixel_color(3 * 2 - 1, 4 * 2).r <= 0x7F);
        assert!(result.get_pixel_color(3 * 2 + 2, 4 * 2).r <= 0x7F);
    }

    #[test]
    fn black_white_cutoff_is_127_after_luma_conversion() {
        let cutoff = image(320, 200, |x, _| {
            if x % 2 == 0 {
                SRGB::from_rgb(127, 127, 127)
            } else {
                SRGB::from_rgb(128, 128, 128)
            }
        });
        let result = DitheredText::default().convert(&cutoff);
        assert!(result.get_pixel_color(0, 0).r <= 0x7F);
        assert!(result.get_pixel_color(1, 0).r > 0x7F);

        let color = image(320, 200, |_, _| SRGB::from_rgb(0, 255, 0));
        let result = DitheredText::default().convert(&color);
        assert!(result.get_pixel_color(0, 0).r > 0x7F);
    }

    #[test]
    fn bayer_2x2_dithers_per_pixel() {
        // Luma 120 sits strictly between the 96 and 160 thresholds, so the
        // pattern is the same regardless of how the 2x2 matrix is oriented:
        // the 32 and 96 pixels are set, the 160 and 224 pixels stay clear.
        let input = image(320, 200, |_, _| SRGB::from_rgb(120, 120, 120));
        let result = DitheredText::new(DitheringMode::Bayer2x2).convert(&input);

        assert!(result.get_pixel_color(0, 0).r > 0x7F);
        assert!(result.get_pixel_color(1, 1).r > 0x7F);
        // The matrix tiles over the pixel grid: (2, 0) repeats (0, 0).
        assert!(result.get_pixel_color(2, 0).r > 0x7F);
        assert!(result.get_pixel_color(1, 0).r <= 0x7F);
        assert!(result.get_pixel_color(0, 1).r <= 0x7F);
    }

    #[test]
    fn bayer_4x4_dithers_per_pixel() {
        let input = image(320, 200, |_, _| SRGB::from_rgb(100, 100, 100));
        let result = DitheredText::new(DitheringMode::Bayer4x4).convert(&input);

        // Pixels whose Bayer threshold is below luma 100 are set: 8 at (0,0),
        // 40 at (2,0), 72 at (1,1), 56 at (0,2), 24 at (2,2) and 88 at
        // (3,3); the rest (136, 200, ...) stay clear.
        assert!(result.get_pixel_color(0, 0).r > 0x7F);
        assert!(result.get_pixel_color(2, 0).r > 0x7F);
        assert!(result.get_pixel_color(1, 1).r > 0x7F);
        assert!(result.get_pixel_color(0, 2).r > 0x7F);
        assert!(result.get_pixel_color(2, 2).r > 0x7F);
        assert!(result.get_pixel_color(3, 3).r > 0x7F);
        assert!(result.get_pixel_color(1, 0).r <= 0x7F);
        assert!(result.get_pixel_color(0, 1).r <= 0x7F);
        assert!(result.get_pixel_color(3, 1).r <= 0x7F);
    }

    #[test]
    fn bayer_160x100_dithers_per_pixel_after_rescaling_to_320x200() {
        let input = image(160, 100, |_, _| SRGB::from_rgb(100, 100, 100));
        let result = DitheredText::new(DitheringMode::Bayer2x2).convert(&input);

        // Rescaling replicates each source pixel into a 2x2 block, then the
        // Bayer pattern tiles over the pixel grid: within every block the
        // pixels at thresholds 32 and 96 are set, the pixels at 160 and 224
        // stay clear.
        assert!(result.get_pixel_color(0, 0).r > 0x7F);
        assert!(result.get_pixel_color(1, 1).r > 0x7F);
        // The pattern tiles across the rescaled grid.
        assert!(result.get_pixel_color(2, 2).r > 0x7F);
        assert!(result.get_pixel_color(3, 3).r > 0x7F);
        assert!(result.get_pixel_color(1, 0).r <= 0x7F);
        assert!(result.get_pixel_color(0, 1).r <= 0x7F);
    }
}
