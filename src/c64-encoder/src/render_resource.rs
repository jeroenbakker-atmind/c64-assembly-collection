use std::{
    collections::{BTreeMap, BTreeSet},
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
            build_absolute_entry_with_encoding, build_bridge_with_encoding,
            charset_delta_cost_for_changed_slots_with_encoding, choose_best_charset_update_with_encoding,
            choose_best_text_mode_update, native_frame_is_safe,
        },
        Encoder,
    },
    evaluator::{
        evaluate_records,
        state::{FrameState, TextScreen},
    },
};
pub use c64::image_converter::{NewsprintRotation, NewsprintThickness};
use c64::{
    image_container::{
        bit_char::{BitCharImage, BitEncodedChar},
        image_sequence::ImageSequence,
        Image,
    },
    image_converter::{DitheredText, DitheringMode, ImageConverter, MulticolorText, NewsprintText},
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
    /// Single-colour text mode with a rotated newsprint line screen, using
    /// Rec. 601 luminance only. Accepts 320x200 or 160x100 frames; 160x100
    /// frames are box-filter rescaled to 320x200.
    BlackWhiteNewsprint(NewsprintRotation, NewsprintThickness),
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

    /// The single frame resolution this mode requires, or `None` for modes
    /// that accept either 320x200 or 160x100 inputs.
    fn required_frame_size(self) -> Option<(usize, usize)> {
        match self {
            ResourceMode::Multicolor(_) | ResourceMode::MulticolorBayer2x2(_) | ResourceMode::MulticolorBayer4x4(_) => {
                Some((160, 100))
            }
            ResourceMode::BlackWhite
            | ResourceMode::BlackWhiteBayer2x2
            | ResourceMode::BlackWhiteBayer4x4
            | ResourceMode::BlackWhiteNewsprint(..) => None,
        }
    }

    fn convert_frame(self, image: &dyn Image) -> BitCharImage {
        match self {
            ResourceMode::BlackWhite => DitheredText::new(DitheringMode::None).convert(image),
            ResourceMode::BlackWhiteBayer2x2 => DitheredText::new(DitheringMode::Bayer2x2).convert(image),
            ResourceMode::BlackWhiteBayer4x4 => DitheredText::new(DitheringMode::Bayer4x4).convert(image),
            ResourceMode::BlackWhiteNewsprint(rotation, thickness) => {
                NewsprintText::new(rotation, thickness).convert(image)
            }
            ResourceMode::Multicolor(palette) => MulticolorText::new(DitheringMode::None, palette).convert(image),
            ResourceMode::MulticolorBayer2x2(palette) => {
                MulticolorText::new(DitheringMode::Bayer2x2, palette).convert(image)
            }
            ResourceMode::MulticolorBayer4x4(palette) => {
                MulticolorText::new(DitheringMode::Bayer4x4, palette).convert(image)
            }
        }
    }
}

impl fmt::Display for ResourceMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ResourceMode::BlackWhite => f.write_str("black-and-white"),
            ResourceMode::BlackWhiteBayer2x2 => f.write_str("black-and-white Bayer 2x2"),
            ResourceMode::BlackWhiteBayer4x4 => f.write_str("black-and-white Bayer 4x4"),
            ResourceMode::BlackWhiteNewsprint(rotation, thickness) => write!(
                f,
                "black-and-white newsprint {}° lines {}px",
                rotation.degrees(),
                thickness.pixels()
            ),
            ResourceMode::Multicolor(_) => f.write_str("multicolour"),
            ResourceMode::MulticolorBayer2x2(_) => f.write_str("multicolour Bayer 2x2"),
            ResourceMode::MulticolorBayer4x4(_) => f.write_str("multicolour Bayer 4x4"),
        }
    }
}

/// One playback request made by the intro script for a frame resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackRange {
    pub offset: u16,
    pub count: u16,
}

/// One script-observed transition that starts inside the same resource as its
/// target. `from_frame` is the 1-based output state that is visible before the
/// transition and `target_offset` is the 0-based playback offset entered by
/// the transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct PlaybackTransition {
    pub from_frame: u16,
    pub target_offset: u16,
}

/// How the intro script uses a registered frame resource.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceUsage {
    pub plays: Vec<PlaybackRange>,
    /// Return/range edges whose predecessor is the same resource. The encoder
    /// keeps these seams bridgeable without falling back to a state-independent
    /// rebuild.
    pub transitions: Vec<PlaybackTransition>,
}

/// A transition into this resource from a state owned by another resource.
///
/// The predecessor state is supplied by the caller after the source resource
/// has been encoded, so the target charset can preserve the slots that are
/// visible when the transition starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalTransition {
    pub target_offset: u16,
    pub from: FrameState,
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
            } => match mode.required_frame_size() {
                Some((required_width, required_height)) => write!(
                    f,
                    "frame {} is {width}x{height}; {mode} requires {required_width}x{required_height} images",
                    path.display()
                ),
                None => write!(
                    f,
                    "frame {} is {width}x{height}; {mode} does not support this resolution",
                    path.display()
                ),
            },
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
    usage: &ResourceUsage,
) -> Result<EncodedRenderResource, RenderResourceError> {
    encode_render_resource_with_predecessors(resource, mode, usage, &[])
}

