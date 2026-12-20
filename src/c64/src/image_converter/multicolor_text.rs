use crate::image_container::{bit_char::BitCharImage, Image};

use super::{
    dithered_text::{luminance, DitheringMode},
    ImageConverter,
};

/// Convert a 160x100 image to VIC-II multicolor text glyphs.
///
/// The native multicolor colour raster is 160x200 (four double-width pixels per
/// character row). Source rows are duplicated vertically so each source pixel
/// covers a 2x2 screen-pixel block. Pixel values are two-bit palette indices:
/// 0 background, 1 colour 1, 2 colour 2, 3 foreground.
pub struct MulticolorText {
    pub dithering: DitheringMode,
}

impl MulticolorText {
    pub fn new(dithering: DitheringMode) -> Self {
        Self { dithering }
    }

    fn quantize(&self, luma: u8, x: usize, y: usize) -> u8 {
        // Four levels span 0..3. Ordered dithering uses the same Bayer
        // thresholds as single-colour mode: floor(level * 3 + threshold / 255).
        // The no-dithering threshold (127) is the midpoint for rounding.
        let threshold = self.dithering.threshold(x, y) as u32;
        (((luma as u32) * 3 + threshold) / 255).min(3) as u8
    }
}

impl ImageConverter for MulticolorText {
    type ResultType = BitCharImage;

    fn convert(&self, input: &dyn Image) -> Self::ResultType {
        assert!(
            input.width() == 160 && input.height() == 100,
            "Multicolor images must be 160x100, got {}x{}.",
            input.width(),
            input.height()
        );
        let mut bit_char_image = BitCharImage::new(40, 25);
        for y in 0..200 {
            let source_y = y / 2;
            for x in 0..160 {
                let color = input.get_pixel_color(x, source_y);
                let value = self.quantize(luminance(color), x, y);
                bit_char_image.set_multicolor_pixel(x, y, value);
            }
        }
        bit_char_image
    }
}

#[cfg(test)]
mod tests {
    use c64_colors::colors::SRGB;

    use crate::image_container::SRGBImageContainer;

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
    fn quantizes_luminance_to_four_levels_without_dithering() {
        let input = image(160, 100, |x, _| {
            let value = match x {
                0 => 0,
                1 => 85,
                2 => 170,
                _ => 255,
            };
            SRGB::from_rgb(value, value, value)
        });
        let result = MulticolorText::new(DitheringMode::None).convert(&input);

        assert_eq!(result.get_multicolor_pixel(0, 0), 0);
        assert_eq!(result.get_multicolor_pixel(1, 0), 1);
        assert_eq!(result.get_multicolor_pixel(2, 0), 2);
        assert_eq!(result.get_multicolor_pixel(3, 0), 3);
        for y in 0..200 {
            assert_eq!(
                result.get_multicolor_pixel(2, y),
                result.get_multicolor_pixel(2, 0),
                "source rows must be duplicated vertically"
            );
        }
    }

    #[test]
    fn bayer_2x2_dithers_between_adjacent_levels() {
        let input = image(160, 100, |_, _| SRGB::from_rgb(43, 43, 43));
        let result = MulticolorText::new(DitheringMode::Bayer2x2).convert(&input);

        assert_eq!(result.get_multicolor_pixel(0, 0), 0);
        assert_eq!(result.get_multicolor_pixel(1, 0), 1);
        assert_eq!(result.get_multicolor_pixel(0, 1), 1);
        assert_eq!(result.get_multicolor_pixel(1, 1), 0);
    }

    #[test]
    fn bayer_4x4_dithers_between_adjacent_levels() {
        let input = image(160, 100, |_, _| SRGB::from_rgb(50, 50, 50));
        let result = MulticolorText::new(DitheringMode::Bayer4x4).convert(&input);

        assert_eq!(
            (0..4).map(|x| result.get_multicolor_pixel(x, 0)).collect::<Vec<_>>(),
            vec![0, 1, 0, 1]
        );
        assert_eq!(
            (0..4).map(|x| result.get_multicolor_pixel(x, 1)).collect::<Vec<_>>(),
            vec![1, 0, 1, 0]
        );
    }

    #[test]
    fn packs_two_bits_per_double_width_pixel_left_to_right() {
        let input = image(160, 100, |x, _| {
            let value = match x {
                0 => 255,
                1 => 170,
                2 => 85,
                _ => 0,
            };
            SRGB::from_rgb(value, value, value)
        });
        let result = MulticolorText::new(DitheringMode::None).convert(&input);

        assert_eq!(result.chars[0], 0xE4E4_E4E4_E4E4_E4E4);
        assert_eq!(result.get_multicolor_pixel(0, 0), 3);
        assert_eq!(result.get_multicolor_pixel(1, 0), 2);
        assert_eq!(result.get_multicolor_pixel(2, 0), 1);
        assert_eq!(result.get_multicolor_pixel(3, 0), 0);
        assert_eq!(result.get_multicolor_pixel(0, 8), 3);
    }
}
