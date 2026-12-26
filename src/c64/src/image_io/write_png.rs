use std::{
    fs::File,
    io::{self, BufWriter},
    path::Path,
};

use crate::image_container::Image;

pub fn write_png(output_path: &str, image: &dyn Image) {
    try_write_png(output_path, image).unwrap();
}

/// Fallible PNG writer used by build-time debug exports.
pub fn try_write_png(output_path: impl AsRef<Path>, image: &dyn Image) -> io::Result<()> {
    let path = output_path.as_ref();
    let file = File::create(path)?;
    let ref mut w = BufWriter::new(file);
    let mut encoder = png::Encoder::new(w, image.width() as u32, image.height() as u32); // Width is 2 pixels and height is 1.
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_source_gamma(png::ScaledFloat::from_scaled(45455)); // 1.0 / 2.2, scaled by 100000
    encoder.set_source_gamma(png::ScaledFloat::new(1.0 / 2.2)); // 1.0 / 2.2, unscaled, but rounded
    let source_chromaticities = png::SourceChromaticities::new(
        // Using unscaled instantiation here
        (0.31270, 0.32900),
        (0.64000, 0.33000),
        (0.30000, 0.60000),
        (0.15000, 0.06000),
    );
    encoder.set_source_chromaticities(source_chromaticities);
    let mut writer = encoder.write_header()?;
    let mut data = Vec::<u8>::with_capacity(image.width() * image.height() * 3);
    for y in 0..image.height() {
        for x in 0..image.width() {
            let color = image.get_pixel_color(x, y);
            data.push(color.r);
            data.push(color.g);
            data.push(color.b);
        }
    }

    writer.write_image_data(&data)?;
    writer.finish()?;
    Ok(())
}
