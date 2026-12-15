use std::{
    collections::HashMap,
    error, fmt, fs, io,
    path::{Path, PathBuf},
};

use c64::{
    image_container::{
        bit_char::{BitCharImage, BitEncodedChar},
        image_sequence::ImageSequence,
    },
    image_converter::{DitheredText, ImageConverter},
    image_io::read_png::try_read_png,
};
use c64_colors::colors::Color;

use crate::{
    builder::{frame::FrameBuilder, frames::EncodedFrames},
    command::{
        set_palette4::SetPalette4,
        update_chars::{UpdateChar, UpdateCharsU16Encoded},
        update_text_mode_screen::UpdateTextModeScreen,
        Command,
    },
    encoder::{
        transition::{choose_best_charset_update, choose_best_text_mode_update},
        Encoder,
    },
    evaluator::state::TextScreen,
};

/// One playback request made by the intro script for a frame resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackRange {
    pub offset: u16,
    pub count: u16,
}

/// How the intro script uses a registered frame resource.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceUsage {
    pub plays: Vec<PlaybackRange>,
}

/// A rendered frame directory such as `resources/render/001/` or
/// `resources/render/loading/`.
///
/// Frame PNGs must be numbered contiguously starting at either `0` or `1`. The
/// definition only records the ordered frame paths and frame count. PNG
/// decoding and encoding happen later, once the intro script is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderResource {
    path: PathBuf,
    frame_paths: Vec<PathBuf>,
}

impl RenderResource {
    pub fn from_path(path: impl AsRef<Path>) -> Result<Self, RenderResourceError> {
        let path = path.as_ref();
        let entries = fs::read_dir(path).map_err(|source| RenderResourceError::ReadDirectory {
            path: path.to_path_buf(),
            source,
        })?;

        let mut frames = Vec::<(usize, PathBuf)>::new();
        for entry in entries {
            let entry = entry.map_err(|source| RenderResourceError::ReadDirectoryEntry {
                path: path.to_path_buf(),
                source,
            })?;
            let frame_path = entry.path();
            if frame_path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_none_or(|extension| !extension.eq_ignore_ascii_case("png"))
            {
                continue;
            }
            let stem = frame_path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .ok_or_else(|| RenderResourceError::InvalidFrameName(frame_path.clone()))?;
            let number = stem
                .parse::<usize>()
                .map_err(|_| RenderResourceError::InvalidFrameName(frame_path.clone()))?;
            frames.push((number, frame_path));
        }

        if frames.is_empty() {
            return Err(RenderResourceError::NoFrames(path.to_path_buf()));
        }
        if frames.len() > u16::MAX as usize {
            return Err(RenderResourceError::TooManyFrames {
                path: path.to_path_buf(),
                count: frames.len(),
            });
        }

        frames.sort_by_key(|(number, _)| *number);
        let first = frames[0].0;
        if first > 1 {
            return Err(RenderResourceError::NonContiguous {
                path: path.to_path_buf(),
                expected: 1,
                found: first,
            });
        }
        for (index, (number, _)) in frames.iter().enumerate() {
            let expected = first + index;
            if *number != expected {
                return Err(RenderResourceError::NonContiguous {
                    path: path.to_path_buf(),
                    expected,
                    found: *number,
                });
            }
        }

        Ok(Self {
            path: path.to_path_buf(),
            frame_paths: frames.into_iter().map(|(_, frame_path)| frame_path).collect(),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn frame_count(&self) -> u16 {
        self.frame_paths.len() as u16
    }
}

#[derive(Debug)]
pub enum RenderResourceError {
    ReadDirectory {
        path: PathBuf,
        source: io::Error,
    },
    ReadDirectoryEntry {
        path: PathBuf,
        source: io::Error,
    },
    InvalidFrameName(PathBuf),
    NoFrames(PathBuf),
    NonContiguous {
        path: PathBuf,
        expected: usize,
        found: usize,
    },
    TooManyFrames {
        path: PathBuf,
        count: usize,
    },
    DecodeFrame {
        path: PathBuf,
        source: io::Error,
    },
    InvalidFrameSize {
        path: PathBuf,
        width: usize,
        height: usize,
    },
    NoStrategyFound,
}

impl fmt::Display for RenderResourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RenderResourceError::ReadDirectory { path, source } => {
                write!(f, "cannot read resource directory {}: {source}", path.display())
            }
            RenderResourceError::ReadDirectoryEntry { path, source } => {
                write!(
                    f,
                    "cannot read an entry in resource directory {}: {source}",
                    path.display()
                )
            }
            RenderResourceError::InvalidFrameName(path) => {
                write!(f, "invalid frame file name {}", path.display())
            }
            RenderResourceError::NoFrames(path) => {
                write!(f, "resource directory {} contains no PNG frames", path.display())
            }
            RenderResourceError::NonContiguous { path, expected, found } => write!(
                f,
                "resource directory {} is not contiguous: expected frame {expected}, found {found}",
                path.display()
            ),
            RenderResourceError::TooManyFrames { path, count } => write!(
                f,
                "resource directory {} contains {count} frames; the maximum is {}",
                path.display(),
                u16::MAX
            ),
            RenderResourceError::DecodeFrame { path, source } => {
                write!(f, "cannot decode frame {}: {source}", path.display())
            }
            RenderResourceError::InvalidFrameSize { path, width, height } => write!(
                f,
                "frame {} is {width}x{height}; only 160x100 images are supported",
                path.display()
            ),
            RenderResourceError::NoStrategyFound => write!(f, "no encoding strategy produced a resource"),
        }
    }
}

