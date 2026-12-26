use c64::image_container::Image;
use c64_colors::colors::{Color, SRGB};

#[derive(Debug, Default, Clone)]
pub struct State {
    pub charset: CharSet,
    pub text_screen: TextScreen,
    /// Last authored `SET_PALETTE4` colours, if the stream wrote one.
    pub palette: Option<[Color; 4]>,
    /// Current border colour, if the stream wrote one.
    pub border: Option<Color>,
    /// Active VIC-II text-mode colours used when rendering debug images.
    pub active_palette: ActivePalette,
}

impl State {
    pub fn mark_used(&mut self) {
        for screen_char in &self.text_screen.screen_chars {
            self.charset.mark_used(*screen_char);
        }
    }
    pub fn reset(&mut self) {
        self.charset.reset();
    }

    /// Select single-colour text mode with the script's background and
    /// foreground colours.
    pub(crate) fn apply_single_palette(&mut self, background: Color, foreground: Color) {
        self.palette = None;
        self.border = Some(background);
        self.active_palette = ActivePalette::Single { background, foreground };
    }

    /// Select multicolour text mode with the script's four-colour palette.
    pub(crate) fn apply_multicolor_palette(&mut self, palette: [Color; 4]) {
        self.palette = Some(palette);
        self.border = Some(palette[0]);
        self.active_palette = ActivePalette::Multicolor(palette);
    }
}

/// Text-mode colour mapping used to render a [`State`] as an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivePalette {
    /// One bit per screen pixel: clear is the background and set is the
    /// foreground tested from colour RAM.
    Single { background: Color, foreground: Color },
    /// Two bits per screen pixel, each pair spanning two physical pixels:
    /// background, colour 1, colour 2 and foreground.
    Multicolor([Color; 4]),
}

impl Default for ActivePalette {
    fn default() -> Self {
        Self::Single {
            background: Color::Black,
            foreground: Color::White,
        }
    }
}

impl ActivePalette {
    fn background(self) -> Color {
        match self {
            Self::Single { background, .. } => background,
            Self::Multicolor(colors) => colors[0],
        }
    }

    fn glyph_pixel(self, glyph: u64, x: usize, y: usize) -> SRGB {
        debug_assert!(x < 8 && y < 8);
        match self {
            Self::Single { background, foreground } => {
                let bit_mask = 1_u64 << ((7 - x) + (7 - y) * 8);
                if glyph & bit_mask != 0 {
                    SRGB::from(foreground)
                } else {
                    SRGB::from(background)
                }
            }
            Self::Multicolor(colors) => {
                // Multicolour characters store four double-width pixels per
                // row, most significant pair first. Both physical pixels of a
                // pair therefore read the same two glyph bits.
                let pair_x = x / 2;
                let shift = (7 - y) * 8 + (6 - pair_x * 2);
                let color_index = ((glyph >> shift) & 0b11) as usize;
                SRGB::from(colors[color_index])
            }
        }
    }
}

/// Visual state of a frame, used by the build-time bridge generator.
///
/// `states[0]` of a resource is the decoder's boot state: blank screen, the
/// `CharSet::default()` placeholder glyphs, and no palette/border writes.
/// Resources that are transition targets should establish their full charset
/// and screen in frame 1 so later states are complete. Palette and border
/// writes stay optional in frame streams; intro scripts normally apply the
/// palette as a separate script element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameState {
    /// Text-mode screen chars, exactly `TextScreen::screen_chars`.
    pub screen: [u8; 1000],
    /// Decoded 8x8 glyph per charset slot.
    pub charset: [u64; 256],
    /// Last authored four-colour palette.
    pub palette: Option<[Color; 4]>,
    /// Current border colour.
    pub border: Option<Color>,
}

impl FrameState {
    pub fn from_state(state: &State) -> Self {
        Self {
            screen: state.text_screen.screen_chars,
            charset: state.charset.chars,
            palette: state.palette,
            border: state.border,
        }
    }
}

