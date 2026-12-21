use c64_colors::palette::Palette4;

use crate::image_container::{bit_char::BitCharImage, Image};

use super::{
    dithered_text::DitheringMode,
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
    /// The four playback colours the image is quantized against.
    pub palette: Palette4,
}

impl MulticolorText {
    pub fn new(dithering: DitheringMode, palette: Palette4) -> Self {
        Self { dithering, palette }
    }

    fn quantize(&self, luma: u8, x: usize, y: usize) -> u8 {
        // The palette's luminances are the quantization targets. Sort them to
        // find the local gap around this pixel's luminance; that gap is the
        // dither step.
        let mut luminances = self.palette.colors.map(|color| color.luminance());
        luminances.sort_unstable();

        // The dither step is the gap between the two colours this pixel sits
        // between; different colour pairs give different steps. Pixels outside
        // the full luminance range get no dithering (step 0).
        let step = luminances
            .windows(2)
            .find(|pair| (pair[0] as u16) <= luma as u16 && (luma as u16) <= (pair[1] as u16))
            .map(|pair| (pair[1] as i32) - (pair[0] as i32))
            .unwrap_or(0);

        // The Bayer threshold shifts the decision by up to half that gap.
        let offset = (self.dithering.threshold(x, y) as i32 - 128) * step / 255;
        let effective = (luma as i32 + offset).clamp(0, 255) as u8;

        // The palette colour whose luminance is nearest to the shifted value wins.
        self.palette.get_nearest_color_index_by_luminance(effective)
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
        // Each source pixel covers a 2x2 screen block, and the 1x2 charset
        // encoding stores every other raster row and duplicates it, so the two
        // raster rows of one source pixel must quantize to the same value.
        // Deciding the dither once per source pixel keeps that invariant, so a
        // dithered image still round-trips through the encoding.
        for source_y in 0..100 {
            for x in 0..160 {
                let color = input.get_pixel_color(x, source_y);
                let value = self.quantize(color.luminance(), x, source_y);
                bit_char_image.set_multicolor_pixel(x, source_y * 2, value);
                bit_char_image.set_multicolor_pixel(x, source_y * 2 + 1, value);
            }
        }
        bit_char_image
    }
}

#[cfg(test)]
mod tests {
    use c64_colors::colors::{Color, SRGB};
    use c64_colors::palette::Palette4;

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

    /// The four-shade greyscale ramp the playback palette uses: luminances
    /// 0, 51, 187 and 255 for palette indices 0..3.
    fn greyscale() -> Palette4 {
        Palette4 {
            colors: [Color::Black, Color::DarkGrey, Color::LightGrey, Color::White],
        }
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
        let result = MulticolorText::new(DitheringMode::None, greyscale()).convert(&input);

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
        // Mid-grey between the Black and DarkGrey palette entries. The dither
        // is decided per source pixel, so the 2x2 Bayer pattern shows across
        // source rows (raster rows 0 and 2), while the two raster rows of one
        // source pixel stay equal — the invariant the 1x2 charset encoding
        // relies on.
        let input = image(160, 100, |_, _| SRGB::from_rgb(25, 25, 25));
        let result = MulticolorText::new(DitheringMode::Bayer2x2, greyscale()).convert(&input);

        // Source row 0 (raster rows 0 and 1): columns 0 and 1 dither apart.
        assert_eq!(result.get_multicolor_pixel(0, 0), 0);
        assert_eq!(result.get_multicolor_pixel(1, 0), 1);
        // The two raster rows of one source pixel agree.
        assert_eq!(result.get_multicolor_pixel(0, 1), result.get_multicolor_pixel(0, 0));
        assert_eq!(result.get_multicolor_pixel(1, 1), result.get_multicolor_pixel(1, 0));
        // Source row 1 (raster rows 2 and 3): the checkerboard flips.
        assert_eq!(result.get_multicolor_pixel(0, 2), 1);
        assert_eq!(result.get_multicolor_pixel(1, 2), 0);
    }

    #[test]
    fn bayer_4x4_dithers_between_adjacent_levels() {
        // Mid-grey between the Black and DarkGrey palette entries. The dither
        // is decided per source pixel, so the Bayer pattern shows across source
        // rows (raster rows 0 and 2), while rows within a source pixel agree.
        let input = image(160, 100, |_, _| SRGB::from_rgb(25, 25, 25));
        let result = MulticolorText::new(DitheringMode::Bayer4x4, greyscale()).convert(&input);

        assert_eq!(
            (0..4).map(|x| result.get_multicolor_pixel(x, 0)).collect::<Vec<_>>(),
            vec![0, 1, 0, 1]
        );
        // The two raster rows of one source pixel agree.
        assert_eq!(
            (0..4).map(|x| result.get_multicolor_pixel(x, 1)).collect::<Vec<_>>(),
            (0..4).map(|x| result.get_multicolor_pixel(x, 0)).collect::<Vec<_>>()
        );
        // Source row 1 (raster row 2) flips the checkerboard.
        assert_eq!(
            (0..4).map(|x| result.get_multicolor_pixel(x, 2)).collect::<Vec<_>>(),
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
        let result = MulticolorText::new(DitheringMode::None, greyscale()).convert(&input);

        assert_eq!(result.chars[0], 0xE4E4_E4E4_E4E4_E4E4);
        assert_eq!(result.get_multicolor_pixel(0, 0), 3);
        assert_eq!(result.get_multicolor_pixel(1, 0), 2);
        assert_eq!(result.get_multicolor_pixel(2, 0), 1);
        assert_eq!(result.get_multicolor_pixel(3, 0), 0);
        assert_eq!(result.get_multicolor_pixel(0, 8), 3);
    }
}