impl error::Error for RenderResourceError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            RenderResourceError::ReadDirectory { source, .. }
            | RenderResourceError::ReadDirectoryEntry { source, .. }
            | RenderResourceError::DecodeFrame { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// The encoded result for one frame resource.
#[derive(Debug, Clone)]
pub struct EncodedRenderResource {
    pub frames: EncodedFrames,
    pub strategy: &'static str,
}

/// Load and encode one rendered frame directory.
///
/// `usage` describes how the intro script plays the resource. Strategy
/// selection is still resource-local; the argument is the seam for
/// script-dependent encoding.
pub fn encode_render_resource(
    resource: &RenderResource,
    _usage: &ResourceUsage,
) -> Result<EncodedRenderResource, RenderResourceError> {
    let mut images = ImageSequence::<BitCharImage>::new();
    for frame_path in &resource.frame_paths {
        let image = try_read_png(frame_path).map_err(|source| RenderResourceError::DecodeFrame {
            path: frame_path.clone(),
            source,
        })?;
        if image.width != 160 || image.height != 100 {
            return Err(RenderResourceError::InvalidFrameSize {
                path: frame_path.clone(),
                width: image.width,
                height: image.height,
            });
        }
        images.push(DitheredText {}.convert(&image));
    }

    let possible_strategies = Strategy::all_possible_strategies(&images);
    let mut best_frames = None;
    let mut best_size = usize::MAX;
    let mut best_strategy_name = "";
    for strategy in possible_strategies {
        let name = strategy.name();
        let mut encoded = EncodedFrames::default();
        for frame in strategy.build_frames(&images) {
            encoded.frame(frame);
        }
        let solution_size = encoded.byte_size();
        if solution_size < best_size {
            best_size = solution_size;
            best_frames = Some(encoded);
            best_strategy_name = name;
        }
    }

    let frames = best_frames.ok_or(RenderResourceError::NoStrategyFound)?;
    Ok(EncodedRenderResource {
        frames,
        strategy: best_strategy_name,
    })
}

enum Strategy {
    OneCharmap,
    StaticWithDynamicCharset,
    Initial,
}

impl Strategy {
    fn all_possible_strategies(images: &ImageSequence<BitCharImage>) -> Vec<Strategy> {
        let mut result = vec![];
        let total_unique_chars = images.all_unique_chars().len();
        if total_unique_chars <= 256 {
            result.push(Strategy::OneCharmap);
        }

        let (static_offsets, unique_static_chars) = images.all_static_offsets_and_chars();
        let num_dynamic_offsets = images.images[0].chars.len() - static_offsets.len();
        let total_chars = unique_static_chars.len() + num_dynamic_offsets;
        if total_chars <= 256 {
            result.push(Strategy::StaticWithDynamicCharset);
        }

        result.push(Strategy::Initial);

        result
    }

    fn name(&self) -> &'static str {
        match self {
            Strategy::OneCharmap => "one_charmap",
            Strategy::StaticWithDynamicCharset => "static_with_dynamic_charset",
            Strategy::Initial => "initial",
        }
    }

    fn build_frames(&self, images: &ImageSequence<BitCharImage>) -> Vec<FrameBuilder> {
        match self {
            Strategy::Initial => build_frames_initial(images),
            Strategy::OneCharmap => build_frames_one_charmap(images),
            Strategy::StaticWithDynamicCharset => build_frames_static_with_dynamic_charset(images),
        }
    }
}

