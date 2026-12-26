use crate::image_container::{bit_char::BitCharImage, resize::resize_box, Image};

use super::ImageConverter;

/// Discrete screen angle for the newsprint line filter.
///
/// Only multiples of 45 degrees are supported so the line screen stays aligned
/// with the 8x8 character grid. Lines are undirected, so opposite angles select
/// the same screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NewsprintRotation {
    #[default]
    Deg0,
    Deg45,
    Deg90,
    Deg135,
    Deg180,
    Deg225,
    Deg270,
    Deg315,
}

impl NewsprintRotation {
    pub fn degrees(self) -> u16 {
        match self {
            NewsprintRotation::Deg0 => 0,
            NewsprintRotation::Deg45 => 45,
            NewsprintRotation::Deg90 => 90,
            NewsprintRotation::Deg135 => 135,
            NewsprintRotation::Deg180 => 180,
            NewsprintRotation::Deg225 => 225,
            NewsprintRotation::Deg270 => 270,
            NewsprintRotation::Deg315 => 315,
        }
    }

    /// Coordinate perpendicular to the lines, used to pick the line phase.
    fn line_coordinate(self, x: isize, y: isize) -> isize {
        match self.degrees() % 180 {
            0 => y,
            45 => x + y,
            90 => x,
            135 => x - y,
            _ => unreachable!("rotation is always a multiple of 45 degrees"),
        }
    }
}

/// Line thickness, and screening period, of the newsprint filter in pixels.
///
/// The screen has one threshold level per pixel across the period, so raising
/// luminance widens the white lines in whole-pixel steps without introducing
/// dots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NewsprintThickness {
    #[default]
    TwoPixels,
    ThreePixels,
    FourPixels,
}

impl NewsprintThickness {
    pub fn pixels(self) -> usize {
        match self {
            NewsprintThickness::TwoPixels => 2,
            NewsprintThickness::ThreePixels => 3,
            NewsprintThickness::FourPixels => 4,
        }
    }
}

/// Convert a 320x200 image, or a 160x100 image box-rescaled to 320x200, to a
/// single-colour newsprint line screen.
///
/// This follows GIMP's newsprint line spot function: Rec. 601 luminance is
/// compared with a threshold that is constant along each line and ordered
/// outward from the center of the line pitch. Only luminance is used, and
/// pure lines are produced without halftone dots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewsprintText {
    pub rotation: NewsprintRotation,
    pub thickness: NewsprintThickness,
}

impl NewsprintText {
    pub fn new(rotation: NewsprintRotation, thickness: NewsprintThickness) -> Self {
        Self { rotation, thickness }
    }

    fn threshold(&self, x: usize, y: usize) -> u8 {
        let period = self.thickness.pixels();
        let coordinate = self.rotation.line_coordinate(x as isize, y as isize);
        let phase = coordinate.rem_euclid(period as isize) as usize;
        let distance = |phase: usize| (2 * phase as isize - (period as isize - 1)).unsigned_abs();
        let phase_distance = distance(phase);
        // Order phases from the center of the pitch outward so a growing line
        // extends to both sides. Ties keep the lower phase first.
        let rank = (0..period)
            .filter(|&other| {
                let other_distance = distance(other);
                other_distance < phase_distance || (other_distance == phase_distance && other < phase)
            })
            .count() as u32;

        // Put each phase at the center of its equal share of the luminance
        // range: for 2 px the transitions sit at 63 and 191, for 3 px at 42,
        // 127 and 212, and for 4 px at 31, 95, 159 and 223. Thresholds are
        // constant along a line, so tones change line thickness rather than
        // producing dots.
        (((2 * rank + 1) * 255) / (2 * period as u32)) as u8
    }

    fn convert_320x200(&self, input: &dyn Image) -> BitCharImage {
        let mut bit_char_image = BitCharImage::new(320 / 8, 200 / 8);

        for y in 0..200 {
            for x in 0..320 {
                let color = input.get_pixel_color(x, y);
                if color.luminance() > self.threshold(x, y) {
                    bit_char_image.set_pixel_color(x, y);
                }
            }
        }

        bit_char_image
    }
}

impl Default for NewsprintText {
    fn default() -> Self {
        Self::new(NewsprintRotation::default(), NewsprintThickness::default())
    }
}

impl ImageConverter for NewsprintText {
    type ResultType = BitCharImage;

