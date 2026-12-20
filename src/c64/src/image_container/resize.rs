use c64_colors::colors::SRGB;

use super::{Image, SRGBImageContainer};

struct Tap {
    index: usize,
    weight: f64,
}

fn box_taps(source_len: usize, target_len: usize) -> Vec<Vec<Tap>> {
    assert!(source_len > 0 && target_len > 0);
    let scale = source_len as f64 / target_len as f64;
    (0..target_len)
        .map(|target| {
            let start = target as f64 * scale;
            let end = (target + 1) as f64 * scale;
            let first = start.floor() as usize;
            let last = ((end.ceil() as usize).saturating_sub(1)).min(source_len - 1);
            (first..=last)
                .filter_map(|source| {
                    let overlap = end.min((source + 1) as f64) - start.max(source as f64);
                    (overlap > 0.0).then_some(Tap {
                        index: source,
                        weight: overlap,
                    })
                })
                .collect()
        })
        .collect()
}

/// Rescale an image to `target_width` x `target_height` with a box filter.
///
/// Every destination pixel is the area-weighted average of the source pixels
/// covered by its footprint. A 160x100 source rescaled to 320x200 therefore
/// replicates each source pixel into a 2x2 block.
pub fn resize_box(input: &dyn Image, target_width: usize, target_height: usize) -> SRGBImageContainer {
    let source_width = input.width();
    let source_height = input.height();
    let x_taps = box_taps(source_width, target_width);
    let y_taps = box_taps(source_height, target_height);
    let mut buffer = Vec::with_capacity(target_width * target_height);

    for y_taps in &y_taps {
        for x_taps in &x_taps {
            let mut r = 0.0;
            let mut g = 0.0;
            let mut b = 0.0;
            let mut total_weight = 0.0;
            for y_tap in y_taps {
                for x_tap in x_taps {
                    let color = input.get_pixel_color(x_tap.index, y_tap.index);
                    let weight = x_tap.weight * y_tap.weight;
                    r += color.r as f64 * weight;
                    g += color.g as f64 * weight;
                    b += color.b as f64 * weight;
                    total_weight += weight;
                }
            }
            buffer.push(SRGB::from_rgb(
                (r / total_weight).round().clamp(0.0, 255.0) as u8,
                (g / total_weight).round().clamp(0.0, 255.0) as u8,
                (b / total_weight).round().clamp(0.0, 255.0) as u8,
            ));
        }
    }

    SRGBImageContainer {
        width: target_width,
        height: target_height,
        buffer,
    }
}

#[cfg(test)]
mod tests {
    use c64_colors::colors::SRGB;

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
    fn resize_160x100_to_320x200_replicates_pixels_in_2x2_blocks() {
        let input = image(160, 100, |x, y| {
            SRGB::from_rgb((x % 251) as u8, (y % 241) as u8, ((x + y) % 256) as u8)
        });
        let resized = resize_box(&input, 320, 200);

        assert_eq!(resized.width, 320);
        assert_eq!(resized.height, 200);
        for y in 0..100 {
            for x in 0..160 {
                let expected = input.get_pixel_color(x, y);
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let actual = resized.get_pixel_color(x * 2 + dx, y * 2 + dy);
                    assert_eq!((actual.r, actual.g, actual.b), (expected.r, expected.g, expected.b));
                }
            }
        }
    }

    #[test]
    fn resize_identity_preserves_pixels() {
        let input = image(4, 3, |x, y| SRGB::from_rgb((x * 20) as u8, (y * 30) as u8, 7));
        let resized = resize_box(&input, 4, 3);

        for y in 0..3 {
            for x in 0..4 {
                let expected = input.get_pixel_color(x, y);
                let actual = resized.get_pixel_color(x, y);
                assert_eq!((actual.r, actual.g, actual.b), (expected.r, expected.g, expected.b));
            }
        }
    }
}
