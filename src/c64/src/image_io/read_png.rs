use std::{fs::File, io, path::Path};

use png::ColorType;

use crate::image_container::DefaultImageContainer;

pub fn read_png(input_file_path: &str) -> DefaultImageContainer {
    try_read_png(input_file_path).unwrap()
}

pub fn try_read_png(input_file_path: impl AsRef<Path>) -> Result<DefaultImageContainer, io::Error> {
    let mut decoder = png::Decoder::new(File::open(input_file_path)?);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder
        .read_info()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    // Allocate the output buffer.
    let mut buf = vec![0; reader.output_buffer_size()];
    // Read the next frame. An APNG might contain multiple frames.
    let info = reader
        .next_frame(&mut buf)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

    let pixel_count = info.width as usize * info.height as usize;
    let buffer = match info.color_type {
        ColorType::Rgb => buf[..pixel_count * 3].to_vec(),
        ColorType::Rgba => buf[..pixel_count * 4]
            .chunks_exact(4)
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
            .collect(),
        ColorType::Grayscale => buf[..pixel_count]
            .iter()
            .flat_map(|&value| [value, value, value])
            .collect(),
        ColorType::GrayscaleAlpha => buf[..pixel_count * 2]
            .chunks_exact(2)
            .flat_map(|pixel| [pixel[0], pixel[0], pixel[0]])
            .collect(),
        ColorType::Indexed => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "indexed PNG output was not expanded to RGB",
            ));
        }
    };

    Ok(DefaultImageContainer {
        width: info.width as usize,
        height: info.height as usize,
        buffer,
        components_per_pixel: 3,
    })
}

#[cfg(test)]
mod tests {
    use std::{fs, io::BufWriter, path::PathBuf};

    use super::*;
    use crate::image_container::Image;

    fn write_test_png(name: &str, color_type: png::ColorType, data: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!("c64-read-png-{name}-{}.png", std::process::id()));
        let file = File::create(&path).unwrap();
        let mut encoder = png::Encoder::new(BufWriter::new(file), 2, 1);
        encoder.set_color(color_type);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(data).unwrap();
        path
    }

    #[test]
    fn reads_grayscale_pngs_as_rgb() {
        let path = write_test_png("gray", ColorType::Grayscale, &[10, 200]);
        let image = try_read_png(&path).unwrap();
        fs::remove_file(&path).unwrap();

        assert_eq!(image.components_per_pixel, 3);
        let dark = image.get_pixel_color(0, 0);
        assert_eq!((dark.r, dark.g, dark.b), (10, 10, 10));
        let light = image.get_pixel_color(1, 0);
        assert_eq!((light.r, light.g, light.b), (200, 200, 200));
    }

    #[test]
    fn reads_rgb_and_rgba_pngs_as_rgb() {
        let rgb_path = write_test_png("rgb", ColorType::Rgb, &[1, 2, 3, 4, 5, 6]);
        let rgb = try_read_png(&rgb_path).unwrap();
        fs::remove_file(&rgb_path).unwrap();
        assert_eq!(rgb.components_per_pixel, 3);
        let pixel = rgb.get_pixel_color(1, 0);
        assert_eq!((pixel.r, pixel.g, pixel.b), (4, 5, 6));

        let rgba_path = write_test_png("rgba", ColorType::Rgba, &[7, 8, 9, 255, 10, 11, 12, 0]);
        let rgba = try_read_png(&rgba_path).unwrap();
        fs::remove_file(&rgba_path).unwrap();
        assert_eq!(rgba.components_per_pixel, 3);
        let pixel = rgba.get_pixel_color(0, 0);
        assert_eq!((pixel.r, pixel.g, pixel.b), (7, 8, 9));
        let pixel = rgba.get_pixel_color(1, 0);
        assert_eq!((pixel.r, pixel.g, pixel.b), (10, 11, 12));
    }
}
