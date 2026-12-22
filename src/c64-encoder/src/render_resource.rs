use std::{
    collections::{BTreeMap, HashMap},
    error, fmt, fs, io,
    path::{Path, PathBuf},
};

use crate::{
    builder::{frame::FrameBuilder, frames::EncodedFrames},
    charmap::encoding::{best_encoding, CharEncoding},
    command::{
        update_chars::{UpdateChar, UpdateCharsU16Encoded},
        update_chars_1x1::{UpdateChar1x1, UpdateChars1x1Encoded},
        update_chars_1x2::{UpdateChar1x2, UpdateChars1x2Encoded},
        update_text_mode_screen::UpdateTextModeScreen,
        Command,
    },
    encoder::{
        transition::{
            charset_delta_cost_for_changed_slots_with_encoding, choose_best_charset_update_with_encoding,
            choose_best_text_mode_update,
        },
        Encoder,
    },
    evaluator::state::TextScreen,
};
use c64::{
    image_container::{
        bit_char::{BitCharImage, BitEncodedChar},
        image_sequence::ImageSequence,
    },
    image_converter::{DitheredText, DitheringMode, ImageConverter, MulticolorText},
    image_io::read_png::try_read_png,
};
use c64_colors::palette::Palette4;

/// How a frame resource's greyscale image data is interpreted by the VIC-II.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceMode {
    /// Single-colour text mode, bright pixels above 127.
    BlackWhite,
    /// Single-colour text mode with 2x2 ordered dithering, applied per pixel.
    BlackWhiteBayer2x2,
    /// Single-colour text mode with 4x4 ordered dithering, applied per pixel.
    BlackWhiteBayer4x4,
    /// Multicolour text mode quantized against `palette`, with no dithering.
    Multicolor(Palette4),
    /// Multicolour text mode with 2x2 ordered dithering against `palette`.
    MulticolorBayer2x2(Palette4),
    /// Multicolour text mode with 4x4 ordered dithering against `palette`.
    MulticolorBayer4x4(Palette4),
}

impl ResourceMode {
    pub fn is_multicolor(self) -> bool {
        matches!(
            self,
            ResourceMode::Multicolor(_) | ResourceMode::MulticolorBayer2x2(_) | ResourceMode::MulticolorBayer4x4(_)
        )
    }

    /// The playback colours a multicolour mode quantizes against, or `None`
    /// for the single-colour modes.
    fn palette(self) -> Option<Palette4> {
        match self {
            ResourceMode::Multicolor(palette)
            | ResourceMode::MulticolorBayer2x2(palette)
            | ResourceMode::MulticolorBayer4x4(palette) => Some(palette),
            ResourceMode::BlackWhite | ResourceMode::BlackWhiteBayer2x2 | ResourceMode::BlackWhiteBayer4x4 => None,
        }
    }

    fn dithering(self) -> DitheringMode {
        match self {
            ResourceMode::BlackWhite | ResourceMode::Multicolor(_) => DitheringMode::None,
            ResourceMode::BlackWhiteBayer2x2 | ResourceMode::MulticolorBayer2x2(_) => DitheringMode::Bayer2x2,
            ResourceMode::BlackWhiteBayer4x4 | ResourceMode::MulticolorBayer4x4(_) => DitheringMode::Bayer4x4,
        }
    }
}

