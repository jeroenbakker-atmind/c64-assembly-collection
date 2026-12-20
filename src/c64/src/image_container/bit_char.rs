use std::collections::HashSet;

use c64_colors::colors::{Color, SRGB};

use super::Image;

pub type BitEncodedChar = u64;

pub struct BitCharImage {
    pub chars: Vec<BitEncodedChar>,
    /// Width of this image in number of characters
    width: usize,
    /// Height of this image in number of characters
    height: usize,

    /// Color to use when bit is set
    pub foreground: Color,
    /// Color to use when bit is unset
    pub background: Color,
}

impl Image for BitCharImage {
    fn height(&self) -> usize {
        self.height * 8
    }

    fn width(&self) -> usize {
        self.width * 8
    }

    fn get_pixel_color(&self, x: usize, y: usize) -> SRGB {
        let char = self.get_char(x / 8, y / 8);
        let bit_mask = self.get_bit_mask(x, y);
        if char & bit_mask != 0 {
            SRGB::from(self.foreground)
        } else {
            SRGB::from(self.background)
        }
    }
}

impl BitCharImage {
    pub fn new(width: usize, height: usize) -> BitCharImage {
        BitCharImage {
            chars: vec![0; width * height],
            width,
            height,
            background: Color::Black,
            foreground: Color::White,
        }
    }

    fn get_bit_mask(&self, pixel_x: usize, pixel_y: usize) -> u64 {
        let left_x = 7 - (pixel_x % 8);
        let left_y = 7 - (pixel_y % 8);
        let bit_offset = left_y * 8 + left_x;
        1_u64 << bit_offset
    }

    fn get_char(&self, char_x: usize, char_y: usize) -> &BitEncodedChar {
        let index = char_y * self.width + char_x;
        &self.chars[index]
    }

    fn get_char_mut(&mut self, char_x: usize, char_y: usize) -> &mut BitEncodedChar {
        let index = char_y * self.width + char_x;
        &mut self.chars[index]
    }

    pub fn set_pixel_color(&mut self, x: usize, y: usize) {
        let bit_mask = self.get_bit_mask(x, y);
        let char = self.get_char_mut(x / 8, y / 8);
        *char = *char | bit_mask;
    }

    fn get_multicolor_mask(&self, x: usize, y: usize) -> (usize, u64, u32) {
        let char_x = x / 4;
        let char_y = y / 8;
        let local_x = x % 4;
        let local_y = y % 8;
        let shift = 62 - local_y * 8 - local_x * 2;
        let index = char_y * self.width + char_x;
        (index, 0b11_u64 << shift, shift as u32)
    }

    /// Set one VIC-II multicolor text pixel.
    ///
    /// Multicolor characters contain four double-width pixels per row, so the
    /// logical raster is 4 pixels per character and 8 rows per character. Each
    /// pixel is stored as two bits, left to right from the most significant bit.
    pub fn set_multicolor_pixel(&mut self, x: usize, y: usize, value: u8) {
        assert!(value < 4, "multicolor pixel value must be in 0..=3");
        let char_x = x / 4;
        let char_y = y / 8;
        assert!(char_x < self.width && char_y < self.height);
        let (index, mask, shift) = self.get_multicolor_mask(x, y);
        let char = &mut self.chars[index];
        *char = (*char & !mask) | ((value as u64) << shift);
    }

    /// Read one VIC-II multicolor text pixel as a two-bit colour index.
    pub fn get_multicolor_pixel(&self, x: usize, y: usize) -> u8 {
        let char_x = x / 4;
        let char_y = y / 8;
        assert!(char_x < self.width && char_y < self.height);
        let (index, mask, shift) = self.get_multicolor_mask(x, y);
        ((self.chars[index] & mask) >> shift) as u8
    }

    pub fn all_unique_chars(&self) -> HashSet<u64> {
        let mut uniques = HashSet::<u64>::new();
        uniques.extend(self.chars.iter());
        uniques
    }

    #[deprecated]
    pub fn count_unique(&self) -> usize {
        self.all_unique_chars().len()
    }
}
