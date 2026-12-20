use c64_colors::colors::SRGB;
use c64_dithering::dithering::bayer::{Bayer2x2, Bayer4x4, DitherPattern};

use crate::image_container::{bit_char::BitCharImage, resize::resize_box, Image};

use super::ImageConverter;

/// Ordered dithering pattern used while interpreting an image as text-mode data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DitheringMode {
    /// No ordered dithering: single-colour uses the 127 cutoff, multicolour
    /// rounds to the nearest of its four levels.
    #[default]
    None,
    Bayer2x2,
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

/// Convert an RGB sample to perceptual greyscale (Rec. 601 luma).
pub(crate) fn luminance(color: SRGB) -> u8 {
    ((color.r as u32 * 299 + color.g as u32 * 587 + color.b as u32 * 114 + 500) / 1000) as u8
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

        for y in 0..200 {
            for x in 0..320 {
                let c = input.get_pixel_color(x, y);
                if luminance(c) > self.dithering.threshold(x, y) {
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
    fn bayer_2x2_dithers_at_the_output_pixel_grid() {
        let input = image(320, 200, |_, _| SRGB::from_rgb(64, 64, 64));
        let result = DitheredText::new(DitheringMode::Bayer2x2).convert(&input);

        assert!(result.get_pixel_color(0, 0).r > 0x7F);
        assert!(result.get_pixel_color(1, 0).r <= 0x7F);
        assert!(result.get_pixel_color(0, 1).r <= 0x7F);
        assert!(result.get_pixel_color(1, 1).r <= 0x7F);
    }

    #[test]
    fn bayer_4x4_dithers_at_the_output_pixel_grid() {
        let input = image(320, 200, |_, _| SRGB::from_rgb(100, 100, 100));
        let result = DitheredText::new(DitheringMode::Bayer4x4).convert(&input);

        assert!(result.get_pixel_color(0, 0).r > 0x7F);
        assert!(result.get_pixel_color(1, 0).r <= 0x7F);
        assert!(result.get_pixel_color(2, 0).r > 0x7F);
        assert!(result.get_pixel_color(3, 0).r <= 0x7F);
        assert!(result.get_pixel_color(0, 1).r <= 0x7F);
        assert!(result.get_pixel_color(1, 1).r > 0x7F);
        assert!(result.get_pixel_color(2, 1).r <= 0x7F);
        assert!(result.get_pixel_color(3, 1).r <= 0x7F);
    }

    #[test]
    fn bayer_160x100_dithers_after_rescaling_to_the_320x200_grid() {
        let input = image(160, 100, |_, _| SRGB::from_rgb(100, 100, 100));
        let result = DitheredText::new(DitheringMode::Bayer2x2).convert(&input);

        // Each source pixel becomes a 2x2 output block; the 2x2 Bayer matrix
        // therefore falls entirely inside one source pixel.
        assert!(result.get_pixel_color(0, 0).r > 0x7F);
        assert!(result.get_pixel_color(1, 0).r <= 0x7F);
        assert!(result.get_pixel_color(0, 1).r <= 0x7F);
        assert!(result.get_pixel_color(1, 1).r > 0x7F);
    }
}