impl fmt::Display for ResourceMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ResourceMode::BlackWhite => "black-and-white",
            ResourceMode::BlackWhiteBayer2x2 => "black-and-white Bayer 2x2",
            ResourceMode::BlackWhiteBayer4x4 => "black-and-white Bayer 4x4",
            ResourceMode::Multicolor(_) => "multicolour",
            ResourceMode::MulticolorBayer2x2(_) => "multicolour Bayer 2x2",
            ResourceMode::MulticolorBayer4x4(_) => "multicolour Bayer 4x4",
        })
    }
}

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
/// Frame PNGs must be numbered contiguously starting at either `0` or `1` and
/// must all share a single resolution; a resource may not mix frames of
/// different resolutions. Single-colour modes accept 320x200 or 160x100
/// frames; 160x100 frames are box-filter rescaled to 320x200 during encoding.
/// Multicolour modes require exactly 160x100 frames. The definition only
/// records the ordered frame paths and frame count. PNG decoding and encoding
/// happen later, once the intro script is known.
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
    InvalidFrameSizeForMode {
        path: PathBuf,
        width: usize,
        height: usize,
        mode: ResourceMode,
    },
    MixedResolution {
        path: PathBuf,
        image_number: usize,
        width: usize,
        height: usize,
        base_width: usize,
        base_height: usize,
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
                "frame {} is {width}x{height}; only 320x200 and 160x100 images are supported",
                path.display()
            ),
            RenderResourceError::InvalidFrameSizeForMode {
                path,
                width,
                height,
                mode,
            } => write!(
                f,
                "frame {} is {width}x{height}; {mode} requires 160x100 images",
                path.display()
            ),
            RenderResourceError::MixedResolution {
                path,
                image_number,
                width,
                height,
                base_width,
                base_height,
            } => write!(
                f,
                "resource directory {} mixes resolutions: image {image_number} is {width}x{height}, \
                 but the resource starts with {base_width}x{base_height}",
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
/// The encoded stream contains screen and charset updates only; the intro
/// script owns the palette and VIC-II mode switch. `mode` selects how each
/// greyscale frame is interpreted. `usage` describes how the intro script plays
/// the resource. Strategy selection is still resource-local; the argument is
/// the seam for script-dependent encoding.
pub fn encode_render_resource(
    resource: &RenderResource,
    mode: ResourceMode,
    _usage: &ResourceUsage,
) -> Result<EncodedRenderResource, RenderResourceError> {
    let mut images = ImageSequence::<BitCharImage>::new();
    let mut base_size: Option<(usize, usize)> = None;
    for (index, frame_path) in resource.frame_paths.iter().enumerate() {
        let image = try_read_png(frame_path).map_err(|source| RenderResourceError::DecodeFrame {
            path: frame_path.clone(),
            source,
        })?;
        let size = (image.width, image.height);
        if let Some(base) = base_size {
            if base != size {
                // Frame names are validated to be numeric in RenderResource::from_path.
                let image_number = frame_path
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .and_then(|stem| stem.parse::<usize>().ok())
                    .unwrap_or(index);
                return Err(RenderResourceError::MixedResolution {
                    path: resource.path.clone(),
                    image_number,
                    width: size.0,
                    height: size.1,
                    base_width: base.0,
                    base_height: base.1,
                });
            }
        } else {
            base_size = Some(size);
        }
        if mode.is_multicolor() {
            if (image.width, image.height) != (160, 100) {
                return Err(RenderResourceError::InvalidFrameSizeForMode {
                    path: frame_path.clone(),
                    width: image.width,
                    height: image.height,
                    mode,
                });
            }
        } else if !matches!((image.width, image.height), (320, 200) | (160, 100)) {
            return Err(RenderResourceError::InvalidFrameSize {
                path: frame_path.clone(),
                width: image.width,
                height: image.height,
            });
        }
        let converted = if let Some(palette) = mode.palette() {
            MulticolorText::new(mode.dithering(), palette).convert(&image)
        } else {
            DitheredText::new(mode.dithering()).convert(&image)
        };
        images.push(converted);
    }

    // Pick the most compressed charset encoding that represents every glyph in
    // the resource losslessly: 2x2 blocks, then 1x2 rows, then the raw 1x1
    // glyph. Per-pixel dithered glyphs fit neither compression and select 1x1,
    // so their detail survives to the charset; multicolour glyphs have
    // duplicated rows and select 1x2.
    let char_encoding = best_encoding(images.iter().flat_map(|image| image.chars.iter().copied()));
    let possible_strategies = Strategy::all_possible_strategies(&images);
    let mut best_frames = None;
    let mut best_size = usize::MAX;
    let mut best_strategy_name = "";
    for strategy in possible_strategies {
        let name = strategy.name();
        let mut encoded = EncodedFrames {
            char_encoding,
            ..EncodedFrames::default()
        };
        for frame in strategy.build_frames_with_encoding(&images, char_encoding) {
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

    #[cfg(test)]
    fn build_frames(&self, images: &ImageSequence<BitCharImage>) -> Vec<FrameBuilder> {
        self.build_frames_with_encoding(images, CharEncoding::TwoByTwo)
    }

    fn build_frames_with_encoding(
        &self,
        images: &ImageSequence<BitCharImage>,
        encoding: CharEncoding,
    ) -> Vec<FrameBuilder> {
        match self {
            Strategy::Initial => build_frames_initial(images, encoding),
            Strategy::OneCharmap => build_frames_one_charmap(images, encoding),
            Strategy::StaticWithDynamicCharset => build_frames_static_with_dynamic_charset(images, encoding),
        }
    }
}

/// A glyph that stays resident in one charset slot for a contiguous span of frames.
#[derive(Debug, Clone, Copy)]
struct GlyphSegment {
    glyph: BitEncodedChar,
    start_frame: usize,
    last_use_frame: usize,
}

fn build_frames_initial(images: &ImageSequence<BitCharImage>, encoding: CharEncoding) -> Vec<FrameBuilder> {
    if images.len() == 0 {
        return Vec::new();
    }

    let frame_count = images.len();
    let mut usages = BTreeMap::<BitEncodedChar, Vec<usize>>::new();
    let mut frame_glyphs = Vec::<Vec<BitEncodedChar>>::with_capacity(frame_count);
    for (index, image) in images.iter().enumerate() {
        let frame = index + 1;
        let mut unique = image.all_unique_chars().into_iter().collect::<Vec<_>>();
        unique.sort_unstable();
        for glyph in &unique {
            usages.entry(*glyph).or_default().push(frame);
        }
        frame_glyphs.push(unique);
    }

    // Start with the glyphs that appear first. Filling all slots at frame 1 keeps the
    // initial upload a single full-range update and guarantees those glyphs are resident
    // before any slot needs to be evicted.
    let mut initial_glyphs = usages
        .iter()
        .map(|(glyph, frames)| (frames[0], *glyph))
        .collect::<Vec<_>>();
    initial_glyphs.sort_unstable();
    let slot_count = initial_glyphs.len().min(256);
    initial_glyphs.truncate(slot_count);

    let next_use = |glyph: BitEncodedChar, after_frame: usize| -> usize {
        usages[&glyph]
            .iter()
            .copied()
            .find(|frame| *frame > after_frame)
            .unwrap_or(usize::MAX)
    };

    // First pass: run Belady's offline cache policy to determine the minimal set of glyph
    // residency segments needed by the animation. A segment starts when a missing glyph is
    // loaded and lasts until its last use before the next eviction (plus the visibility guard
    // frame, applied when assigning slots below).
    let mut segments = Vec::<GlyphSegment>::new();
    let mut current_segment = HashMap::<BitEncodedChar, usize>::with_capacity(slot_count);
    let mut slots = vec![None::<BitEncodedChar>; slot_count];
    let mut glyph_slots = HashMap::<BitEncodedChar, u8>::with_capacity(slot_count);
    for (slot, (_, glyph)) in initial_glyphs.into_iter().enumerate() {
        slots[slot] = Some(glyph);
        glyph_slots.insert(glyph, slot as u8);
        let segment = segments.len();
        segments.push(GlyphSegment {
            glyph,
            start_frame: 1,
            last_use_frame: 0,
        });
        current_segment.insert(glyph, segment);
    }

    for frame_index in 0..frame_count {
        let frame = frame_index + 1;
        let needed = &frame_glyphs[frame_index];
        let previous_needed = if frame_index == 0 {
            &[][..]
        } else {
            &frame_glyphs[frame_index - 1]
        };

        let missing = needed
            .iter()
            .copied()
            .filter(|glyph| !glyph_slots.contains_key(glyph))
            .collect::<Vec<_>>();
        for glyph in missing {
            let slot = if let Some((slot, _)) = slots.iter().enumerate().find(|(_, slot)| slot.is_none()) {
                slot
            } else {
                // While screen `frame - 1` is visible, its slots cannot be changed. Also
                // keep glyphs needed by the frame being built. Evict the remaining glyph
                // whose next use is farthest away (Belady's offline cache policy).
                let (slot, victim) = slots
                    .iter()
                    .enumerate()
                    .filter_map(|(slot, resident)| resident.map(|resident| (slot, resident)))
                    .filter(|(_, resident)| {
                        previous_needed.binary_search(resident).is_err() && needed.binary_search(resident).is_err()
                    })
                    .max_by_key(|(slot, resident)| (next_use(*resident, frame), *resident, *slot))
                    .expect("no evictable charset slot");
                glyph_slots.remove(&victim);
                current_segment.remove(&victim);
                slot
            };
            slots[slot] = Some(glyph);
            glyph_slots.insert(glyph, slot as u8);
            let segment = segments.len();
            segments.push(GlyphSegment {
                glyph,
                start_frame: frame,
                last_use_frame: frame,
            });
            current_segment.insert(glyph, segment);
        }

        for glyph in needed {
            if let Some(&segment) = current_segment.get(glyph) {
                segments[segment].last_use_frame = frame;
            }
        }
    }

    // Second pass: color the residency segments into charset slots. Slots are intervals of
    // time; a segment ending at frame `last_use_frame` keeps its slot unchanged through the
    // following transition frame, so the slot becomes available again at
    // `last_use_frame + 2`. At each start frame, order segments by
    // `(last_use_frame, segment_id)` so earlier-ending segments are placed first, and choose
    // free slots that minimize the exact indexed/ranged charset command cost. A later local
    // search over physical slot permutations aligns frequently co-changing slots to reduce
    // that cost further.
    let mut starts_by_frame = vec![Vec::<usize>::new(); frame_count + 1];
    for (segment_id, segment) in segments.iter().enumerate() {
        starts_by_frame[segment.start_frame].push(segment_id);
    }
    for group in &mut starts_by_frame {
        group.sort_by_key(|segment_id| (segments[*segment_id].last_use_frame, *segment_id));
    }

    let mut slot_of_segment = vec![0usize; segments.len()];
    let mut available_at = vec![0usize; slot_count];
    for frame in 1..=frame_count {
        let group = &starts_by_frame[frame];
        if group.is_empty() {
            continue;
        }
        let free = (0..slot_count)
            .filter(|slot| available_at[*slot] <= frame)
            .collect::<Vec<_>>();
        assert!(
            free.len() >= group.len(),
            "not enough free charset slots at frame {frame}: free={} needed={}",
            free.len(),
            group.len()
        );
        let chosen = if frame == 1 {
            free
        } else {
            let mut chosen = Vec::<usize>::with_capacity(group.len());
            let mut free_left = free;
            let mut sorted_positions = Vec::<usize>::with_capacity(group.len());
            for _ in 0..group.len() {
                if chosen.is_empty() {
                    let slot = free_left.remove(0);
                    chosen.push(slot);
                    sorted_positions.push(slot);
                } else {
                    let mut best_index = 0;
                    let mut best_cost = usize::MAX;
                    for (index, &candidate) in free_left.iter().enumerate() {
                        let mut positions = sorted_positions.clone();
                        positions.push(candidate);
                        positions.sort_unstable();
                        let cost = charset_delta_cost_for_changed_slots_with_encoding(&positions, encoding);
                        if cost < best_cost {
                            best_cost = cost;
                            best_index = index;
                        }
                    }
                    let slot = free_left.remove(best_index);
                    chosen.push(slot);
                    sorted_positions.push(slot);
                    sorted_positions.sort_unstable();
                }
            }
            chosen.sort_unstable();
            chosen
        };
        for (index, &segment_id) in group.iter().enumerate() {
            let slot = chosen[index];
            slot_of_segment[segment_id] = slot;
            available_at[slot] = segments[segment_id].last_use_frame + 2;
        }
    }

    // Reconstruct the charset contents. Slots keep their previous glyph until a new segment
    // starts in that slot, matching the actual C64 memory state and making delta encoding
    // perform only the uploads that the slot assignment requires.
    let mut charmap_per_frame = Vec::<Vec<u64>>::with_capacity(frame_count);
    let mut current_charset = vec![0_u64; slot_count];
    for frame in 1..=frame_count {
        for &segment_id in &starts_by_frame[frame] {
            current_charset[slot_of_segment[segment_id]] = segments[segment_id].glyph;
        }
        charmap_per_frame.push(current_charset.clone());
    }

    let changed_logical_slots = (1..frame_count)
        .map(|frame_index| {
            (0..slot_count)
                .filter(|slot| charmap_per_frame[frame_index - 1][*slot] != charmap_per_frame[frame_index][*slot])
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let logical_to_physical = optimize_charset_slot_order(&changed_logical_slots, slot_count, encoding);

    let mut glyph_logical_slot = HashMap::<BitEncodedChar, u8>::with_capacity(slot_count);
    let mut screen_per_frame = Vec::<UpdateTextModeScreen>::with_capacity(frame_count);
    for frame in 1..=frame_count {
        for &segment_id in &starts_by_frame[frame] {
            glyph_logical_slot.insert(segments[segment_id].glyph, slot_of_segment[segment_id] as u8);
        }
        let image = &images[frame - 1];
        let mut screen = UpdateTextModeScreen::default();
        for (offset, glyph) in image.chars.iter().enumerate() {
            screen.chars[offset] = *glyph_logical_slot
                .get(glyph)
                .unwrap_or_else(|| panic!("no character slot assigned for glyph {glyph:016X}"));
        }
        screen_per_frame.push(screen);
    }

    for charmap in &mut charmap_per_frame {
        let mut physical = vec![0_u64; slot_count];
        for (logical, data) in charmap.iter().enumerate() {
            physical[logical_to_physical[logical] as usize] = *data;
        }
        *charmap = physical;
    }
    for screen in &mut screen_per_frame {
        for screen_char in &mut screen.chars {
            *screen_char = logical_to_physical[*screen_char as usize];
        }
    }

    let mut result = Vec::with_capacity(frame_count);
    for frame_index in 0..frame_count {
        let frame = frame_index + 1;
        let to_charset = &charmap_per_frame[frame_index];
        let mut demo_frame = FrameBuilder::default();
        if frame == 1 {
            let from_charset = vec![0_u64; to_charset.len()];
            let (commands, _) =
                choose_best_charset_update_with_encoding(&from_charset, to_charset, false, false, encoding);
            demo_frame.extend(&commands);
        } else {
            let from_charset = &charmap_per_frame[frame_index - 1];
            let (commands, _) =
                choose_best_charset_update_with_encoding(from_charset, to_charset, true, false, encoding);
            demo_frame.extend(&commands);
        }

        let (commands, _) = if frame_index == 0 {
            // Frame 1 can be entered from the boot state, where the screen content is
            // unknown, so its screen update must be state-independent. Clearing the
            // screen to its most used char and writing the cells that differ from it
            // (or a full update) renders the same image whatever the screen held
            // before playback.
            let screen = &screen_per_frame[frame_index];
            choose_best_text_mode_update(&screen.chars, &screen.chars, false, true)
        } else {
            let previous_screen = &screen_per_frame[frame_index - 1];
            let screen = &screen_per_frame[frame_index];

            // Character updates are applied while the previous frame is still visible. A slot that
            // is on screen at that moment must not change, or the animation shows a mix of old and
            // new glyphs.
            let from_charset = &charmap_per_frame[frame_index - 1];
            debug_assert!(
                from_charset
                    .iter()
                    .zip(to_charset.iter())
                    .enumerate()
                    .all(|(slot, (from, to))| from == to || !previous_screen.chars.contains(&(slot as u8))),
                "frame {frame} updates a character slot that is still visible in the previous frame"
            );

            // Do not clear the text screen: the previous frame is still visible while commands are
            // processed, so a clear would flash the whole screen before the new characters are written.
            // RLE and partial updates only write the cells that actually change.
            choose_best_text_mode_update(&previous_screen.chars, &screen.chars, true, false)
        };
        demo_frame.extend(&commands);
        result.push(demo_frame);
    }
    result
}

fn optimize_charset_slot_order(changed_per_frame: &[Vec<usize>], slot_count: usize, encoding: CharEncoding) -> Vec<u8> {
    let frame_sets = changed_per_frame
        .iter()
        .filter(|changed| !changed.is_empty())
        .collect::<Vec<_>>();
    if frame_sets.is_empty() {
        return (0..slot_count).map(|slot| slot as u8).collect();
    }

    let mut logical_at_position = (0..slot_count).collect::<Vec<_>>();
    let mut position_of_logical = (0..slot_count).collect::<Vec<_>>();
    let mut slot_frames = vec![Vec::<usize>::new(); slot_count];
    for (frame_index, changed) in frame_sets.iter().enumerate() {
        for &slot in changed.iter() {
            slot_frames[slot].push(frame_index);
        }
    }

    let mut buffer = Vec::<usize>::with_capacity(256);
    let mut frame_costs = frame_sets
        .iter()
        .map(|changed| {
            buffer.clear();
            buffer.extend(changed.iter().map(|slot| position_of_logical[*slot]));
            buffer.sort_unstable();
            charset_delta_cost_for_changed_slots_with_encoding(&buffer, encoding)
        })
        .collect::<Vec<_>>();

    // Local search over physical slot permutation. Swapping two physical slots only
    // changes the frames in which either logical slot was updated, so most frame
    // costs stay valid and each candidate swap is cheap to evaluate.
    for _pass in 0..256 {
        let mut best_delta = 0_isize;
        let mut best_swap = None;
        for first in 0..slot_count {
            for second in (first + 1)..slot_count {
                if slot_frames[first].is_empty() && slot_frames[second].is_empty() {
                    continue;
                }
                let first_frames = &slot_frames[first];
                let second_frames = &slot_frames[second];
                let mut first_index = 0;
                let mut second_index = 0;
                let mut delta = 0_isize;
                loop {
                    let frame_index = match (first_frames.get(first_index), second_frames.get(second_index)) {
                        (Some(a), Some(b)) => {
                            if a == b {
                                second_index += 1;
                                *a
                            } else if a < b {
                                first_index += 1;
                                *a
                            } else {
                                second_index += 1;
                                *b
                            }
                        }
                        (Some(a), None) => {
                            first_index += 1;
                            *a
                        }
                        (None, Some(b)) => {
                            second_index += 1;
                            *b
                        }
                        (None, None) => break,
                    };
                    let changed = frame_sets[frame_index];
                    let old_cost = frame_costs[frame_index];
                    buffer.clear();
                    for &slot in changed {
                        let position = if slot == first {
                            position_of_logical[second]
                        } else if slot == second {
                            position_of_logical[first]
                        } else {
                            position_of_logical[slot]
                        };
                        buffer.push(position);
                    }
                    buffer.sort_unstable();
                    let new_cost = charset_delta_cost_for_changed_slots_with_encoding(&buffer, encoding);
                    delta += new_cost as isize - old_cost as isize;
                }
                if delta < best_delta {
                    best_delta = delta;
                    best_swap = Some((first, second));
                }
            }
        }

        let Some((first, second)) = best_swap else {
            break;
        };
        let first_position = position_of_logical[first];
        let second_position = position_of_logical[second];
        position_of_logical.swap(first, second);
        logical_at_position.swap(first_position, second_position);

        let first_frames = &slot_frames[first];
        let second_frames = &slot_frames[second];
        let mut first_index = 0;
        let mut second_index = 0;
        loop {
            let frame_index = match (first_frames.get(first_index), second_frames.get(second_index)) {
                (Some(a), Some(b)) => {
                    if a == b {
                        second_index += 1;
                        *a
                    } else if a < b {
                        first_index += 1;
                        *a
                    } else {
                        second_index += 1;
                        *b
                    }
                }
                (Some(a), None) => {
                    first_index += 1;
                    *a
                }
                (None, Some(b)) => {
                    second_index += 1;
                    *b
                }
                (None, None) => break,
            };
            let changed = frame_sets[frame_index];
            buffer.clear();
            buffer.extend(changed.iter().map(|slot| position_of_logical[*slot]));
            buffer.sort_unstable();
            frame_costs[frame_index] = charset_delta_cost_for_changed_slots_with_encoding(&buffer, encoding);
        }
    }

    logical_at_position
        .iter()
        .enumerate()
        .fold(vec![0_u8; slot_count], |mut result, (position, logical)| {
            result[*logical] = position as u8;
            result
        })
}

fn build_frames_one_charmap(images: &ImageSequence<BitCharImage>, encoding: CharEncoding) -> Vec<FrameBuilder> {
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
            // Frame 1 can be entered from the boot state, where the screen content is
            // unknown, so its screen update must be state-independent: a full update or
            // a clear followed by a delta, never a delta from a placeholder screen.
            let (commands, _) = choose_best_text_mode_update(
                &new_text_screen.screen_chars,
                &new_text_screen.screen_chars,
                false,
                true,
            );
            let update_charmap_commands =
                choose_best_charset_update_with_encoding(&charmap, &charmap, false, true, encoding).0;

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

fn build_frames_static_with_dynamic_charset(
    images: &ImageSequence<BitCharImage>,
    encoding: CharEncoding,
) -> Vec<FrameBuilder> {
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
    let update_charmap_commands = choose_best_charset_update_with_encoding(&charmap, &charmap, false, true, encoding).0;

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
                let command = match encoding {
                    CharEncoding::TwoByTwo => Command::UpdateCharsU16Encoded(UpdateCharsU16Encoded {
                        chars: char_updates.clone(),
                    }),
                    CharEncoding::OneByTwo => Command::UpdateChars1x2Encoded(UpdateChars1x2Encoded {
                        chars: char_updates
                            .iter()
                            .map(|update| UpdateChar1x2 {
                                char: update.char,
                                data: update.data,
                            })
                            .collect(),
                    }),
                    CharEncoding::OneByOne => Command::UpdateChars1x1Encoded(UpdateChars1x1Encoded {
                        chars: char_updates
                            .iter()
                            .map(|update| UpdateChar1x1 {
                                char: update.char,
                                data: update.data,
                            })
                            .collect(),
                    }),
                };
                frame_builder.push(command);
            }
        }

        result.push(frame_builder);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use c64::image_container::SRGBImageContainer;
    use c64_colors::colors::{Color, SRGB};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// A four-shade greyscale playback palette: luminances 0, 51, 187, 255.
    fn greyscale() -> Palette4 {
        Palette4 {
            colors: [Color::Black, Color::DarkGrey, Color::LightGrey, Color::White],
        }
    }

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
    fn frame_strategies_do_not_emit_palette_commands() {
        use crate::command::Command;

        let mut first = BitCharImage::new(40, 25);
        first.chars = vec![0x1111_2222_3333_4444; 1000];
        let mut second = BitCharImage::new(40, 25);
        second.chars = first.chars.clone();
        second.chars[999] = 0x5555_6666_7777_8888;
        let mut images = ImageSequence::<BitCharImage>::new();
        images.push(first);
        images.push(second);

        let strategies = Strategy::all_possible_strategies(&images);
        assert_eq!(strategies.len(), 3);
        for strategy in strategies {
            let frames = strategy.build_frames(&images);
            assert_eq!(frames.len(), 2);
            assert!(frames[0].commands.iter().any(|command| matches!(
                command,
                Command::UpdateCharsU16Encoded(_) | Command::UpdateCharsRangedU16Encoded(_)
            )));
            for frame in frames {
                for command in frame.commands {
                    assert!(
                        !matches!(command, Command::SetPalette4(_) | Command::SetBorderColor(_)),
                        "{} emitted a palette/border command",
                        strategy.name()
                    );
                }
            }
        }
    }

    fn write_test_png(path: &Path, width: usize, height: usize, pixel: impl Fn(usize, usize) -> SRGB) {
        let mut buffer = Vec::with_capacity(width * height);
        for y in 0..height {
            for x in 0..width {
                buffer.push(pixel(x, y));
            }
        }
        let image = SRGBImageContainer { width, height, buffer };
        c64::image_io::write_png::write_png(path.to_str().unwrap(), &image);
    }

    #[test]
    fn encoding_rejects_mixed_resolutions_and_reports_the_offending_image() {
        let path = temp_dir("resolutions");
        write_test_png(&path.join("0001.png"), 320, 200, |x, y| {
            if (x / 8 + y / 8) % 2 == 0 {
                SRGB::from_rgb(255, 255, 255)
            } else {
                SRGB::from_rgb(0, 0, 0)
            }
        });
        write_test_png(&path.join("0002.png"), 160, 100, |x, y| {
            if (x / 4 + y / 4) % 2 == 0 {
                SRGB::from_rgb(255, 255, 255)
            } else {
                SRGB::from_rgb(0, 0, 0)
            }
        });
        write_test_png(&path.join("0003.png"), 320, 200, |x, y| {
            if (x / 8 + y / 8) % 2 == 0 {
                SRGB::from_rgb(0, 0, 0)
            } else {
                SRGB::from_rgb(255, 255, 255)
            }
        });

        let resource = RenderResource::from_path(&path).unwrap();
        let error = encode_render_resource(&resource, ResourceMode::BlackWhite, &ResourceUsage::default()).unwrap_err();
        assert!(
            error.to_string().contains("image 2"),
            "error should name the offending image: {error}"
        );
        match error {
            RenderResourceError::MixedResolution {
                path: resource_path,
                image_number,
                width,
                height,
                base_width,
                base_height,
            } => {
                assert_eq!(resource_path, path);
                assert_eq!(image_number, 2);
                assert_eq!((width, height), (160, 100));
                assert_eq!((base_width, base_height), (320, 200));
            }
            other => panic!("unexpected error: {other}"),
        }

        // A resource with a single resolution still encodes.
        fs::remove_file(path.join("0002.png")).unwrap();
        fs::remove_file(path.join("0003.png")).unwrap();
        let uniform = RenderResource::from_path(&path).unwrap();
        let encoded = encode_render_resource(&uniform, ResourceMode::BlackWhite, &ResourceUsage::default()).unwrap();
        assert_eq!(encoded.frames.frames.len(), 1);

        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn encoding_rescales_160x100_frames_like_their_320x200_counterparts() {
        let low = temp_dir("low-res");
        let high = temp_dir("high-res");
        let low_pixel = |x: usize, y: usize| {
            if (x * 7 + y * 13) % 11 < 5 {
                SRGB::from_rgb(255, 255, 255)
            } else {
                SRGB::from_rgb(0, 0, 0)
            }
        };
        write_test_png(&low.join("0001.png"), 160, 100, low_pixel);
        write_test_png(&high.join("0001.png"), 320, 200, |x, y| low_pixel(x / 2, y / 2));

        let low_resource = RenderResource::from_path(&low).unwrap();
        let high_resource = RenderResource::from_path(&high).unwrap();
        for mode in [
            ResourceMode::BlackWhite,
            ResourceMode::BlackWhiteBayer2x2,
            ResourceMode::BlackWhiteBayer4x4,
        ] {
            let low_encoded = encode_render_resource(&low_resource, mode, &ResourceUsage::default()).unwrap();
            let high_encoded = encode_render_resource(&high_resource, mode, &ResourceUsage::default()).unwrap();
            assert_eq!(low_encoded.frames.build(), high_encoded.frames.build(), "{mode}");
        }

        fs::remove_dir_all(low).unwrap();
        fs::remove_dir_all(high).unwrap();
    }

    #[test]
    fn multicolor_glyphs_round_trip_through_all_charset_strategies() {
        let duplicate_rows = |rows: [u8; 4]| -> u64 {
            rows.into_iter().fold(0_u64, |glyph, row| {
                (glyph << 16) | (u64::from(row) << 8) | u64::from(row)
            })
        };
        let glyphs = (0..200_u64)
            .map(|index| {
                let seed = index
                    .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                    .rotate_left((index % 32) as u32);
                duplicate_rows([
                    (seed >> 56) as u8,
                    (seed >> 48) as u8,
                    (seed >> 40) as u8,
                    (seed >> 32) as u8,
                ])
            })
            .collect::<Vec<_>>();
        let mut first = BitCharImage::new(40, 25);
        first.chars = (0..1000).map(|index| glyphs[(index * 37) % glyphs.len()]).collect();
        let mut second = BitCharImage::new(40, 25);
        second.chars = first.chars.clone();
        second.chars[999] = glyphs[0].rotate_left(16);

        let mut images = ImageSequence::<BitCharImage>::new();
        images.push(first);
        images.push(second);

        let strategies = Strategy::all_possible_strategies(&images);
        assert_eq!(strategies.len(), 3);
        for strategy in strategies {
            let frames = strategy.build_frames_with_encoding(&images, CharEncoding::OneByTwo);
            assert_eq!(frames.len(), 2);
            let records = frames.iter().map(FrameBuilder::frame_record_bytes).collect::<Vec<_>>();
            let states = crate::evaluator::evaluate_records(&records).unwrap();
            let last = states.last().unwrap();
            for (offset, expected) in images.images[1].chars.iter().enumerate() {
                let screen_char = last.text_screen.screen_chars[offset];
                assert_eq!(
                    last.charset.glyph(screen_char),
                    *expected,
                    "{} lost multicolor glyph at cell {offset}",
                    strategy.name()
                );
            }
        }
    }

    #[test]
    fn multicolor_resources_encode_with_1x2_commands_and_round_trip() {
        use crate::command::Command;

        let path = temp_dir("multicolor-roundtrip");
        for frame in [1usize, 2usize] {
            write_test_png(&path.join(format!("{frame:04}.png")), 160, 100, |x, y| {
                let mut value = ((x / 32 + y / 32) % 4) * 85;
                if frame == 2 && x < 32 && y < 32 {
                    value = 255 - value;
                }
                SRGB::from_rgb(value as u8, value as u8, value as u8)
            });
        }
        let resource = RenderResource::from_path(&path).unwrap();
        let source_images = resource
            .frame_paths
            .iter()
            .map(|path| crate::render_resource::try_read_png(path).unwrap())
            .collect::<Vec<_>>();

        let palette = greyscale();
        for mode in [
            ResourceMode::Multicolor(palette),
            ResourceMode::MulticolorBayer2x2(palette),
            ResourceMode::MulticolorBayer4x4(palette),
        ] {
            let encoded = encode_render_resource(&resource, mode, &ResourceUsage::default()).unwrap();
            assert_eq!(encoded.frames.char_encoding, CharEncoding::OneByTwo);
            let mut saw_1x2 = false;
            for frame in &encoded.frames.frames {
                for command in &frame.commands {
                    assert!(
                        !matches!(
                            command,
                            Command::UpdateCharsU16Encoded(_) | Command::UpdateCharsRangedU16Encoded(_)
                        ),
                        "{mode} emitted a 2x2 charset command"
                    );
                    if matches!(
                        command,
                        Command::UpdateChars1x2Encoded(_) | Command::UpdateCharsRanged1x2Encoded(_)
                    ) {
                        saw_1x2 = true;
                    }
                }
            }
            assert!(saw_1x2, "{mode} did not emit a 1x2 charset command");

            let expected = source_images
                .iter()
                .map(|image| MulticolorText::new(mode.dithering(), palette).convert(image))
                .collect::<Vec<_>>();
            let bytes = encoded.frames.build();
            let states = crate::evaluator::evaluate(&bytes);
            assert_eq!(states.len(), expected.len() + 1);
            let last = states.last().unwrap();
            for (offset, expected_glyph) in expected[1].chars.iter().enumerate() {
                let screen_char = last.text_screen.screen_chars[offset];
                assert_eq!(
                    last.charset.glyph(screen_char),
                    *expected_glyph,
                    "{mode} lost multicolor glyph at cell {offset}"
                );
            }
        }

        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn blackwhite_dithered_resources_encode_with_1x1_commands_and_round_trip() {
        use crate::command::Command;

        let path = temp_dir("blackwhite-roundtrip");
        for frame in [1usize, 2usize] {
            write_test_png(&path.join(format!("{frame:04}.png")), 320, 200, |x, y| {
                // Uniform grey regions: the Bayer pattern tiles within each 8px
                // cell, so every cell of a region shares one per-pixel dithered
                // glyph (the charset stays fine-grained) while the screen is a
                // run-length-friendly block layout.
                let level = [40, 100, 160, 220][(x / 64 + y / 64 + frame) % 4];
                SRGB::from_rgb(level, level, level)
            });
        }
        let resource = RenderResource::from_path(&path).unwrap();
        let source_images = resource
            .frame_paths
            .iter()
            .map(|path| crate::render_resource::try_read_png(path).unwrap())
            .collect::<Vec<_>>();

        for mode in [ResourceMode::BlackWhiteBayer2x2, ResourceMode::BlackWhiteBayer4x4] {
            let encoded = encode_render_resource(&resource, mode, &ResourceUsage::default()).unwrap();
            // Per-pixel dithering fits neither block compression, so the
            // generalized selection must pick the raw encoding.
            assert_eq!(encoded.frames.char_encoding, CharEncoding::OneByOne);
            let mut saw_1x1 = false;
            for frame in &encoded.frames.frames {
                for command in &frame.commands {
                    assert!(
                        !matches!(
                            command,
                            Command::UpdateCharsU16Encoded(_)
                                | Command::UpdateCharsRangedU16Encoded(_)
                                | Command::UpdateChars1x2Encoded(_)
                                | Command::UpdateCharsRanged1x2Encoded(_)
                        ),
                        "{mode} emitted a compressed charset command for per-pixel dither"
                    );
                    if matches!(
                        command,
                        Command::UpdateChars1x1Encoded(_) | Command::UpdateCharsRanged1x1Encoded(_)
                    ) {
                        saw_1x1 = true;
                    }
                }
            }
            assert!(saw_1x1, "{mode} did not emit a 1x1 charset command");

            // The evaluator must reconstruct every per-pixel dithered glyph.
            let expected = source_images
                .iter()
                .map(|image| DitheredText::new(mode.dithering()).convert(image))
                .collect::<Vec<_>>();
            let bytes = encoded.frames.build();
            let states = crate::evaluator::evaluate(&bytes);
            assert_eq!(states.len(), expected.len() + 1);
            let last = states.last().unwrap();
            for (offset, expected_glyph) in expected[1].chars.iter().enumerate() {
                let screen_char = last.text_screen.screen_chars[offset];
                assert_eq!(
                    last.charset.glyph(screen_char),
                    *expected_glyph,
                    "{mode} lost dithered glyph at cell {offset}"
                );
            }
        }

        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn encoding_rejects_unsupported_frame_sizes() {
        let path = temp_dir("bad-size");
        write_test_png(&path.join("0001.png"), 320, 100, |_, _| SRGB::from_rgb(0, 0, 0));

        let resource = RenderResource::from_path(&path).unwrap();
        let error = encode_render_resource(&resource, ResourceMode::BlackWhite, &ResourceUsage::default()).unwrap_err();
        match error {
            RenderResourceError::InvalidFrameSize {
                path: frame_path,
                width,
                height,
            } => {
                assert_eq!(frame_path, path.join("0001.png"));
                assert_eq!((width, height), (320, 100));
            }
            other => panic!("unexpected error: {other}"),
        }

        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn multicolor_modes_require_160x100_frames() {
        let path = temp_dir("multicolor-size");
        write_test_png(&path.join("0001.png"), 320, 200, |_, _| SRGB::from_rgb(0, 0, 0));

        let palette = greyscale();
        let resource = RenderResource::from_path(&path).unwrap();
        let error = encode_render_resource(
            &resource,
            ResourceMode::MulticolorBayer2x2(palette),
            &ResourceUsage::default(),
        )
        .unwrap_err();
        match error {
            RenderResourceError::InvalidFrameSizeForMode {
                path: frame_path,
                width,
                height,
                mode,
            } => {
                assert_eq!(frame_path, path.join("0001.png"));
                assert_eq!((width, height), (320, 200));
                assert_eq!(mode, ResourceMode::MulticolorBayer2x2(palette));
            }
            other => panic!("unexpected error: {other}"),
        }

        write_test_png(&path.join("0001.png"), 160, 100, |_, _| SRGB::from_rgb(0, 0, 0));
        let resource = RenderResource::from_path(&path).unwrap();
        let encoded = encode_render_resource(
            &resource,
            ResourceMode::MulticolorBayer2x2(palette),
            &ResourceUsage::default(),
        )
        .unwrap();
        assert_eq!(encoded.frames.frames.len(), 1);

        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn encoding_reports_invalid_png_frames() {
        let path = temp_dir("decode");
        fs::write(path.join("0001.png"), b"not a png").unwrap();

        let resource = RenderResource::from_path(&path).unwrap();
        let error = encode_render_resource(&resource, ResourceMode::BlackWhite, &ResourceUsage::default()).unwrap_err();
        match error {
            RenderResourceError::DecodeFrame { path: frame_path, .. } => {
                assert_eq!(frame_path, path.join("0001.png"));
            }
            other => panic!("unexpected error: {other}"),
        }

        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn frame_one_renders_the_same_image_from_any_previous_state() {
        // Frame 1 can be entered from the boot state, where the screen and
        // charset content is unknown. Its commands must establish the frame
        // regardless of what was visible before, so encoding from a junk
        // state has to produce the same visible states as from boot.
        // The 2x2 charset encoding stores one bit per 2x2 pixel block, so the
        // test glyphs are expanded from distinct 16 bit codes.
        let glyphs = (0..256_u16)
            .map(|encoded| crate::charmap::encoding::decode_char(encoded))
            .collect::<Vec<_>>();
        let mut images = ImageSequence::<BitCharImage>::new();
        for frame in 0..3 {
            let mut image = BitCharImage::new(40, 25);
            for (offset, cell) in image.chars.iter_mut().enumerate() {
                *cell = glyphs[(offset + frame) % glyphs.len()];
            }
            images.push(image);
        }
        // Frame 1 visits every charset slot, so a state-dependent frame-1
        // screen update would leave stale cells behind.
        assert_eq!(images[0].all_unique_chars().len(), 256);

        let frames = Strategy::Initial.build_frames_with_encoding(&images, CharEncoding::TwoByTwo);
        let records = frames.iter().map(FrameBuilder::frame_record_bytes).collect::<Vec<_>>();

        let from_boot = crate::evaluator::evaluate_records(&records).unwrap();
        let mut junk = crate::evaluator::state::State::default();
        junk.text_screen.screen_chars = [0x20; 1000];
        for slot in 0..=255_u8 {
            junk.charset
                .update_char(slot, 0x0101_0101_0101_0101_u64 ^ u64::from(slot));
        }
        let from_junk = crate::evaluator::evaluate_records_from(junk, &records).unwrap();

        assert_eq!(from_boot.len(), from_junk.len() + 1);
        for (index, state) in from_junk.iter().enumerate() {
            // The visible state after each record must not depend on the
            // starting state.
            assert_eq!(
                crate::evaluator::state::FrameState::from_state(&from_boot[index + 1]),
                crate::evaluator::state::FrameState::from_state(state),
                "frame {} renders differently from a junk state",
                index + 1
            );
            // And it must render the source image.
            for (offset, expected_char) in images[index].chars.iter().enumerate() {
                let screen_char = state.text_screen.screen_chars[offset];
                assert_eq!(
                    state.charset.glyph(screen_char),
                    *expected_char,
                    "frame {} cell {offset} renders the wrong glyph",
                    index + 1
                );
            }
        }
    }

    #[test]
    fn bayer_dithered_glyphs_select_the_raw_encoding_and_survive_it() {
        use crate::charmap::encoding::{
            best_encoding, decode_char, decode_char_1x1, encode_char, encode_char_1x1, CharEncoding,
        };

        // A grey gradient exercises every threshold in the Bayer matrix. The
        // dither decision is per pixel, so the glyphs hold mixed 2x2 blocks and
        // distinct rows: neither block compression can represent them, and the
        // selection must fall back to the raw 1x1 encoding, which preserves the
        // Bayer pattern instead of flattening it into solid blocks.
        for mode in [ResourceMode::BlackWhiteBayer2x2, ResourceMode::BlackWhiteBayer4x4] {
            let mut buffer = Vec::with_capacity(320 * 200);
            for y in 0..200 {
                for x in 0..320 {
                    let value = ((x + y) % 256) as u8;
                    buffer.push(SRGB::from_rgb(value, value, value));
                }
            }
            let image = SRGBImageContainer {
                width: 320,
                height: 200,
                buffer,
            };
            let dithered = DitheredText::new(mode.dithering()).convert(&image);

            // The gradient is not block-uniform: the 2x2 compression loses at
            // least one glyph, which is exactly why it must not be selected.
            assert!(
                dithered
                    .chars
                    .iter()
                    .any(|glyph| decode_char(encode_char(*glyph)) != *glyph),
                "{mode} gradient unexpectedly survived the 2x2 compression"
            );

            // The generalized selection therefore picks the raw encoding, and
            // the raw encoding round-trips every glyph.
            assert_eq!(
                best_encoding(dithered.chars.iter().copied()),
                CharEncoding::OneByOne,
                "{mode} did not select the raw encoding"
            );
            for glyph in &dithered.chars {
                assert_eq!(
                    decode_char_1x1(encode_char_1x1(*glyph)),
                    *glyph,
                    "{mode} glyph {glyph:016X} lost by the raw encoding"
                );
            }
        }
    }
}
