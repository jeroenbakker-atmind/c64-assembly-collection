use c64_colors::palette::Palette4;

use crate::image_container::{bit_char::BitCharImage, Image};

use super::{dithered_text::DitheringMode, ImageConverter};

/// The luminance range between two adjacent palette colours, together with
/// where an input luminance interpolates inside it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Section {
    /// Palette index of the darker bounding colour.
    dark: u8,
    /// Palette index of the lighter bounding colour.
    light: u8,
    /// Interpolated position within the section: 0 at `dark`, 255 at `light`.
    interpolation: u8,
}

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
    /// Per-luminance section lookup, built once from the palette.
    sections: [Section; 256],
}

impl MulticolorText {
    pub fn new(dithering: DitheringMode, palette: Palette4) -> Self {
        Self {
            dithering,
            palette,
            sections: section_lut(&palette),
        }
    }

    fn quantize(&self, luma: u8, x: usize, y: usize) -> u8 {
        let section = self.sections[luma as usize];
        // The dither threshold decides which bounding colour wins: as the
        // luminance climbs through a section the interpolation rises, so a
        // larger share of pixels pick the lighter colour and the reproduced
        // gradient can band but never step back. With no dithering the
        // threshold is the flat 127 mid-point, which picks the nearest colour.
        if self.dithering.threshold(x, y) as u32 >= 255 - section.interpolation as u32 {
            section.light
        } else {
            section.dark
        }
    }
}

/// Map every input luminance (0..=255) to the two palette colours it
/// interpolates between and its position inside that section.
///
/// Luminances outside the palette's range collapse onto a single colour
/// (`dark == light`), so they reproduce without dithering. The table depends
/// only on the palette, so it works with any dither pattern.
fn section_lut(palette: &Palette4) -> [Section; 256] {
    // Sort the palette colours by luminance, keeping their palette indices.
    let mut sorted: Vec<(u8, u8)> = palette
        .colors
        .iter()
        .enumerate()
        .map(|(index, color)| (color.luminance(), index as u8))
        .collect();
    sorted.sort_unstable_by_key(|(luminance, _)| *luminance);

    let (darkest, darkest_index) = sorted[0];
    let (lightest, lightest_index) = sorted[3];

    let mut lut = [Section {
        dark: 0,
        light: 0,
        interpolation: 0,
    }; 256];
    for luma in 0..=255u8 {
        // Outside the palette's range: reproduce the nearest edge colour.
        if luma <= darkest {
            lut[luma as usize] = Section {
                dark: darkest_index,
                light: darkest_index,
                interpolation: 0,
            };
        } else if luma >= lightest {
            lut[luma as usize] = Section {
                dark: lightest_index,
                light: lightest_index,
                interpolation: 0,
            };
        } else {
            // Inside the range: the section this luminance falls in.
            for pair in sorted.windows(2) {
                let (dark_luma, dark) = pair[0];
                let (light_luma, light) = pair[1];
                if (dark_luma as u16) <= luma as u16 && (luma as u16) <= (light_luma as u16) {
                    let gap = (light_luma - dark_luma) as u32;
                    let interpolation = if gap == 0 {
                        0
                    } else {
                        ((luma as u32 - dark_luma as u32) * 255 / gap) as u8
                    };
                    lut[luma as usize] = Section {
                        dark,
                        light,
                        interpolation,
                    };
                    break;
                }
            }
        }
    }
    lut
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
    fn gradient_still_progresses_after_multicolor_encoding() {
        // Office palette: Black, Green, LightGreen, White — the palette of the
        // disk where gradient banding was seen.
        let palette = Palette4 {
            colors: [Color::Black, Color::Green, Color::LightGreen, Color::White],
        };

        for (mode, tile) in [(DitheringMode::Bayer2x2, 2usize), (DitheringMode::Bayer4x4, 4)] {
            // Horizontal gradient: luminance = x * 2, clamped to 255.
            let input = image(160, 100, |x, _| {
                let value = (x * 2).min(255) as u8;
                SRGB::from_rgb(value, value, value)
            });
            let result = MulticolorText::new(mode, palette).convert(&input);

            // Render: map each source pixel's palette index back to its
            // colour, and average each full dither tile over all rows into
            // one effective luminance. Individual columns legitimately
            // oscillate — they only sample their own subset of the Bayer
            // thresholds — so the tile is the scale at which ordered
            // dithering reproduces luminance.
            let luminances: Vec<u8> = (0..160 / tile)
                .map(|block| {
                    let mut total = 0u32;
                    for dx in 0..tile {
                        for y in 0..100 {
                            let pixel = result.get_multicolor_pixel(block * tile + dx, y * 2);
                            total += palette.get_srgb_color(pixel).luminance() as u32;
                        }
                    }
                    (total / (tile as u32 * 100)) as u8
                })
                .collect();

            // The dither may band, but the gradient must never step back.
            for pair in luminances.windows(2) {
                assert!(pair[1] >= pair[0], "{mode:?} gradient steps back: {luminances:?}");
            }
        }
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
