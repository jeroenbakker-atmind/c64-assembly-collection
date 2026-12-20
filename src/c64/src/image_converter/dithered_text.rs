use crate::image_container::{bit_char::BitCharImage, resize::resize_box, Image};

use super::ImageConverter;

pub struct DitheredText {}

impl DitheredText {
    fn convert_320x200(&self, input: &dyn Image) -> BitCharImage {
        let mut bit_char_image = BitCharImage::new(320 / 8, 200 / 8);

        for y in 0..200 {
            for x in 0..320 {
                let c = input.get_pixel_color(x, y);
                if c.r > 0x7F {
                    bit_char_image.set_pixel_color(x, y);
                }
            }
        }

        bit_char_image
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
        let result = DitheredText {}.convert(&input);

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
        let result = DitheredText {}.convert(&input);

        assert_eq!(result.width(), 320);
        assert_eq!(result.height(), 200);
        for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
            assert!(result.get_pixel_color(3 * 2 + dx, 4 * 2 + dy).r > 0x7F);
        }
        assert!(result.get_pixel_color(3 * 2 - 1, 4 * 2).r <= 0x7F);
        assert!(result.get_pixel_color(3 * 2 + 2, 4 * 2).r <= 0x7F);
    }
}
