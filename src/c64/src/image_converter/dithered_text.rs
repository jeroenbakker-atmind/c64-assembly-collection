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
    /// Bayer 2x2 ordered dithering. Single-colour text applies it per 2x2
    /// pixel block, because its charset stores one bit per block; multicolour
    /// applies it per pixel.
    Bayer2x2,
    /// Bayer 4x4 ordered dithering. Single-colour text applies it per 2x2
    /// pixel block, because its charset stores one bit per block; multicolour
    /// applies it per pixel.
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

        match self.dithering {
            // Single-colour text stores one bit per 2x2 pixel block, so a
            // pixel-level pattern would be flattened by the charset encoding.
            // The dither decision is made per 2x2 block instead: the block's
            // average luma is compared with the Bayer threshold at the block
            // position (the matrix tiles over the block grid), and all four
            // pixels of the block are set or left clear together.
            DitheringMode::Bayer2x2 | DitheringMode::Bayer4x4 => {
                for block_y in 0..100 {
                    for block_x in 0..160 {
                        let luma = (0..2)
                            .flat_map(|dy| {
                                (0..2).map(move |dx| {
                                    luminance(input.get_pixel_color(block_x * 2 + dx, block_y * 2 + dy)) as u32
                                })
                            })
                            .sum::<u32>()
                            / 4;
                        if (luma as u8) > self.dithering.threshold(block_x, block_y) {
                            for dy in 0..2 {
                                for dx in 0..2 {
                                    bit_char_image.set_pixel_color(block_x * 2 + dx, block_y * 2 + dy);
                                }
                            }
                        }
                    }
                }
            }
            DitheringMode::None => {
                for y in 0..200 {
                    for x in 0..320 {
                        let c = input.get_pixel_color(x, y);
                        if luminance(c) > self.dithering.threshold(x, y) {
                            bit_char_image.set_pixel_color(x, y);
                        }
                    }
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
    fn bayer_2x2_sets_whole_2x2_blocks() {
        let input = image(320, 200, |_, _| SRGB::from_rgb(64, 64, 64));
        let result = DitheredText::new(DitheringMode::Bayer2x2).convert(&input);

        // The block at (0, 0) has luma 64, above the Bayer threshold 32 at
        // that block position, so all four of its pixels are set.
        assert!(result.get_pixel_color(0, 0).r > 0x7F);
        assert!(result.get_pixel_color(1, 0).r > 0x7F);
        assert!(result.get_pixel_color(0, 1).r > 0x7F);
        assert!(result.get_pixel_color(1, 1).r > 0x7F);
        // The neighbouring blocks stay clear: 64 is not above 224, 160 or 96.
        assert!(result.get_pixel_color(2, 0).r <= 0x7F);
        assert!(result.get_pixel_color(3, 0).r <= 0x7F);
        assert!(result.get_pixel_color(0, 2).r <= 0x7F);
        assert!(result.get_pixel_color(1, 3).r <= 0x7F);
        assert!(result.get_pixel_color(2, 2).r <= 0x7F);
    }

    #[test]
    fn bayer_4x4_sets_whole_2x2_blocks() {
        let input = image(320, 200, |_, _| SRGB::from_rgb(100, 100, 100));
        let result = DitheredText::new(DitheringMode::Bayer4x4).convert(&input);

        // Blocks (0,0), (2,0) and (1,1) have luma 100, above their thresholds
        // 8, 40 and 72; blocks (1,0), (3,0), (0,1) stay below 136, 168, 200.
        assert!(result.get_pixel_color(0, 0).r > 0x7F);
        assert!(result.get_pixel_color(1, 1).r > 0x7F);
        assert!(result.get_pixel_color(4, 0).r > 0x7F);
        assert!(result.get_pixel_color(5, 1).r > 0x7F);
        assert!(result.get_pixel_color(2, 2).r > 0x7F);
        assert!(result.get_pixel_color(3, 3).r > 0x7F);
        assert!(result.get_pixel_color(2, 0).r <= 0x7F);
        assert!(result.get_pixel_color(3, 1).r <= 0x7F);
        assert!(result.get_pixel_color(6, 0).r <= 0x7F);
        assert!(result.get_pixel_color(0, 2).r <= 0x7F);
        assert!(result.get_pixel_color(1, 3).r <= 0x7F);
    }

    #[test]
    fn bayer_160x100_dithers_per_block_after_rescaling_to_320x200() {
        let input = image(160, 100, |_, _| SRGB::from_rgb(100, 100, 100));
        let result = DitheredText::new(DitheringMode::Bayer2x2).convert(&input);

        // Each source pixel becomes one 2x2 block that is set or clear as a
        // whole: the Bayer matrix tiles over the block grid. Block (0,0) has
        // luma 100 above threshold 32, block (1,1) above threshold 96, while
        // blocks (1,0) and (0,1) stay below 224 and 160.
        assert!(result.get_pixel_color(0, 0).r > 0x7F);
        assert!(result.get_pixel_color(1, 1).r > 0x7F);
        assert!(result.get_pixel_color(2, 2).r > 0x7F);
        assert!(result.get_pixel_color(3, 3).r > 0x7F);
        assert!(result.get_pixel_color(2, 0).r <= 0x7F);
        assert!(result.get_pixel_color(3, 1).r <= 0x7F);
        assert!(result.get_pixel_color(0, 2).r <= 0x7F);
        assert!(result.get_pixel_color(1, 3).r <= 0x7F);
    }
}