    fn convert(&self, input: &dyn Image) -> Self::ResultType {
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

    const ROTATIONS: [NewsprintRotation; 8] = [
        NewsprintRotation::Deg0,
        NewsprintRotation::Deg45,
        NewsprintRotation::Deg90,
        NewsprintRotation::Deg135,
        NewsprintRotation::Deg180,
        NewsprintRotation::Deg225,
        NewsprintRotation::Deg270,
        NewsprintRotation::Deg315,
    ];

    const THICKNESSES: [NewsprintThickness; 3] = [
        NewsprintThickness::TwoPixels,
        NewsprintThickness::ThreePixels,
        NewsprintThickness::FourPixels,
    ];

    fn image(width: usize, height: usize, pixel: impl Fn(usize, usize) -> SRGB) -> SRGBImageContainer {
        let mut buffer = Vec::with_capacity(width * height);
        for y in 0..height {
            for x in 0..width {
                buffer.push(pixel(x, y));
            }
        }
        SRGBImageContainer { width, height, buffer }
    }

    fn uniform(value: u8) -> SRGBImageContainer {
        image(320, 200, |_, _| SRGB::from_rgb(value, value, value))
    }

    fn is_set(result: &BitCharImage, x: usize, y: usize) -> bool {
        result.get_pixel_color(x, y).r > 0x7F
    }

    #[test]
    fn black_and_white_remain_flat_for_every_rotation_and_thickness() {
        assert_eq!(
            ROTATIONS.map(NewsprintRotation::degrees),
            [0, 45, 90, 135, 180, 225, 270, 315]
        );

        for rotation in ROTATIONS {
            for thickness in THICKNESSES {
                let converter = NewsprintText::new(rotation, thickness);
                let black = converter.convert(&uniform(0));
                let white = converter.convert(&uniform(255));

                assert_eq!((black.width(), black.height()), (320, 200));
                assert!(
                    black.chars.iter().all(|&glyph| glyph == 0),
                    "{rotation:?} {thickness:?}"
                );
                assert!(
                    white.chars.iter().all(|&glyph| glyph == u64::MAX),
                    "{rotation:?} {thickness:?}"
                );
            }
        }
    }

    #[test]
    fn horizontal_lines_grow_with_luminance_and_thickness() {
        let two = NewsprintText::new(NewsprintRotation::Deg0, NewsprintThickness::TwoPixels).convert(&uniform(128));
        for y in 0..24 {
            for x in [0, 7, 8, 123, 319] {
                assert_eq!(is_set(&two, x, y), y % 2 == 0, "2 px screen at ({x}, {y})");
            }
        }

        let three_dark =
            NewsprintText::new(NewsprintRotation::Deg0, NewsprintThickness::ThreePixels).convert(&uniform(100));
        let three_bright =
            NewsprintText::new(NewsprintRotation::Deg0, NewsprintThickness::ThreePixels).convert(&uniform(150));
        for y in 0..24 {
            for x in [0, 123, 319] {
                assert_eq!(is_set(&three_dark, x, y), y % 3 == 1, "3 px dark at ({x}, {y})");
                assert_eq!(is_set(&three_bright, x, y), y % 3 != 2, "3 px bright at ({x}, {y})");
            }
        }

        let four_dark =
            NewsprintText::new(NewsprintRotation::Deg0, NewsprintThickness::FourPixels).convert(&uniform(100));
        let four_bright =
            NewsprintText::new(NewsprintRotation::Deg0, NewsprintThickness::FourPixels).convert(&uniform(180));
        for y in 0..24 {
            for x in [0, 123, 319] {
                assert_eq!(
                    is_set(&four_dark, x, y),
                    y % 4 == 1 || y % 4 == 2,
                    "4 px dark at ({x}, {y})"
                );
                assert_eq!(is_set(&four_bright, x, y), y % 4 < 3, "4 px bright at ({x}, {y})");
            }
        }
    }

    #[test]
    fn line_phases_grow_from_the_center_outward() {
        // 3 px pitch: center phase 1, then left phase 0, then right phase 2.
        let three = |level| {
            NewsprintText::new(NewsprintRotation::Deg0, NewsprintThickness::ThreePixels).convert(&uniform(level))
        };
        assert_eq!(is_set(&three(50), 0, 0), false);
        assert_eq!(is_set(&three(50), 0, 1), true);
        assert_eq!(is_set(&three(50), 0, 2), false);
        assert_eq!(is_set(&three(140), 0, 0), true);
        assert_eq!(is_set(&three(140), 0, 1), true);
        assert_eq!(is_set(&three(140), 0, 2), false);

        // 4 px pitch: center pair 1,2, then outer phases 0 and 3.
        let four = |level| {
            NewsprintText::new(NewsprintRotation::Deg0, NewsprintThickness::FourPixels).convert(&uniform(level))
        };
        for (level, expected) in [
            (50, [false, true, false, false]),
            (100, [false, true, true, false]),
            (170, [true, true, true, false]),
            (230, [true, true, true, true]),
        ] {
            let result = four(level);
            for (phase, expected) in expected.into_iter().enumerate() {
                assert_eq!(is_set(&result, 0, phase), expected, "4 px level {level} phase {phase}");
            }
        }
    }

    #[test]
    fn upscales_160x100_frames_to_320x200() {
        let input = image(160, 100, |x, y| {
            if x == 3 && y == 4 {
                SRGB::from_rgb(255, 255, 255)
            } else {
                SRGB::from_rgb(0, 0, 0)
            }
        });

        for rotation in ROTATIONS {
            for thickness in THICKNESSES {
                let result = NewsprintText::new(rotation, thickness).convert(&input);

                assert_eq!((result.width(), result.height()), (320, 200));
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    assert!(
                        is_set(&result, 3 * 2 + dx, 4 * 2 + dy),
                        "{rotation:?} {thickness:?} lost upscaled pixel at ({dx}, {dy})"
                    );
                }
                assert!(
                    !is_set(&result, 3 * 2 - 1, 4 * 2),
                    "{rotation:?} {thickness:?} leaked left of upscaled pixel"
                );
                assert!(
                    !is_set(&result, 3 * 2 + 2, 4 * 2),
                    "{rotation:?} {thickness:?} leaked right of upscaled pixel"
                );
                assert!(
                    !is_set(&result, 3 * 2, 4 * 2 - 1),
                    "{rotation:?} {thickness:?} leaked above upscaled pixel"
                );
                assert!(
                    !is_set(&result, 3 * 2, 4 * 2 + 2),
                    "{rotation:?} {thickness:?} leaked below upscaled pixel"
                );
            }
        }
    }