impl State {
    /// Build an evaluator state from a [`FrameState`]. Used by bridge tests and
    /// by `evaluate_records_from`.
    pub fn from_frame_state(frame: &FrameState) -> Self {
        let mut charset = CharSet::default();
        charset.chars = frame.charset;
        // Legacy frame streams only used the first two `SET_PALETTE4` entries:
        // background and foreground for single-colour text mode.
        let active_palette = frame
            .palette
            .map(|palette| ActivePalette::Single {
                background: palette[0],
                foreground: palette[1],
            })
            .unwrap_or_default();
        Self {
            charset,
            text_screen: TextScreen {
                screen_chars: frame.screen,
            },
            palette: frame.palette,
            border: frame.border,
            active_palette,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CharSet {
    chars: [u64; 256],
    is_used: [bool; 256],
    is_new: [bool; 256],
}

impl Default for CharSet {
    fn default() -> Self {
        Self {
            chars: [0xDEADBEEFDEADBEEF; 256],
            is_used: [false; 256],
            is_new: [false; 256],
        }
    }
}

impl CharSet {
    fn reset(&mut self) {
        self.is_used = [false; 256];
        self.is_new = [false; 256];
    }
    pub fn update_char(&mut self, index: u8, char: u64) {
        self.chars[index as usize] = char;
        self.is_new[index as usize] = true;
    }
    pub fn mark_used(&mut self, index: u8) {
        self.is_used[index as usize] = true;
    }
    pub fn glyph(&self, index: u8) -> u64 {
        self.chars[index as usize]
    }
    pub fn glyphs(&self) -> &[u64; 256] {
        &self.chars
    }
    pub fn used(&self, index: u8) -> bool {
        self.is_used[index as usize]
    }
}

#[derive(Debug, Clone)]
pub struct TextScreen {
    pub screen_chars: [u8; 1000],
}
impl Default for TextScreen {
    fn default() -> Self {
        Self {
            screen_chars: [0; 1000],
        }
    }
}

impl Image for State {
    fn width(&self) -> usize {
        320 + 200
    }

    fn height(&self) -> usize {
        200
    }

    fn get_pixel_color(&self, x: usize, y: usize) -> c64_colors::colors::SRGB {
        let mut result = SRGB::from(self.active_palette.background());
        if (0..320).contains(&x) && (0..200).contains(&y) {
            result = self
                .text_screen
                .get_pixel_color(x, y, &self.charset, self.active_palette);
        }
        if (320..(320 + 128 + 15 + 15)).contains(&x) && (0..(128 + 15 + 15)).contains(&y) {
            result = self.charset.get_pixel_color(x - 320, y, self.active_palette);
        }
        result
    }
}

impl TextScreen {
    fn get_pixel_color(&self, x: usize, y: usize, char_map: &CharSet, palette: ActivePalette) -> SRGB {
        let index = (x / 8) + (y / 8) * 40;
        let charcode = self.screen_chars[index];
        palette.glyph_pixel(char_map.glyph(charcode), x % 8, y % 8)
    }
}

impl CharSet {
    fn get_pixel_color(&self, x: usize, y: usize, palette: ActivePalette) -> SRGB {
        let char_code = x / 10 + (y / 10) * 16;
        let char_bits = self.chars[char_code];
        let char_x = x % 10;
        let char_y = y % 10;
        if char_x == 0 || char_x == 9 || char_y == 0 || char_y == 9 {
            let mut result = SRGB::from_rgb(0, 0, 0);
            if self.is_used[char_code] {
                result.g = 255;
            }
            if self.is_new[char_code] {
                result.r = 255;
            }
            return result;
        }
        palette.glyph_pixel(char_bits, char_x - 1, char_y - 1)
    }
}

impl Image for CharSet {
    fn width(&self) -> usize {
        128 + 15 + 15
    }

    fn height(&self) -> usize {
        128 + 15 + 15
    }

    fn get_pixel_color(&self, x: usize, y: usize) -> c64_colors::colors::SRGB {
        self.get_pixel_color(x, y, ActivePalette::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with_glyph(glyph: u64) -> State {
        let mut state = State::default();
        state.charset.update_char(0x20, glyph);
        state.charset.mark_used(0x20);
        state.text_screen.screen_chars = [0x20; 1000];
        state
    }

    fn rgb(color: Color) -> (u8, u8, u8) {
        let color = SRGB::from(color);
        (color.r, color.g, color.b)
    }

    fn pixel(state: &State, x: usize, y: usize) -> (u8, u8, u8) {
        let color = state.get_pixel_color(x, y);
        (color.r, color.g, color.b)
    }

    #[test]
    fn default_state_renders_white_on_black() {
        let state = state_with_glyph(0x8000_0000_0000_0000);
        assert_eq!(pixel(&state, 0, 0), rgb(Color::White));
        assert_eq!(pixel(&state, 1, 0), rgb(Color::Black));
        // The same bit pattern appears in the charset panel for slot $20.
        assert_eq!(pixel(&state, 321, 21), rgb(Color::White));
        assert_eq!(pixel(&state, 322, 21), rgb(Color::Black));
    }

    #[test]
    fn single_colour_palette_colours_screen_and_charset_panel() {
        let mut state = state_with_glyph(0x8000_0000_0000_0000);
        state.apply_single_palette(Color::Blue, Color::Yellow);

        assert_eq!(pixel(&state, 0, 0), rgb(Color::Yellow));
        assert_eq!(pixel(&state, 1, 0), rgb(Color::Blue));
        assert_eq!(pixel(&state, 321, 21), rgb(Color::Yellow));
        assert_eq!(pixel(&state, 322, 21), rgb(Color::Blue));
        // Unused canvas area follows the active background too.
        assert_eq!(pixel(&state, 500, 100), rgb(Color::Blue));
    }

    #[test]
    fn multicolour_palette_maps_two_bit_pairs_to_four_colours() {
        // Each row has four double-width pixels: 00, 01, 10, 11.
        let mut state = state_with_glyph(0x1B1B_1B1B_1B1B_1B1B);
        let palette = [Color::Black, Color::Red, Color::Green, Color::Blue];
        state.apply_multicolor_palette(palette);

        let expected = [
            Color::Black,
            Color::Black,
            Color::Red,
            Color::Red,
            Color::Green,
            Color::Green,
            Color::Blue,
            Color::Blue,
        ];
        for (x, color) in expected.iter().enumerate() {
            assert_eq!(
                pixel(&state, x, 0),
                rgb(*color),
                "screen pixel {x} has the wrong multicolour palette entry"
            );
        }
        assert_eq!(pixel(&state, 0, 7), rgb(Color::Black));
        assert_eq!(pixel(&state, 6, 7), rgb(Color::Blue));

        // Panel slot $20 repeats the same glyph with the same pairs.
        for (offset, color) in expected.iter().enumerate() {
            assert_eq!(
                pixel(&state, 321 + offset, 21),
                rgb(*color),
                "charset panel pixel {offset} has the wrong multicolour palette entry"
            );
        }
    }
}
