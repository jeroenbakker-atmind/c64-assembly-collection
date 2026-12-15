use std::{fs::File, io, path::Path};

use png::ColorType;

use crate::image_container::DefaultImageContainer;

pub fn read_png(input_file_path: &str) -> DefaultImageContainer {
    try_read_png(input_file_path).unwrap()
}

pub fn try_read_png(input_file_path: impl AsRef<Path>) -> Result<DefaultImageContainer, io::Error> {
    let decoder = png::Decoder::new(File::open(input_file_path)?);
    let mut reader = decoder
        .read_info()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    // Allocate the output buffer.
    let mut buf = vec![0; reader.output_buffer_size()];
    // Read the next frame. An APNG might contain multiple frames.
    let info = reader
        .next_frame(&mut buf)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

    let components_per_pixel = if info.color_type == ColorType::Rgba { 4 } else { 3 };

    Ok(DefaultImageContainer {
        width: info.width as usize,
        height: info.height as usize,

        buffer: buf.clone(),
        components_per_pixel,
    })
}