fn build_frames_initial(images: &ImageSequence<BitCharImage>) -> Vec<FrameBuilder> {
    let mut result = Vec::<FrameBuilder>::new();

    // Usages contains per encoded char which frames is using it. The list of frames is in sequential order.
    let mut usages = HashMap::<BitEncodedChar, Vec<usize>>::new();
    for (index, image) in images.iter().enumerate() {
        let frame = index + 1;
        let image_uniques = image.all_unique_chars();
        for bit_char in &image_uniques {
            usages.entry(*bit_char).or_default().push(frame);
        }
    }

    // Order the usages based on the number of frames a char covers.
    // pop the last (most frames) and find a location where it fits
    // Always add a leading and trailing frame to guarantee repeating zones.
    // continue until the usage list is empty. fail when more then 256 locations are needed.
    let mut usage_keys = usages.keys().map(|key| *key).collect::<Vec<BitEncodedChar>>();
    // Sort by usage count and then by character bits to make the generated data deterministic.
    usage_keys.sort_by_key(|key| (usages[key].len(), *key));
    let max_frame = images.len() + 1;
    let mut inner_result = Vec::<Vec<Option<BitEncodedChar>>>::default();
    // Per frame, the character slot that holds each glyph. This is the slot the screen must
    // reference; other slots may hold the same bits because of the dilation below.
    let mut slots_per_frame = vec![HashMap::<BitEncodedChar, u8>::new(); max_frame];
    while let Some(key) = usage_keys.pop() {
        let mut location = None;
        // improvement could be to do it per range of frames instead of a collection of frames.
        // This will find gabs and reduce the number of needed chars. Although keeping the possible repeating frames working requires the first and last frames to use the same loc. Perhaps we can do this as a post-process.
        let frames = &usages[&key];
        for (loc, frame_slots) in inner_result.iter().enumerate() {
            let mut loc_possible = true;
            for frame in frames {
                // A slot can only hold one glyph per frame.
                if matches!(frame_slots.get(*frame), Some(Some(_bit_char))) {
                    loc_possible = false;
                    break;
                }
                // After the last frame of a run the glyph is still displayed until the next
                // frame is written. Reserve that frame as well, so the slot cannot be reused
                // by another glyph while the old glyph is still visible.
                if is_usage_run_end(frames, *frame) && matches!(frame_slots.get(frame + 1), Some(Some(_bit_char))) {
                    loc_possible = false;
                    break;
                }
            }
            if loc_possible {
                location = Some(loc);
                break;
            }
        }

        let location = if let Some(location) = location {
            location
        } else {
            inner_result.push(vec![None; max_frame]);
            inner_result.len() - 1
        };
        for frame in frames {
            inner_result[location][*frame] = Some(key);
            slots_per_frame[*frame].insert(key, location as u8);
            if is_usage_run_end(frames, *frame) {
                if let Some(guard) = inner_result[location].get_mut(frame + 1) {
                    if guard.is_none() {
                        *guard = Some(key);
                    }
                }
            }
        }
    }
    assert!(
        inner_result.len() <= 256,
        "More characters needed for (animation vs algorithm): needed={}",
        inner_result.len()
    );

    // dilate the results.
    // Ensures all slots are filled, and ensures the first slot is not filled.
    for location in inner_result.iter_mut() {
        let mut current_bit_char = location.iter().find(|f| f.is_some()).unwrap().unwrap();
        for slot in location.iter_mut() {
            if let Some(new_bit_char) = slot {
                current_bit_char = *new_bit_char;
            } else {
                *slot = Some(current_bit_char);
            }
        }
        location[0] = None;
    }

    // Translate the result to a charmap per frame. Frame zero is filled with zeros to make it easier to detect changes.
    let mut charmap_per_frame = vec![vec![0; inner_result.len()]; images.len() + 1];
    for (index, location) in inner_result.iter().enumerate() {
        for (frame_index, bit_char) in location.iter().enumerate() {
            charmap_per_frame[frame_index][index] = bit_char.unwrap_or_default();
        }
    }

    // Extract the changes in the char map per frame.
    for frame in 1..=images.len() {
        let from_charset = &charmap_per_frame[frame - 1];
        let to_charset = &charmap_per_frame[frame];
        let (best_charmap_commands, _best_charmap_size) =
            choose_best_charset_update(&from_charset, &to_charset, frame != 1, false);

        let mut demo_frame = FrameBuilder::default();
        if frame == 1 {
            demo_frame.push(Command::SetPalette4(SetPalette4 {
                palette: [Color::Black, Color::White, Color::DarkGrey, Color::Grey],
            }));
        }
        demo_frame.extend(&best_charmap_commands);

        let image = &images[frame - 1];
        let text_mode_screen: UpdateTextModeScreen = create_text_mode_screen_from_slots(image, &slots_per_frame[frame]);
        let previous_text_mode_screen = if frame > 1 {
            let previous_image = &images[frame - 2];
            create_text_mode_screen_from_slots(previous_image, &slots_per_frame[frame - 1])
        } else {
            // TODO: find most used char in text_mode_screen.
            UpdateTextModeScreen::filled(0xFF)
        };

        // Character updates are applied while the previous frame is still visible. A slot that
        // is on screen at that moment must not change, or the animation shows a mix of old and
        // new glyphs.
        debug_assert!(
            from_charset
                .iter()
                .zip(to_charset.iter())
                .enumerate()
                .all(|(slot, (from, to))| from == to || !previous_text_mode_screen.chars.contains(&(slot as u8))),
            "frame {frame} updates a character slot that is still visible in the previous frame"
        );

        // Do not clear the text screen: the previous frame is still visible while commands are
        // processed, so a clear would flash the whole screen before the new characters are written.
        // RLE and partial updates only write the cells that actually change.
        let (commands, _) =
            choose_best_text_mode_update(&previous_text_mode_screen.chars, &text_mode_screen.chars, true, false);
        demo_frame.extend(&commands);
        result.push(demo_frame);
    }
    result
}