    #[test]
    fn rotation_selects_horizontal_vertical_and_diagonal_lines() {
        let two = |rotation| NewsprintText::new(rotation, NewsprintThickness::TwoPixels).convert(&uniform(128));

        let vertical = two(NewsprintRotation::Deg90);
        for y in [0, 1, 7] {
            for x in 0..24 {
                assert_eq!(is_set(&vertical, x, y), x % 2 == 0, "vertical screen at ({x}, {y})");
            }
        }

        let diagonal_two = two(NewsprintRotation::Deg45);
        for y in 0..24 {
            for x in 0..24 {
                assert_eq!(
                    is_set(&diagonal_two, x, y),
                    (x + y) % 2 == 0,
                    "45 degree 2 px screen at ({x}, {y})"
                );
            }
        }

        let three = |rotation| NewsprintText::new(rotation, NewsprintThickness::ThreePixels).convert(&uniform(100));
        let diagonal_up = three(NewsprintRotation::Deg45);
        let diagonal_down = three(NewsprintRotation::Deg135);
        for y in 0..24 {
            for x in 0..24 {
                assert_eq!(
                    is_set(&diagonal_up, x, y),
                    (x + y) % 3 == 1,
                    "45 degree 3 px screen at ({x}, {y})"
                );
                assert_eq!(
                    is_set(&diagonal_down, x, y),
                    (x as isize - y as isize).rem_euclid(3) == 1,
                    "135 degree 3 px screen at ({x}, {y})"
                );
            }
        }
        assert_ne!(is_set(&diagonal_up, 0, 1), is_set(&diagonal_down, 0, 1));
    }

    #[test]
    fn opposite_rotations_share_the_same_line_screen() {
        let input = uniform(100);
        for (first, second) in [
            (NewsprintRotation::Deg0, NewsprintRotation::Deg180),
            (NewsprintRotation::Deg45, NewsprintRotation::Deg225),
            (NewsprintRotation::Deg90, NewsprintRotation::Deg270),
            (NewsprintRotation::Deg135, NewsprintRotation::Deg315),
        ] {
            for thickness in THICKNESSES {
                let first = NewsprintText::new(first, thickness).convert(&input);
                let second = NewsprintText::new(second, thickness).convert(&input);
                assert_eq!(first.chars, second.chars, "{thickness:?}");
            }
        }
    }

    #[test]
    fn uses_rec601_luminance_instead_of_rgb_average() {
        // Blue has Rec. 601 luminance 29: below both thresholds of a 2 px
        // screen, even though its channel average (85) would clear phase 0's
        // threshold of 63.
        let blue = NewsprintText::new(NewsprintRotation::Deg0, NewsprintThickness::TwoPixels).convert(&image(
            320,
            200,
            |_, _| SRGB::from_rgb(0, 0, 255),
        ));
        assert!(!is_set(&blue, 0, 0));
        assert!(!is_set(&blue, 0, 1));

        // Green has Rec. 601 luminance 150, so it converts exactly like grey
        // 150 and only lights phases whose threshold lies below 150.
        let green = NewsprintText::new(NewsprintRotation::Deg45, NewsprintThickness::ThreePixels).convert(&image(
            320,
            200,
            |_, _| SRGB::from_rgb(0, 255, 0),
        ));
        let grey = NewsprintText::new(NewsprintRotation::Deg45, NewsprintThickness::ThreePixels).convert(&uniform(150));
        assert_eq!(green.chars, grey.chars);
        assert!(is_set(&green, 0, 0));
        assert!(is_set(&green, 1, 0));
        assert!(!is_set(&green, 2, 0));
    }

    #[test]
    #[should_panic(expected = "Only images with resolution of 320x200 or 160x100 are supported")]
    fn rejects_other_frame_sizes() {
        let wrong = image(320, 100, |_, _| SRGB::from_rgb(128, 128, 128));
        let _ = NewsprintText::default().convert(&wrong);
    }
}