/// Like [`encode_render_resource`], but also accounts for transitions from
/// already encoded predecessor resources.
///
/// The optimizer considers both the native frame bytes and the transition
/// records the planner will append for `usage` and `external_transitions`.
pub fn encode_render_resource_with_predecessors(
    resource: &RenderResource,
    mode: ResourceMode,
    usage: &ResourceUsage,
    external_transitions: &[ExternalTransition],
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
        if let Some(required) = mode.required_frame_size() {
            if size != required {
                return Err(RenderResourceError::InvalidFrameSizeForMode {
                    path: frame_path.clone(),
                    width: image.width,
                    height: image.height,
                    mode,
                });
            }
        } else if !matches!(size, (320, 200) | (160, 100)) {
            return Err(RenderResourceError::InvalidFrameSize {
                path: frame_path.clone(),
                width: image.width,
                height: image.height,
            });
        }
        let converted = mode.convert_frame(&image);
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
    let mut best_safe = false;
    let mut best_strategy_name = "";
    for strategy in possible_strategies {
        let name = strategy.name();
        for candidate in strategy.build_frame_candidates(&images, char_encoding, usage, external_transitions) {
            let Some(states) = candidate_states(&candidate) else {
                continue;
            };
            let native_command_bytes = candidate
                .frames
                .iter()
                .map(|frame| command_bytes(&frame.commands))
                .collect::<Vec<_>>();
            let transition_cost = transition_cost_with_fallback(
                &states,
                &native_command_bytes,
                char_encoding,
                usage,
                external_transitions,
            );
            // `EncodedFrames` adds one u16 frame count in front of the native
            // frame records; transition records are appended by the planner.
            let native_size = size_of::<u16>()
                + candidate
                    .frames
                    .iter()
                    .map(FrameBuilder::frame_record_byte_size)
                    .sum::<usize>();
            let solution_size = native_size.saturating_add(transition_cost.total);
            let safe = transition_cost.absolute_entries == 0;
            if (safe && !best_safe) || (safe == best_safe && solution_size < best_size) {
                let mut encoded = EncodedFrames {
                    char_encoding,
                    ..EncodedFrames::default()
                };
                for frame in candidate.frames {
                    encoded.frame(frame);
                }
                best_safe = safe;
                best_size = solution_size;
                best_frames = Some(encoded);
                best_strategy_name = name;
            }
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

    fn build_frame_candidates(
        &self,
        images: &ImageSequence<BitCharImage>,
        encoding: CharEncoding,
        usage: &ResourceUsage,
        external_transitions: &[ExternalTransition],
    ) -> Vec<CandidateFrames> {
        let mut candidates = vec![CandidateFrames::unevaluated(
            self.build_frames_with_encoding(images, encoding),
        )];
        match self {
            Strategy::Initial if !usage.transitions.is_empty() || !external_transitions.is_empty() => {
                for constraints in seam_constraint_candidates(images.len(), &usage.transitions, external_transitions) {
                    if let Some(frames) = build_frames_initial_with_constraints(images, encoding, &constraints) {
                        candidates.push(CandidateFrames::unevaluated(frames));
                    }
                }
            }
            Strategy::OneCharmap if !external_transitions.is_empty() => {
                for constraints in seam_constraint_candidates(images.len(), &[], external_transitions) {
                    if let Some(frames) = build_frames_one_charmap_with_constraints(images, encoding, &constraints) {
                        candidates.push(CandidateFrames::unevaluated(frames));
                    }
                }
            }
            _ => {}
        }
        candidates
    }
}

/// One charset/frame layout produced by a strategy, optionally carrying the
/// visual states computed while constructing it.
struct CandidateFrames {
    frames: Vec<FrameBuilder>,
    states: Option<Vec<FrameState>>,
}

impl CandidateFrames {
    fn unevaluated(frames: Vec<FrameBuilder>) -> Self {
        Self { frames, states: None }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum SeamAlignment {
    /// Charset-then-screen: the target charset preserves every slot visible in
    /// the source screen.
    PreserveSource,
    /// Screen-then-charset: the source charset already contains every slot
    /// visible in the target screen.
    PreserveTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum SeamConstraint {
    /// Constraint between two states of this resource.
    Internal {
        from_frame: usize,
        target_state: usize,
        alignment: SeamAlignment,
    },
    /// Preserve the source resource's visible charset slots in a target state.
    External {
        target_state: usize,
        slots: Vec<(u8, BitEncodedChar)>,
    },
}

fn seam_constraint_candidates(
    frame_count: usize,
    internal_transitions: &[PlaybackTransition],
    external_transitions: &[ExternalTransition],
) -> Vec<Vec<SeamConstraint>> {
    const MAX_CANDIDATES: usize = 64;

    let mut options = Vec::with_capacity(internal_transitions.len() + external_transitions.len());
    for transition in internal_transitions {
        let from_frame = transition.from_frame as usize;
        let offset = transition.target_offset as usize;
        if from_frame == 0 || from_frame > frame_count || offset >= frame_count {
            return Vec::new();
        }
        let output_state = offset + 1;
        let mut choices = vec![
            SeamConstraint::Internal {
                from_frame,
                target_state: output_state,
                alignment: SeamAlignment::PreserveSource,
            },
            SeamConstraint::Internal {
                from_frame,
                target_state: output_state,
                alignment: SeamAlignment::PreserveTarget,
            },
        ];
        if offset > 0 {
            let input_state = offset;
            choices.push(SeamConstraint::Internal {
                from_frame,
                target_state: input_state,
                alignment: SeamAlignment::PreserveSource,
            });
            choices.push(SeamConstraint::Internal {
                from_frame,
                target_state: input_state,
                alignment: SeamAlignment::PreserveTarget,
            });
        }
        options.push(choices);
    }
    for transition in external_transitions {
        let offset = transition.target_offset as usize;
        if offset >= frame_count {
            continue;
        }
        let slots = visible_charset_slots(&transition.from);
        let mut choices = vec![SeamConstraint::External {
            target_state: offset + 1,
            slots: slots.clone(),
        }];
        if offset > 0 {
            choices.push(SeamConstraint::External {
                target_state: offset,
                slots,
            });
        }
        options.push(choices);
    }
    if options.is_empty() {
        return Vec::new();
    }

    // The unconstrained candidate is always evaluated too. Enumerate full
    // constraint coverage first so truncation can never drop all ways to make
    // a transition safe; then try combinations that leave some seams to the
    // naturally allocated layout.
    let mut result = Vec::<Vec<SeamConstraint>>::new();
    let mut seen = BTreeSet::<Vec<SeamConstraint>>::new();
    fn visit(
        index: usize,
        options: &[Vec<SeamConstraint>],
        current: &mut Vec<Option<SeamConstraint>>,
        allow_omitted: bool,
        result: &mut Vec<Vec<SeamConstraint>>,
        seen: &mut BTreeSet<Vec<SeamConstraint>>,
    ) {
        if result.len() >= MAX_CANDIDATES {
            return;
        }
        if index == options.len() {
            if allow_omitted && !current.iter().any(Option::is_none) {
                return;
            }
            let mut constraints = current.iter().flatten().cloned().collect::<Vec<_>>();
            constraints.sort();
            constraints.dedup();
            if !constraints.is_empty() && seen.insert(constraints.clone()) {
                result.push(constraints);
            }
            return;
        }
        for choice in &options[index] {
            current.push(Some(choice.clone()));
            visit(index + 1, options, current, allow_omitted, result, seen);
            current.pop();
        }
        if allow_omitted {
            current.push(None);
            visit(index + 1, options, current, allow_omitted, result, seen);
            current.pop();
        }
    }
    let mut current = Vec::with_capacity(options.len());
    visit(0, &options, &mut current, false, &mut result, &mut seen);
    visit(0, &options, &mut current, true, &mut result, &mut seen);
    result
}

fn visible_charset_slots(state: &FrameState) -> Vec<(u8, BitEncodedChar)> {
    let used = state.screen.iter().copied().collect::<BTreeSet<_>>();
    used.into_iter()
        .map(|slot| (slot, state.charset[slot as usize]))
        .collect()
}

fn command_bytes(commands: &[Command]) -> usize {
    commands.iter().map(Command::byte_size).sum()
}

fn candidate_states(candidate: &CandidateFrames) -> Option<Vec<FrameState>> {
    if let Some(states) = &candidate.states {
        return Some(states.clone());
    }
    let records = candidate
        .frames
        .iter()
        .map(FrameBuilder::frame_record_bytes)
        .collect::<Vec<_>>();
    let states = evaluate_records(&records).ok()?;
    Some(states.iter().map(FrameState::from_state).collect())
}

/// Cost of the smallest safe transition record from `from` into `offset`, or
/// `None` when neither aligned bridge is safe.
fn safe_transition_cost(
    states: &[FrameState],
    native_command_bytes: &[usize],
    encoding: CharEncoding,
    from: &FrameState,
    offset: usize,
) -> Option<usize> {
    if offset >= native_command_bytes.len() || offset + 1 >= states.len() {
        return None;
    }
    let input = &states[offset];
    let output = &states[offset + 1];
    // Record = u16 command count + bridge + optional native commands + GOTO.
    let entry_overhead = size_of::<u16>() + 4;
    let mut best = usize::MAX;
    if native_frame_is_safe(input, output) {
        if let Some(bridge) = build_bridge_with_encoding(from, input, encoding) {
            best = best.min(command_bytes(&bridge.commands) + native_command_bytes[offset] + entry_overhead);
        }
    }
    if let Some(bridge) = build_bridge_with_encoding(from, output, encoding) {
        best = best.min(command_bytes(&bridge.commands) + entry_overhead);
    }
    (best != usize::MAX).then_some(best)
}

fn absolute_entry_cost(target: &FrameState, encoding: CharEncoding) -> usize {
    let bridge = build_absolute_entry_with_encoding(target, encoding);
    command_bytes(&bridge) + size_of::<u16>() + 4
}

/// Cost of the transition records the planner will append for `usage`, or
/// `None` when at least one required transition has no safe bridge. This
/// matches `MasterPlanner::build_entry` with `TransitionStrategy::Auto`.
#[cfg(test)]
fn transition_cost_estimate(
    states: &[FrameState],
    native_command_bytes: &[usize],
    encoding: CharEncoding,
    usage: &ResourceUsage,
) -> Option<usize> {
    let mut total = 0usize;
    for transition in &usage.transitions {
        let from_index = transition.from_frame as usize;
        if from_index == 0 || from_index >= states.len() {
            return None;
        }
        let cost = safe_transition_cost(
            states,
            native_command_bytes,
            encoding,
            &states[from_index],
            transition.target_offset as usize,
        )?;
        total = total.saturating_add(cost);
    }
    Some(total)
}

struct TransitionCost {
    total: usize,
    /// Transitions that can only be bridged by the state-independent fallback.
    absolute_entries: usize,
}

fn transition_cost_with_fallback(
    states: &[FrameState],
    native_command_bytes: &[usize],
    encoding: CharEncoding,
    usage: &ResourceUsage,
    external_transitions: &[ExternalTransition],
) -> TransitionCost {
    let mut total = 0usize;
    let mut absolute_entries = 0usize;
    let mut add = |safe: Option<usize>, target: &FrameState| match safe {
        Some(cost) => total = total.saturating_add(cost),
        None => {
            absolute_entries += 1;
            total = total.saturating_add(absolute_entry_cost(target, encoding));
        }
    };
    for transition in &usage.transitions {
        let from_index = transition.from_frame as usize;
        let offset = transition.target_offset as usize;
        if from_index == 0 || from_index >= states.len() || offset + 1 >= states.len() {
            continue;
        }
        let safe = safe_transition_cost(states, native_command_bytes, encoding, &states[from_index], offset);
        add(safe, &states[offset + 1]);
    }
    for transition in external_transitions {
        let offset = transition.target_offset as usize;
        if offset + 1 >= states.len() || offset >= native_command_bytes.len() {
            continue;
        }
        let safe = safe_transition_cost(states, native_command_bytes, encoding, &transition.from, offset);
        add(safe, &states[offset + 1]);
    }
    TransitionCost {
        total,
        absolute_entries,
    }
}

#[derive(Debug, Clone)]
struct ResidencySegment {
    glyph: BitEncodedChar,
    start_frame: usize,
    last_screen_frame: usize,
    last_any_frame: usize,
}

impl ResidencySegment {
    fn interval(&self) -> (usize, usize) {
        let end = self
            .start_frame
            .max(self.last_screen_frame + 1)
            .max(self.last_any_frame);
        (self.start_frame, end)
    }
}

struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn new(count: usize) -> Self {
        Self {
            parent: (0..count).collect(),
        }
    }

    fn find(&mut self, item: usize) -> usize {
        let mut root = item;
        while self.parent[root] != root {
            root = self.parent[root];
        }
        let mut cursor = item;
        while self.parent[cursor] != cursor {
            let next = self.parent[cursor];
            self.parent[cursor] = root;
            cursor = next;
        }
        root
    }

    fn union(&mut self, first: usize, second: usize) {
        let first_root = self.find(first);
        let second_root = self.find(second);
        if first_root != second_root {
            let (keep, drop) = if first_root < second_root {
                (first_root, second_root)
            } else {
                (second_root, first_root)
            };
            self.parent[drop] = keep;
        }
    }
}

fn next_required_frame(usages: &BTreeMap<BitEncodedChar, Vec<usize>>, glyph: BitEncodedChar, after: usize) -> usize {
    usages[&glyph]
        .iter()
        .copied()
        .find(|frame| *frame > after)
        .unwrap_or(usize::MAX)
}

fn build_frames_initial(images: &ImageSequence<BitCharImage>, encoding: CharEncoding) -> Vec<FrameBuilder> {
    build_frames_initial_with_constraints(images, encoding, &[])
        .expect("unconstrained initial charset allocation must be feasible")
}

fn build_frames_initial_with_constraints(
    images: &ImageSequence<BitCharImage>,
    encoding: CharEncoding,
    constraints: &[SeamConstraint],
) -> Option<Vec<FrameBuilder>> {
    if images.len() == 0 {
        return Some(Vec::new());
    }

    let frame_count = images.len();
    let mut frame_screen = Vec::<Vec<BitEncodedChar>>::with_capacity(frame_count);
    for image in images.iter() {
        let mut unique = image.all_unique_chars().into_iter().collect::<Vec<_>>();
        unique.sort_unstable();
        frame_screen.push(unique);
    }

    // A seam can require glyphs to be resident in a state even when the
    // screen does not reference them (the counterpart frame's visible glyphs).
    let mut extra = vec![BTreeSet::<BitEncodedChar>::new(); frame_count + 1];
    for constraint in constraints {
        match constraint {
            SeamConstraint::Internal {
                from_frame,
                target_state,
                alignment,
            } => {
                if *from_frame == 0 || *from_frame > frame_count || *target_state == 0 || *target_state > frame_count {
                    return None;
                }
                let source_screen = &frame_screen[*from_frame - 1];
                let target_screen = &frame_screen[*target_state - 1];
                match alignment {
                    SeamAlignment::PreserveSource => {
                        for &glyph in source_screen {
                            if target_screen.binary_search(&glyph).is_err() {
                                extra[*target_state].insert(glyph);
                            }
                        }
                    }
                    SeamAlignment::PreserveTarget => {
                        for &glyph in target_screen {
                            if source_screen.binary_search(&glyph).is_err() {
                                extra[*from_frame].insert(glyph);
                            }
                        }
                    }
                }
            }
            SeamConstraint::External { target_state, slots } => {
                if *target_state == 0 || *target_state > frame_count {
                    return None;
                }
                for (_, glyph) in slots {
                    if frame_screen[*target_state - 1].binary_search(glyph).is_err() {
                        extra[*target_state].insert(*glyph);
                    }
                }
            }
        }
    }

    let mut frame_required = Vec::<Vec<BitEncodedChar>>::with_capacity(frame_count);
    for frame in 1..=frame_count {
        let mut required = frame_screen[frame - 1].clone();
        for &glyph in &extra[frame] {
            if let Err(index) = required.binary_search(&glyph) {
                required.insert(index, glyph);
            }
        }
        if required.len() > 256 {
            return None;
        }
        frame_required.push(required);
    }

    let mut usages = BTreeMap::<BitEncodedChar, Vec<usize>>::new();
    for (index, required) in frame_required.iter().enumerate() {
        for &glyph in required {
            usages.entry(glyph).or_default().push(index + 1);
        }
    }
    let slot_count = usages.len().min(256);

    let mut initial: BTreeSet<BitEncodedChar> = frame_required[0].iter().copied().collect();
    if initial.len() > slot_count {
        return None;
    }
    let mut by_first_use = usages
        .iter()
        .map(|(glyph, frames)| (frames[0], *glyph))
        .collect::<Vec<_>>();
    by_first_use.sort_unstable();
    for (_, glyph) in by_first_use {
        if initial.len() == slot_count {
            break;
        }
        initial.insert(glyph);
    }
    let mut initial_glyphs = initial
        .into_iter()
        .map(|glyph| (usages[&glyph][0], glyph))
        .collect::<Vec<_>>();
    initial_glyphs.sort_unstable();

    let mut segments = Vec::<ResidencySegment>::new();
    let mut resident = BTreeMap::<BitEncodedChar, usize>::new();
    for (_, glyph) in initial_glyphs {
        let segment = segments.len();
        segments.push(ResidencySegment {
            glyph,
            start_frame: 1,
            last_screen_frame: 0,
            last_any_frame: 0,
        });
        resident.insert(glyph, segment);
    }

    let mut frame_segment = vec![BTreeMap::<BitEncodedChar, usize>::new(); frame_count + 1];
    for frame_index in 0..frame_count {
        let frame = frame_index + 1;
        let needed = &frame_required[frame_index];
        let previous_screen = if frame_index == 0 {
            &[][..]
        } else {
            &frame_screen[frame_index - 1][..]
        };
        let missing = needed
            .iter()
            .copied()
            .filter(|glyph| !resident.contains_key(glyph))
            .collect::<Vec<_>>();
        for glyph in missing {
            if resident.len() < slot_count {
                let segment = segments.len();
                segments.push(ResidencySegment {
                    glyph,
                    start_frame: frame,
                    last_screen_frame: 0,
                    last_any_frame: 0,
                });
                resident.insert(glyph, segment);
            } else {
                let victim = resident
                    .iter()
                    .filter(|(resident_glyph, _)| {
                        previous_screen.binary_search(resident_glyph).is_err()
                            && needed.binary_search(resident_glyph).is_err()
                    })
                    .max_by_key(|(resident_glyph, _)| {
                        (next_required_frame(&usages, **resident_glyph, frame), **resident_glyph)
                    })
                    .map(|(resident_glyph, _)| *resident_glyph);
                let Some(victim) = victim else {
                    return None;
                };
                resident.remove(&victim);
                let segment = segments.len();
                segments.push(ResidencySegment {
                    glyph,
                    start_frame: frame,
                    last_screen_frame: 0,
                    last_any_frame: 0,
                });
                resident.insert(glyph, segment);
            }
        }

        for &glyph in needed {
            let segment = *resident.get(&glyph)?;
            frame_segment[frame].insert(glyph, segment);
            let segment = &mut segments[segment];
            segment.last_any_frame = frame;
            if frame_screen[frame_index].binary_search(&glyph).is_ok() {
                segment.last_screen_frame = frame;
            }
        }
    }

    let segment_count = segments.len();
    let mut unions = UnionFind::new(segment_count);
    for constraint in constraints {
        if let SeamConstraint::Internal {
            from_frame,
            target_state,
            alignment,
        } = constraint
        {
            match alignment {
                SeamAlignment::PreserveSource => {
                    for &glyph in &frame_screen[*from_frame - 1] {
                        let source = *frame_segment[*from_frame].get(&glyph)?;
                        let target = *frame_segment[*target_state].get(&glyph)?;
                        unions.union(source, target);
                    }
                }
                SeamAlignment::PreserveTarget => {
                    for &glyph in &frame_screen[*target_state - 1] {
                        let target = *frame_segment[*target_state].get(&glyph)?;
                        let source = *frame_segment[*from_frame].get(&glyph)?;
                        unions.union(source, target);
                    }
                }
            }
        }
    }

    let mut group_of_segment = vec![0usize; segment_count];
    let mut group_members = Vec::<Vec<usize>>::new();
    let mut root_groups = BTreeMap::<usize, usize>::new();
    for segment in 0..segment_count {
        let root = unions.find(segment);
        let group = *root_groups.entry(root).or_insert_with(|| {
            group_members.push(Vec::new());
            group_members.len() - 1
        });
        group_of_segment[segment] = group;
        group_members[group].push(segment);
    }

    struct SegmentGroup {
        intervals: Vec<(usize, usize)>,
        earliest_start: usize,
        first_end: usize,
    }

    let mut groups = Vec::<SegmentGroup>::with_capacity(group_members.len());
    for members in group_members {
        let mut intervals = members
            .iter()
            .map(|segment| segments[*segment].interval())
            .collect::<Vec<_>>();
        intervals.sort_unstable();
        if intervals.windows(2).any(|window| window[0].1 >= window[1].0) {
            return None;
        }
        let earliest_start = intervals[0].0;
        let first_end = intervals
            .iter()
            .find(|(start, _)| *start == earliest_start)
            .map(|(_, end)| *end)
            .unwrap_or(usize::MAX);
        groups.push(SegmentGroup {
            intervals,
            earliest_start,
            first_end,
        });
    }

    let mut starts_by_frame = vec![Vec::<usize>::new(); frame_count + 1];
    for (segment, value) in segments.iter().enumerate() {
        starts_by_frame[value.start_frame].push(segment);
    }

    let mut pinned_group_slot = vec![None::<usize>; groups.len()];
    for constraint in constraints {
        if let SeamConstraint::External { target_state, slots } = constraint {
            for (slot, glyph) in slots {
                let segment = *frame_segment[*target_state].get(glyph)?;
                let group = group_of_segment[segment];
                let slot = *slot as usize;
                match pinned_group_slot[group] {
                    Some(existing) if existing != slot => return None,
                    _ => pinned_group_slot[group] = Some(slot),
                }
            }
        }
    }
    let max_pinned_slot = pinned_group_slot.iter().flatten().copied().max();
    let physical_slot_count = slot_count.max(max_pinned_slot.map(|slot| slot + 1).unwrap_or(0));
    if physical_slot_count > 256 {
        return None;
    }

    let mut group_slot = vec![None::<usize>; groups.len()];
    let mut slot_intervals = vec![Vec::<(usize, usize)>::new(); physical_slot_count];
    let mut pinned_logical_slot = vec![false; physical_slot_count];
    for (group, pinned) in pinned_group_slot.iter().enumerate() {
        let Some(slot) = *pinned else {
            continue;
        };
        for &(start, end) in &groups[group].intervals {
            if slot_intervals[slot]
                .iter()
                .any(|(existing_start, existing_end)| !(end < *existing_start || *existing_end < start))
            {
                return None;
            }
        }
        slot_intervals[slot].extend_from_slice(&groups[group].intervals);
        group_slot[group] = Some(slot);
        pinned_logical_slot[slot] = true;
    }

    for frame in 1..=frame_count {
        let mut fixed_changed = Vec::<usize>::new();
        for &segment in &starts_by_frame[frame] {
            let group = group_of_segment[segment];
            if let Some(slot) = group_slot[group] {
                fixed_changed.push(slot);
            }
        }
        fixed_changed.sort_unstable();

        let mut new_groups = (0..groups.len())
            .filter(|group| group_slot[*group].is_none() && groups[*group].earliest_start == frame)
            .collect::<Vec<_>>();
        new_groups.sort_unstable_by_key(|group| (groups[*group].first_end, *group));

        for group in new_groups {
            let intervals = &groups[group].intervals;
            let mut best_slot = None;
            let mut best_cost = usize::MAX;
            for slot in 0..physical_slot_count {
                let free = slot_intervals[slot].iter().all(|(existing_start, existing_end)| {
                    intervals
                        .iter()
                        .all(|(start, end)| end < existing_start || existing_end < start)
                });
                if !free {
                    continue;
                }
                let mut changed = fixed_changed.clone();
                changed.push(slot);
                changed.sort_unstable();
                let cost = charset_delta_cost_for_changed_slots_with_encoding(&changed, encoding);
                if cost < best_cost {
                    best_cost = cost;
                    best_slot = Some(slot);
                }
            }
            let slot = best_slot?;
            group_slot[group] = Some(slot);
            slot_intervals[slot].extend_from_slice(intervals);
            fixed_changed.push(slot);
            fixed_changed.sort_unstable();
        }
    }

    let mut slot_of_segment = vec![0usize; segment_count];
    for (segment, slot) in slot_of_segment.iter_mut().enumerate() {
        *slot = group_slot[group_of_segment[segment]]?;
    }

    let mut charmap_per_frame = Vec::<Vec<u64>>::with_capacity(frame_count);
    let mut current_charset = vec![0_u64; physical_slot_count];
    for frame in 1..=frame_count {
        for &segment in &starts_by_frame[frame] {
            current_charset[slot_of_segment[segment]] = segments[segment].glyph;
        }
        charmap_per_frame.push(current_charset.clone());
    }
    let mut screen_per_frame = Vec::<UpdateTextModeScreen>::with_capacity(frame_count);
    for frame in 1..=frame_count {
        let image = &images[frame - 1];
        let mut screen = UpdateTextModeScreen::default();
        for (offset, glyph) in image.chars.iter().enumerate() {
            let segment = *frame_segment[frame].get(glyph)?;
            screen.chars[offset] = slot_of_segment[segment] as u8;
        }
        screen_per_frame.push(screen);
    }

    let changed_logical_slots = (1..frame_count)
        .map(|frame_index| {
            (0..physical_slot_count)
                .filter(|slot| charmap_per_frame[frame_index - 1][*slot] != charmap_per_frame[frame_index][*slot])
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let logical_to_physical = optimize_charset_slot_order(
        &changed_logical_slots,
        physical_slot_count,
        encoding,
        &pinned_logical_slot,
    );

    for charmap in &mut charmap_per_frame {
        let mut physical = vec![0_u64; physical_slot_count];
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
            let screen = &screen_per_frame[frame_index];
            choose_best_text_mode_update(&screen.chars, &screen.chars, false, true)
        } else {
            let previous_screen = &screen_per_frame[frame_index - 1];
            let screen = &screen_per_frame[frame_index];
            let from_charset = &charmap_per_frame[frame_index - 1];
            debug_assert!(
                from_charset
                    .iter()
                    .zip(to_charset.iter())
                    .enumerate()
                    .all(|(slot, (from, to))| from == to || !previous_screen.chars.contains(&(slot as u8))),
                "frame {frame} updates a character slot that is still visible in the previous frame"
            );
            choose_best_text_mode_update(&previous_screen.chars, &screen.chars, true, false)
        };
        demo_frame.extend(&commands);
        result.push(demo_frame);
    }
    Some(result)
}

fn optimize_charset_slot_order(
    changed_per_frame: &[Vec<usize>],
    slot_count: usize,
    encoding: CharEncoding,
    pinned_slots: &[bool],
) -> Vec<u8> {
    assert_eq!(pinned_slots.len(), slot_count);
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
            if pinned_slots[first] {
                continue;
            }
            for second in (first + 1)..slot_count {
                if pinned_slots[second] {
                    continue;
                }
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
    build_frames_one_charmap_with_constraints(images, encoding, &[])
        .expect("unconstrained one-charmap allocation must be feasible")
}

fn build_frames_one_charmap_with_constraints(
    images: &ImageSequence<BitCharImage>,
    encoding: CharEncoding,
    constraints: &[SeamConstraint],
) -> Option<Vec<FrameBuilder>> {
    let mut result = vec![];

    let mut slot_glyph = vec![None::<BitEncodedChar>; 256];
    let mut glyph_slot = BTreeMap::<BitEncodedChar, u8>::new();
    for constraint in constraints {
        if let SeamConstraint::External { target_state, slots } = constraint {
            if *target_state == 0 || *target_state > images.len() {
                return None;
            }
            for (slot, glyph) in slots {
                let slot_index = *slot as usize;
                if let Some(existing) = slot_glyph[slot_index] {
                    if existing != *glyph {
                        return None;
                    }
                } else {
                    slot_glyph[slot_index] = Some(*glyph);
                }
                if let Some(existing) = glyph_slot.get(glyph) {
                    if *existing != *slot {
                        return None;
                    }
                } else {
                    glyph_slot.insert(*glyph, *slot);
                }
            }
        }
    }

    let chars = images.all_unique_chars();
    let mut remaining = chars
        .into_iter()
        .filter(|glyph| !glyph_slot.contains_key(glyph))
        .collect::<Vec<BitEncodedChar>>();
    remaining.sort_unstable();
    let mut free_slot = 0usize;
    for glyph in remaining {
        while free_slot < 256 && slot_glyph[free_slot].is_some() {
            free_slot += 1;
        }
        if free_slot >= 256 {
            return None;
        }
        slot_glyph[free_slot] = Some(glyph);
        glyph_slot.insert(glyph, free_slot as u8);
        free_slot += 1;
    }

    let charmap_len = slot_glyph
        .iter()
        .rposition(|glyph| glyph.is_some())
        .map(|slot| slot + 1)
        .unwrap_or(0);
    let charmap = slot_glyph[..charmap_len]
        .iter()
        .map(|glyph| glyph.unwrap_or(0))
        .collect::<Vec<BitEncodedChar>>();

    let mut text_screen = TextScreen::default();
    for (index, image) in images.iter().enumerate() {
        let mut frame_builder = FrameBuilder::default();
        let frame = index + 1;
        let mut new_text_screen = TextScreen::default();
        for (screen_index, char) in image.chars.iter().enumerate() {
            let screen_char = *glyph_slot.get(char)?;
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
    Some(result)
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
        for (mode, dithering) in [
            (ResourceMode::Multicolor(palette), DitheringMode::None),
            (ResourceMode::MulticolorBayer2x2(palette), DitheringMode::Bayer2x2),
            (ResourceMode::MulticolorBayer4x4(palette), DitheringMode::Bayer4x4),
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
                .map(|image| MulticolorText::new(dithering, palette).convert(image))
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

        for (mode, dithering) in [
            (ResourceMode::BlackWhiteBayer2x2, DitheringMode::Bayer2x2),
            (ResourceMode::BlackWhiteBayer4x4, DitheringMode::Bayer4x4),
        ] {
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
                .map(|image| DitheredText::new(dithering).convert(image))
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
    fn newsprint_accepts_upscaled_160x100_and_rejects_other_sizes() {
        let path = temp_dir("newsprint-size");
        let mode = ResourceMode::BlackWhiteNewsprint(NewsprintRotation::Deg45, NewsprintThickness::FourPixels);

        write_test_png(&path.join("0001.png"), 160, 100, |x, y| {
            let level = if x == 3 && y == 4 { 255 } else { 0 };
            SRGB::from_rgb(level, level, level)
        });
        let resource = RenderResource::from_path(&path).unwrap();
        let encoded = encode_render_resource(&resource, mode, &ResourceUsage::default()).unwrap();
        assert_eq!(encoded.frames.frames.len(), 1);

        write_test_png(&path.join("0001.png"), 320, 100, |_, _| SRGB::from_rgb(128, 128, 128));
        let resource = RenderResource::from_path(&path).unwrap();
        let error = encode_render_resource(&resource, mode, &ResourceUsage::default()).unwrap_err();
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

        write_test_png(&path.join("0001.png"), 320, 200, |_, _| SRGB::from_rgb(128, 128, 128));
        let resource = RenderResource::from_path(&path).unwrap();
        let encoded = encode_render_resource(&resource, mode, &ResourceUsage::default()).unwrap();
        assert_eq!(encoded.frames.frames.len(), 1);

        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn newsprint_resources_encode_with_1x1_commands_and_round_trip() {
        use crate::command::Command;

        let path = temp_dir("newsprint-roundtrip");
        for frame in [1usize, 2usize] {
            write_test_png(&path.join(format!("{frame:04}.png")), 320, 200, |x, y| {
                let level = if frame == 2 && x < 64 && y < 64 { 180 } else { 100 };
                SRGB::from_rgb(level, level, level)
            });
        }
        let resource = RenderResource::from_path(&path).unwrap();
        let source_images = resource
            .frame_paths
            .iter()
            .map(|path| crate::render_resource::try_read_png(path).unwrap())
            .collect::<Vec<_>>();

        let rotation = NewsprintRotation::Deg45;
        let thickness = NewsprintThickness::ThreePixels;
        let mode = ResourceMode::BlackWhiteNewsprint(rotation, thickness);
        let encoded = encode_render_resource(&resource, mode, &ResourceUsage::default()).unwrap();

        // Line screens vary per pixel and do not survive block/row
        // duplication, so the raw 1x1 glyph encoding must be selected.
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
                    "{mode} emitted a compressed charset command for newsprint"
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

        let expected = source_images
            .iter()
            .map(|image| NewsprintText::new(rotation, thickness).convert(image))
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
                "{mode} lost newsprint glyph at cell {offset}"
            );
        }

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
        for (mode, dithering) in [
            (ResourceMode::BlackWhiteBayer2x2, DitheringMode::Bayer2x2),
            (ResourceMode::BlackWhiteBayer4x4, DitheringMode::Bayer4x4),
        ] {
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
            let dithered = DitheredText::new(dithering).convert(&image);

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
    #[test]
    fn seam_constrained_initial_allocation_supports_a_loop_edge() {
        use crate::charmap::encoding::decode_char;

        // 5 frames with 60 visible glyphs each: A -> X1 -> X2 -> X3 -> C.
        // 300 unique glyphs force the dynamic `initial` strategy. The loop
        // edge is S5 (C) -> S1 (A), whose screen glyph union is only 120
        // glyphs. Give A the numerically highest patterns so Belady's
        // tie-break evicts A before X1 while frame 4 loads the tail of X3.
        let mut glyphs = (1..=400_u16).map(decode_char).collect::<Vec<_>>();
        glyphs.sort_unstable();
        let a = glyphs[glyphs.len() - 60..].to_vec();
        let x1 = glyphs[glyphs.len() - 120..glyphs.len() - 60].to_vec();
        let x2 = glyphs[glyphs.len() - 180..glyphs.len() - 120].to_vec();
        let x3 = glyphs[glyphs.len() - 240..glyphs.len() - 180].to_vec();
        let c = glyphs[glyphs.len() - 300..glyphs.len() - 240].to_vec();

        let mut images = ImageSequence::<BitCharImage>::new();
        for set in [&a, &x1, &x2, &x3, &c] {
            let mut image = BitCharImage::new(40, 25);
            for (offset, cell) in image.chars.iter_mut().enumerate() {
                *cell = set[offset % set.len()];
            }
            images.push(image);
        }

        let usage = ResourceUsage {
            plays: vec![PlaybackRange { offset: 0, count: 5 }],
            transitions: vec![PlaybackTransition {
                from_frame: 5,
                target_offset: 0,
            }],
        };
        let encoding = CharEncoding::TwoByTwo;

        // The unconstrained allocation reloads C into A's evicted slots, so
        // the loop seam touches both the source and target visible slots.
        let unconstrained = CandidateFrames::unevaluated(build_frames_initial(&images, encoding));
        let states = candidate_states(&unconstrained).unwrap();
        let native_bytes = unconstrained
            .frames
            .iter()
            .map(|frame| command_bytes(&frame.commands))
            .collect::<Vec<_>>();
        assert!(
            transition_cost_estimate(&states, &native_bytes, encoding, &usage).is_none(),
            "test setup must make the unconstrained loop seam unsafe"
        );

        // The seam-aware candidate keeps every C slot stable between S1 and
        // S5, so a charset-then-screen bridge can loop back to frame 1.
        let candidates = Strategy::Initial.build_frame_candidates(&images, encoding, &usage, &[]);
        let supported = candidates.iter().find_map(|candidate| {
            let states = candidate_states(candidate)?;
            let native_bytes = candidate
                .frames
                .iter()
                .map(|frame| command_bytes(&frame.commands))
                .collect::<Vec<_>>();
            transition_cost_estimate(&states, &native_bytes, encoding, &usage).map(|cost| (states, cost))
        });
        let (states, cost) = supported.expect("seam-aware candidate must make the loop bridgeable");
        assert!(cost > 0);
        let last = &states[5];
        let first_output = &states[1];
        assert!(
            crate::encoder::transition::build_bridge_with_encoding(last, first_output, encoding).is_some(),
            "loop seam must render frame 1 without absolute fallback"
        );
    }

    #[test]
    fn external_transition_constraint_keeps_source_screen_bridgeable() {
        let path = temp_dir("external-seam");
        for frame in [1usize, 2usize] {
            write_test_png(&path.join(format!("{frame:04}.png")), 320, 200, |x, y| {
                if (x / 8 + y / 8 + frame) % 2 == 0 {
                    SRGB::from_rgb(255, 255, 255)
                } else {
                    SRGB::from_rgb(0, 0, 0)
                }
            });
        }
        let resource = RenderResource::from_path(&path).unwrap();
        let unconstrained =
            encode_render_resource(&resource, ResourceMode::BlackWhite, &ResourceUsage::default()).unwrap();
        let unconstrained_states = evaluate_records(
            &unconstrained
                .frames
                .frames
                .iter()
                .map(FrameBuilder::frame_record_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let target = FrameState::from_state(&unconstrained_states[1]);
        let used = target.screen.iter().copied().collect::<BTreeSet<_>>();
        let other_slot = *used
            .iter()
            .find(|slot| **slot != 0)
            .expect("frame 1 must use more than one glyph slot");
        let glyph_at_other = target.charset[other_slot as usize];
        let glyph_at_zero = target.charset[0];
        assert_ne!(glyph_at_other, glyph_at_zero);

        let mut source = target.clone();
        source.charset[0] = glyph_at_other;
        source.charset[other_slot as usize] = glyph_at_zero;
        source.screen = [0; 1000];
        assert!(
            build_bridge_with_encoding(&source, &target, unconstrained.frames.char_encoding).is_none(),
            "test setup must make the unconstrained target unreachable from the source"
        );

        let constrained = encode_render_resource_with_predecessors(
            &resource,
            ResourceMode::BlackWhite,
            &ResourceUsage::default(),
            &[ExternalTransition {
                target_offset: 0,
                from: source.clone(),
            }],
        )
        .unwrap();
        let states = evaluate_records(
            &constrained
                .frames
                .frames
                .iter()
                .map(FrameBuilder::frame_record_bytes)
                .collect::<Vec<_>>(),
        )
        .unwrap();
        let state1 = FrameState::from_state(&states[1]);
        let bridge = build_bridge_with_encoding(&source, &state1, constrained.frames.char_encoding)
            .expect("constrained target output must be reachable from the predecessor");
        let rendered = |state: &FrameState| {
            state
                .screen
                .iter()
                .map(|slot| state.charset[*slot as usize])
                .collect::<Vec<_>>()
        };
        assert_eq!(rendered(&state1), rendered(&target));

        let mut record = FrameBuilder::default();
        record.extend(&bridge.commands);
        let applied = crate::evaluator::evaluate_records_from(
            crate::evaluator::state::State::from_frame_state(&source),
            &[record.frame_record_bytes()],
        )
        .unwrap();
        assert_eq!(FrameState::from_state(&applied[0]), state1);

        fs::remove_dir_all(path).unwrap();
    }
}