/// Returns true when `frame` is the last frame of a run of consecutive frames.
fn is_usage_run_end(frames: &[usize], frame: usize) -> bool {
    !frames.contains(&(frame + 1))
}

fn create_text_mode_screen_from_slots(
    image: &BitCharImage,
    slots: &HashMap<BitEncodedChar, u8>,
) -> UpdateTextModeScreen {
    let mut text_mode_screen = UpdateTextModeScreen::default();
    for (index, char_bits) in image.chars.iter().enumerate() {
        text_mode_screen.chars[index] = *slots
            .get(char_bits)
            .unwrap_or_else(|| panic!("no character slot assigned for glyph {char_bits:016X}"))
    }
    text_mode_screen
}

fn build_frames_one_charmap(images: &ImageSequence<BitCharImage>) -> Vec<FrameBuilder> {
    let mut result = vec![];

    let chars = images.all_unique_chars();
    let mut charmap = chars.into_iter().collect::<Vec<BitEncodedChar>>();
    charmap.sort();

    let mut text_screen = TextScreen::default();
    for (index, image) in images.iter().enumerate() {
        let mut frame_builder = FrameBuilder::default();
        let frame = index + 1;
        let mut new_text_screen = TextScreen::default();
        for (screen_index, char) in image.chars.iter().enumerate() {
            let screen_char = charmap
                .iter()
                .enumerate()
                .find(|(_screen_char, char_in_map)| char == *char_in_map)
                .unwrap()
                .0 as u8;
            new_text_screen.screen_chars[screen_index] = screen_char;
        }

        if frame == 1 {
            let (commands, _) =
                choose_best_text_mode_update(&text_screen.screen_chars, &new_text_screen.screen_chars, false, true);
            let update_charmap_commands = choose_best_charset_update(&charmap, &charmap, false, true).0;

            frame_builder.extend(&update_charmap_commands);
            frame_builder.extend(&commands);
        } else {
            let (commands, _) =
                choose_best_text_mode_update(&text_screen.screen_chars, &new_text_screen.screen_chars, true, true);

            frame_builder.extend(&commands);
        }
        text_screen.screen_chars = new_text_screen.screen_chars;

        result.push(frame_builder);
    }
    result
}

fn build_frames_static_with_dynamic_charset(images: &ImageSequence<BitCharImage>) -> Vec<FrameBuilder> {
    let mut result = vec![];
    let (static_offsets, static_chars) = images.all_static_offsets_and_chars();
    // build the screen chars.
    let mut text_screen = TextScreen::default();
    let mut dynamic_screen_char = static_chars.len() as u8;
    let mut charmap = static_chars.into_iter().collect::<Vec<BitEncodedChar>>();
    charmap.sort();

    for (offset, char) in images[0].chars.iter().enumerate() {
        let screen_char = if static_offsets.contains(&offset) {
            charmap
                .iter()
                .enumerate()
                .filter(|(_screen_char, char_b)| *char_b == char)
                .map(|(screen_char, _char_b)| screen_char as u8)
                .next()
                .unwrap()
        } else {
            let screen_char = dynamic_screen_char;
            charmap.push(*char);
            dynamic_screen_char += 1;
            screen_char
        };
        text_screen.screen_chars[offset] = screen_char;
    }

    let (initial_commands, _) =
        choose_best_text_mode_update(&text_screen.screen_chars, &text_screen.screen_chars, false, true);
    let update_charmap_commands = choose_best_charset_update(&charmap, &charmap, false, true).0;

    for (index, image) in images.iter().enumerate() {
        let mut frame_builder = FrameBuilder::default();
        let frame = index + 1;
        if frame == 1 {
            frame_builder.extend(&update_charmap_commands);
            frame_builder.extend(&initial_commands);
        } else {
            let mut char_updates = vec![];
            for (offset, char) in image.chars.iter().enumerate() {
                if static_offsets.contains(&offset) {
                    continue;
                }

                let prev_char = images[index - 1].chars[offset];
                if prev_char == *char {
                    // Char is the same as previous frame
                    continue;
                }

                char_updates.push(UpdateChar {
                    char: text_screen.screen_chars[offset],
                    data: *char,
                });
            }
            if !char_updates.is_empty() {
                frame_builder.push(Command::UpdateCharsU16Encoded(UpdateCharsU16Encoded {
                    chars: char_updates.clone(),
                }));
            }
        }

        result.push(frame_builder);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("c64-render-resource-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn frame_discovery_sorts_numbered_pngs() {
        let path = temp_dir("sort");
        fs::write(path.join("0002.png"), []).unwrap();
        fs::write(path.join("0001.png"), []).unwrap();
        fs::write(path.join("notes.txt"), []).unwrap();

        let resource = RenderResource::from_path(&path).unwrap();
        assert_eq!(resource.frame_count(), 2);
        assert_eq!(resource.frame_paths, vec![path.join("0001.png"), path.join("0002.png")]);

        fs::remove_dir_all(path).unwrap();

        let zero_based = temp_dir("zero-based");
        fs::write(zero_based.join("0001.png"), []).unwrap();
        fs::write(zero_based.join("0000.png"), []).unwrap();
        let resource = RenderResource::from_path(&zero_based).unwrap();
        assert_eq!(resource.frame_count(), 2);
        assert_eq!(
            resource.frame_paths,
            vec![zero_based.join("0000.png"), zero_based.join("0001.png")]
        );
        fs::remove_dir_all(zero_based).unwrap();
    }

    #[test]
    fn frame_discovery_rejects_missing_empty_and_non_contiguous_directories() {
        let missing = std::env::temp_dir().join("c64-render-resource-does-not-exist");
        let _ = fs::remove_dir_all(&missing);
        assert!(matches!(
            RenderResource::from_path(&missing),
            Err(RenderResourceError::ReadDirectory { .. })
        ));

        let empty = temp_dir("empty");
        assert!(matches!(
            RenderResource::from_path(&empty),
            Err(RenderResourceError::NoFrames(_))
        ));
        fs::remove_dir_all(empty).unwrap();

        let gap = temp_dir("gap");
        fs::write(gap.join("0001.png"), []).unwrap();
        fs::write(gap.join("0003.png"), []).unwrap();
        assert!(matches!(
            RenderResource::from_path(&gap),
            Err(RenderResourceError::NonContiguous {
                expected: 2,
                found: 3,
                ..
            })
        ));
        fs::remove_dir_all(gap).unwrap();

        let bad_name = temp_dir("bad-name");
        fs::write(bad_name.join("frame.png"), []).unwrap();
        assert!(matches!(
            RenderResource::from_path(&bad_name),
            Err(RenderResourceError::InvalidFrameName(_))
        ));
        fs::remove_dir_all(bad_name).unwrap();
    }

    #[test]
    fn encoding_reports_invalid_png_frames() {
        let path = temp_dir("decode");
        fs::write(path.join("0001.png"), b"not a png").unwrap();

        let resource = RenderResource::from_path(&path).unwrap();
        let error = encode_render_resource(&resource, &ResourceUsage::default()).unwrap_err();
        match error {
            RenderResourceError::DecodeFrame { path: frame_path, .. } => {
                assert_eq!(frame_path, path.join("0001.png"));
            }
            other => panic!("unexpected error: {other}"),
        }

        fs::remove_dir_all(path).unwrap();
    }
}
