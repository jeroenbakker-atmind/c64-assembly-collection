//! High-level façade for building a scripted intro.
//!
//! Authors register whole resources and write ordinary control flow. The
//! façade owns planner defaults, contiguous frame-slot allocation, emission,
//! application assembly, validation, timing reports, and disk mastering order.

use std::{
    collections::{BTreeMap, BTreeSet},
    error, fmt, fs, io,
    path::{Path, PathBuf},
};

use c64::{
    create_disk::{initialize_disk, write_master_ranges, PackageDisk},
    image_io::write_png::try_write_png,
};
use c64_assembler::{
    builder::{ApplicationBuilder, InstructionBuilder, ModuleBuilder},
    generator::{Generator, ProgramGenerator},
    validator::{Error as AssemblerError, Validator},
    Application,
};
use c64_colors::colors::Color;
use c64_colors::palette::Palette4;
use cbm::{
    disk::{directory::FileType, Id},
    Petscii,
};

use crate::{
    build_report::render_build_report,
    builder::frame::FrameBuilder,
    command::modules::EngineBuilder,
    evaluator::{
        decode_playback_record, evaluate_records,
        state::{FrameState, State},
    },
    render_resource::{
        encode_render_resource_with_predecessors, ExternalTransition, PlaybackRange, PlaybackTransition,
        RenderResource, RenderResourceError, ResourceUsage,
    },
    sequence::{
        EmitError, EntryMode, MasterPlanner, MasterPlannerConfig, PlanError, ResourceId, ResourcePlan, ResourceReport,
        Sequence, SequenceEmitter, SequenceStep,
    },
};

use crate::builder::frames::EncodedFrames;

pub use crate::render_resource::{NewsprintRotation, NewsprintThickness, ResourceMode};
pub use crate::sequence::Condition;

/// Refreshes waited after reset before the first disk command. A real 1541
/// runs a long RAM self-test before it answers ATN; 20 refreshes allow ~1.6 s
/// on PAL.
const DEFAULT_DRIVE_READY_REFRESHES: u8 = 20;

/// The generated program must end before the bank-0 charset at `$2800`.
const PROGRAM_START: u16 = 0x0800;
const PROGRAM_LIMIT: u16 = 0x2800;

#[derive(Debug)]
pub enum IntroError {
    Plan(PlanError),
    Emit(EmitError),
    Assembler(AssemblerError),
    Io(io::Error),
    InvalidScript(String),
    RenderResource(RenderResourceError),
    ProgramTooLarge { end: u16, limit: u16 },
}

impl fmt::Display for IntroError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IntroError::Plan(error) => write!(f, "{error}"),
            IntroError::Emit(error) => write!(f, "{error}"),
            IntroError::Assembler(error) => write!(f, "assembler error: {error:?}"),
            IntroError::Io(error) => write!(f, "disk error: {error}"),
            IntroError::InvalidScript(message) => write!(f, "invalid intro script: {message}"),
            IntroError::RenderResource(error) => write!(f, "{error}"),
            IntroError::ProgramTooLarge { end, limit } => {
                write!(f, "intro program ends at ${end:04X}; limit is ${limit:04X}")
            }
        }
    }
}

impl error::Error for IntroError {
    fn source(&self) -> Option<&(dyn error::Error + 'static)> {
        match self {
            IntroError::Plan(error) => Some(error),
            IntroError::Emit(error) => Some(error),
            IntroError::Io(error) => Some(error),
            IntroError::RenderResource(error) => Some(error),
            _ => None,
        }
    }
}

impl From<PlanError> for IntroError {
    fn from(error: PlanError) -> Self {
        IntroError::Plan(error)
    }
}

impl From<EmitError> for IntroError {
    fn from(error: EmitError) -> Self {
        IntroError::Emit(error)
    }
}

impl From<AssemblerError> for IntroError {
    fn from(error: AssemblerError) -> Self {
        IntroError::Assembler(error)
    }
}

impl From<io::Error> for IntroError {
    fn from(error: io::Error) -> Self {
        IntroError::Io(error)
    }
}

impl From<RenderResourceError> for IntroError {
    fn from(error: RenderResourceError) -> Self {
        IntroError::RenderResource(error)
    }
}

/// One registered frame resource. It may use several consecutive 4 KiB slots,
/// but it is still one load and one entry in the runtime resource table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FrameResource {
    id: ResourceId,
    frames: u16,
}

/// A non-frame resource such as music or a lookup table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Blob {
    id: ResourceId,
}

/// Key used to identify a resource registered with an intro.
///
/// Any cloneable, orderable type with a [`fmt::Display`] representation can be
/// used. The display text is the build-time resource name used in reports,
/// diagnostics, and generated symbols, so a locally defined enum can control
/// those names by implementing `Display`.
pub trait ResourceKey: Clone + Ord + fmt::Display {}

impl<T: Clone + Ord + fmt::Display> ResourceKey for T {}

/// Key-to-resource table shared by every level of an intro script.
#[derive(Debug, Clone)]
struct IntroResources<K> {
    frame_resources: BTreeMap<K, FrameResource>,
    blobs: BTreeMap<K, Blob>,
}

impl<K> Default for IntroResources<K> {
    fn default() -> Self {
        Self {
            frame_resources: BTreeMap::new(),
            blobs: BTreeMap::new(),
        }
    }
}

/// Build-time script AST. It lowers to `SequenceStep` and then to ordinary
/// 6502 assembly; there is no runtime script interpreter.
#[derive(Debug, Clone)]
pub struct IntroScript<K> {
    sequence: Sequence,
    resources: IntroResources<K>,
    error: Option<String>,
    nested: bool,
}

impl<K: ResourceKey> IntroScript<K> {
    fn raw(name: impl Into<String>, nested: bool, resources: IntroResources<K>) -> Self {
        Self {
            sequence: Sequence::new(name),
            resources,
            error: None,
            nested,
        }
    }

    fn fail(&mut self, message: impl Into<String>) {
        if self.error.is_none() {
            self.error = Some(message.into());
        }
    }

    fn fail_unknown(&mut self, key: K) -> &mut Self {
        self.fail(format!("unknown resource {key}"));
        self
    }

    fn propagate_body_error(&mut self, body: &IntroScript<K>) {
        if self.error.is_none() {
            self.error = body.error.clone();
        }
    }

    pub fn wait_refreshes(&mut self, refreshes: u8) -> &mut Self {
        if refreshes == 0 {
            self.fail("WaitRefreshes count must be non-zero");
            return self;
        }
        self.sequence = self.sequence.clone().wait_refreshes(refreshes);
        self
    }

    /// Set the single-colour text-mode palette at this point in the script.
    ///
    /// Frame resources carry only screen and charset updates; the script owns
    /// the palette and VIC-II mode. `background` becomes the background and
    /// border colour, `foreground` fills colour RAM, and VIC-II multicolour
    /// mode is cleared.
    ///
    /// Like `load` and `wait_loaded`, this is a top-level step and is rejected
    /// inside `repeat_count` / `repeat_until` bodies.
    pub fn palette(&mut self, background: Color, foreground: Color) -> &mut Self {
        if self.nested {
            self.fail("palette is only allowed at the top level of a script");
            return self;
        }
        self.sequence = self.sequence.clone().palette(background, foreground);
        self
    }

    /// Set the four-colour multicolour text palette and enable multicolour mode.
    ///
    /// `palette.colors[0..3]` are written as background, colour 1 and colour 2
    /// to `$D021`..`$D023`. The foreground (`colors[3]`) fills colour RAM with
    /// bit 3 set and must therefore be a colour in 0..=7. Like [`Self::palette`],
    /// this is top-level only.
    pub fn palette_multicolor(&mut self, palette: Palette4) -> &mut Self {
        if self.nested {
            self.fail("palette_multicolor is only allowed at the top level of a script");
            return self;
        }
        if u8::from(palette.colors[3]) > 7 {
            self.fail("palette_multicolor foreground must be a colour in 0..=7");
            return self;
        }
        self.sequence = self.sequence.clone().palette_multicolor(palette);
        self
    }

    /// Load one registered resource, frame or blob, by its registration key.
    pub fn load(&mut self, key: K) -> &mut Self {
        if self.nested {
            self.fail("load is only allowed at the top level of a script");
            return self;
        }
        let resource = self
            .resources
            .frame_resources
            .get(&key)
            .map(|frame| frame.id)
            .or_else(|| self.resources.blobs.get(&key).map(|blob| blob.id));
        if let Some(id) = resource {
            self.sequence = self.sequence.clone().load(id);
        } else {
            self.fail_unknown(key);
        }
        self
    }

    pub fn wait_loaded(&mut self) -> &mut Self {
        if self.nested {
            self.fail("wait_loaded is only allowed at the top level of a script");
            return self;
        }
        self.sequence = self.sequence.clone().wait_loaded();
        self
    }

    /// Play the whole registered resource.
    pub fn play(&mut self, key: K) -> &mut Self {
        match self.resources.frame_resources.get(&key) {
            Some(frame) => self.play_frame(*frame, 0, frame.frames),
            None => self.fail_unknown(key),
        }
    }

    /// Play part of one registered resource, by its registration key.
    pub fn play_range(&mut self, key: K, offset: u16, count: u16) -> &mut Self {
        match self.resources.frame_resources.get(&key) {
            Some(frame) => self.play_frame(*frame, offset, count),
            None => self.fail_unknown(key),
        }
    }

    fn play_frame(&mut self, frame: FrameResource, offset: u16, count: u16) -> &mut Self {
        if count == 0 {
            self.fail("play count must be non-zero");
            return self;
        }
        if offset.checked_add(count).is_none_or(|end| end > frame.frames) {
            self.fail(format!(
                "play range {}..{} exceeds resource frame count {}",
                offset,
                offset.saturating_add(count),
                frame.frames
            ));
            return self;
        }
        self.sequence = self.sequence.clone().play(frame.id, offset, count);
        self
    }

    pub fn repeat_count<F>(&mut self, count: u16, body: F) -> &mut Self
    where
        F: FnOnce(&mut IntroScript<K>),
    {
        if self.nested {
            self.fail("repeats must not be nested");
            return self;
        }
        let mut body_script = IntroScript::raw("_repeat_body", true, self.resources.clone());
        body(&mut body_script);
        self.propagate_body_error(&body_script);
        self.sequence.steps.push(SequenceStep::RepeatCount {
            count,
            prelude: Vec::new(),
            body: body_script.sequence.steps,
        });
        self
    }

    /// `LoadComplete` is a post-check loop: one whole body pass always plays
    /// before the condition is tested, and the loop owns the load result check.
    pub fn repeat_until<F>(&mut self, condition: Condition, body: F) -> &mut Self
    where
        F: FnOnce(&mut IntroScript<K>),
    {
        if self.nested {
            self.fail("repeats must not be nested");
            return self;
        }
        let mut body_script = IntroScript::raw("_until_body", true, self.resources.clone());
        body(&mut body_script);
        self.propagate_body_error(&body_script);
        self.sequence.steps.push(SequenceStep::RepeatUntil {
            condition,
            prelude: Vec::new(),
            body: body_script.sequence.steps,
        });
        self
    }
}

#[derive(Debug, Clone)]
struct ExplicitFrame<K> {
    key: K,
    name: String,
    act: u32,
    first: u16,
    last: u16,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
struct BlobRegistration<K> {
    key: K,
    name: String,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
enum FrameResourceRegistration<K> {
    RenderPath {
        key: K,
        name: String,
        path: PathBuf,
        mode: ResourceMode,
    },
    #[cfg(test)]
    Encoded {
        key: K,
        name: String,
        frames: EncodedFrames,
    },
}

impl<K> FrameResourceRegistration<K> {
    fn name(&self) -> &str {
        match self {
            FrameResourceRegistration::RenderPath { name, .. } => name,
            #[cfg(test)]
            FrameResourceRegistration::Encoded { name, .. } => name,
        }
    }
}

struct PreparedFrameResource<K> {
    key: K,
    name: String,
    frame_count: u16,
    source: PreparedFrameResourceSource,
}

enum PreparedFrameResourceSource {
    Render {
        resource: RenderResource,
        mode: ResourceMode,
    },
    #[cfg(test)]
    Encoded(EncodedFrames),
}

/// Entry point for a short, author-facing intro file.
#[derive(Debug, Clone)]
pub struct IntroBuilder<K = &'static str> {
    entry_label: String,
    drive_ready_refreshes: u8,
    frame_resources: Vec<FrameResourceRegistration<K>>,
    frames: Vec<ExplicitFrame<K>>,
    blobs: Vec<BlobRegistration<K>>,
    planner_config: Option<MasterPlannerConfig>,
    extra_prgs: Vec<(String, Vec<u8>)>,
    debug: bool,
    debug_export_path: Option<PathBuf>,
}

impl<K: ResourceKey> IntroBuilder<K> {
    pub fn drive_ready_refreshes(mut self, refreshes: u8) -> Self {
        self.drive_ready_refreshes = refreshes;
        self
    }

    /// Register one whole frame resource from a rendered frame directory.
    /// Acts are numbered by registration order.
    pub fn resource(mut self, key: K, path: impl AsRef<Path>, mode: ResourceMode) -> Self {
        self.frame_resources.push(FrameResourceRegistration::RenderPath {
            name: key.to_string(),
            key,
            path: path.as_ref().to_path_buf(),
            mode,
        });
        self
    }

    #[cfg(test)]
    fn resource_encoded(mut self, key: K, frames: &EncodedFrames) -> Self {
        self.frame_resources.push(FrameResourceRegistration::Encoded {
            name: key.to_string(),
            key,
            frames: frames.clone(),
        });
        self
    }

    pub fn frames(mut self, key: K, act: u32, first: u16, last: u16, bytes: Vec<u8>) -> Self {
        self.frames.push(ExplicitFrame {
            name: key.to_string(),
            key,
            act,
            first,
            last,
            bytes,
        });
        self
    }

    pub fn blob(mut self, key: K, bytes: Vec<u8>) -> Self {
        self.blobs.push(BlobRegistration {
            name: key.to_string(),
            key,
            bytes,
        });
        self
    }

    /// Advanced escape hatch. Defaults reproduce the long-standing memory map.
    pub fn planner_config(mut self, config: MasterPlannerConfig) -> Self {
        self.planner_config = Some(config);
        self
    }

    /// Allow the state-independent absolute transition when no bridge is safe.
    ///
    /// This is off by default so authors notice the larger, visually heavier
    /// fallback. It is required when an animation replays from its final frame
    /// back to frame 1, because neither bridge order can preserve the screen.
    pub fn allow_absolute_entry(mut self, allow: bool) -> Self {
        self.planner_config
            .get_or_insert_with(MasterPlannerConfig::default)
            .allow_absolute_entry = allow;
        self
    }

    pub fn extra_prg(mut self, name: impl Into<String>, bytes: Vec<u8>) -> Self {
        self.extra_prgs.push((name.into(), bytes));
        self
    }

    /// Emit the border trace used to diagnose interrupt ownership.
    ///
    /// Release builds must not call this: when the flag is left off, the
    /// generated engine contains no `$D020` writes and no debug counters.
    pub fn enable_debug(mut self) -> Self {
        self.debug = true;
        self
    }

    /// Write a numbered PNG sequence of the frames played by the script to
    /// `path` during [`IntroBuild::write_disk`].
    ///
    /// Export is active only when debugging is also enabled with
    /// [`Self::enable_debug`]. Each PNG renders the visible text screen and
    /// the charset panel using the active single-colour or multicolour script
    /// palette, including newly written and currently used glyphs.
    pub fn debug_export(mut self, path: impl AsRef<Path>) -> Self {
        self.debug_export_path = Some(path.as_ref().to_path_buf());
        self
    }

    pub fn script<F>(self, script: F) -> Result<IntroBuild, IntroError>
    where
        F: FnOnce(&mut IntroScript<K>) -> Result<(), IntroError>,
    {
        let Self {
            entry_label,
            drive_ready_refreshes,
            frame_resources,
            frames,
            blobs,
            planner_config,
            extra_prgs,
            debug,
            debug_export_path,
        } = self;

        let mut planner = match planner_config {
            Some(config) => MasterPlanner::new(config)?,
            None => MasterPlanner::with_defaults()?,
        };

        validate_resource_names(&frame_resources, &frames, &blobs)?;

        let mut prepared_frame_resources = Vec::with_capacity(frame_resources.len());
        for registration in frame_resources {
            match registration {
                FrameResourceRegistration::RenderPath { key, name, path, mode } => {
                    let resource = RenderResource::from_path(&path)?;
                    let frame_count = resource.frame_count();
                    prepared_frame_resources.push(PreparedFrameResource {
                        key,
                        name,
                        frame_count,
                        source: PreparedFrameResourceSource::Render { resource, mode },
                    });
                }
                #[cfg(test)]
                FrameResourceRegistration::Encoded { key, name, frames } => {
                    if frames.frames.is_empty() {
                        return Err(PlanError::InvalidResource(format!("{name}: no frames")).into());
                    }
                    if frames.frames.len() > u16::MAX as usize {
                        return Err(
                            PlanError::InvalidResource(format!("{name}: more than {} frames", u16::MAX)).into(),
                        );
                    }
                    let frame_count = frames.frames.len() as u16;
                    prepared_frame_resources.push(PreparedFrameResource {
                        key,
                        name,
                        frame_count,
                        source: PreparedFrameResourceSource::Encoded(frames),
                    });
                }
            }
        }

        if prepared_frame_resources.len() + frames.len() + blobs.len() > u8::MAX as usize {
            return Err(PlanError::TooManyResources.into());
        }

        let mut resources = IntroResources::default();
        let mut next_id: ResourceId = 0;
        for frame_resource in &prepared_frame_resources {
            resources.frame_resources.insert(
                frame_resource.key.clone(),
                FrameResource {
                    id: next_id,
                    frames: frame_resource.frame_count,
                },
            );
            next_id += 1;
        }
        for frame in &frames {
            if frame.last < frame.first {
                return Err(PlanError::InvalidResource(format!("{}: last_frame < first_frame", frame.name)).into());
            }
            let frame_count = frame
                .last
                .checked_sub(frame.first)
                .and_then(|count| count.checked_add(1))
                .ok_or_else(|| PlanError::InvalidResource(format!("{}: frame range overflows", frame.name)))?;
            resources.frame_resources.insert(
                frame.key.clone(),
                FrameResource {
                    id: next_id,
                    frames: frame_count,
                },
            );
            next_id += 1;
        }
        for blob in &blobs {
            resources.blobs.insert(blob.key.clone(), Blob { id: next_id });
            next_id += 1;
        }

        let mut base_sequence = Sequence::new(&entry_label).init();
        if drive_ready_refreshes > 0 {
            base_sequence = base_sequence.wait_refreshes(drive_ready_refreshes);
        }
        let mut script_builder = IntroScript {
            sequence: base_sequence,
            resources,
            error: None,
            nested: false,
        };
        script(&mut script_builder)?;
        if let Some(message) = script_builder.error {
            return Err(IntroError::InvalidScript(message));
        }

        let (usages, external_edges) =
            collect_resource_usages(&script_builder.sequence, prepared_frame_resources.len());
        let mut encoded_frames = vec![None::<EncodedFrames>; prepared_frame_resources.len()];
        let mut encoded_states = vec![None::<Vec<FrameState>>; prepared_frame_resources.len()];
        for index in resource_encoding_order(prepared_frame_resources.len(), &external_edges) {
            let frame_resource = &prepared_frame_resources[index];
            let mut external_transitions = Vec::new();
            for edge in external_edges.iter().filter(|edge| edge.target as usize == index) {
                let source_index = edge.source as usize;
                if source_index == index {
                    continue;
                }
                let Some(source_states) = encoded_states.get(source_index).and_then(Option::as_ref) else {
                    continue;
                };
                let Some(state) = source_states.get(edge.source_frame as usize) else {
                    continue;
                };
                external_transitions.push(ExternalTransition {
                    target_offset: edge.target_offset,
                    from: state.clone(),
                });
            }
            let frames = match &frame_resource.source {
                PreparedFrameResourceSource::Render { resource, mode } => {
                    encode_render_resource_with_predecessors(resource, *mode, &usages[index], &external_transitions)?
                        .frames
                }
                #[cfg(test)]
                PreparedFrameResourceSource::Encoded(frames) => frames.clone(),
            };
            if frames.frames.len() != frame_resource.frame_count as usize {
                return Err(PlanError::InvalidResource(format!(
                    "{}: encoder produced {} frames, expected {}",
                    frame_resource.name,
                    frames.frames.len(),
                    frame_resource.frame_count
                ))
                .into());
            }
            let records = frames
                .frames
                .iter()
                .map(FrameBuilder::frame_record_bytes)
                .collect::<Vec<_>>();
            let states = evaluate_records(&records)
                .map(|states| states.iter().map(FrameState::from_state).collect::<Vec<_>>())
                .unwrap_or_default();
            encoded_states[index] = Some(states);
            encoded_frames[index] = Some(frames);
        }
        let mut encoded_frame_resources = Vec::with_capacity(prepared_frame_resources.len());
        for (frame_resource, frames) in prepared_frame_resources.into_iter().zip(encoded_frames) {
            encoded_frame_resources.push((
                frame_resource.name,
                frames.expect("every prepared frame resource must be encoded"),
            ));
        }

        for (act, (name, frames)) in encoded_frame_resources.iter().enumerate() {
            let id = planner.add_encoded_frames(act as u32 + 1, name, frames)?;
            debug_assert_eq!(id as usize, act);
        }
        for frame in frames {
            planner.add_frame_resource(frame.name.clone(), frame.act, frame.first, frame.last, frame.bytes)?;
        }
        for blob in blobs {
            planner.add_blob(blob.name.clone(), blob.bytes)?;
        }

        let mut sequence = script_builder.sequence.end();
        planner.finalize_resources(&mut sequence)?;
        let mut plan = planner.build()?;
        plan.allocate_slots(&sequence)?;
        plan.annotate_timing(&sequence);

        let debug_export = match (debug, debug_export_path) {
            (true, Some(directory)) => Some(DebugExport {
                directory,
                frames: DebugPlayback::new(&plan).expand(&sequence)?,
            }),
            _ => None,
        };

        let application = build_application(&plan, &sequence, &entry_label, debug)?;
        application.validate()?;
        let prg = ProgramGenerator::default().generate(application)?;
        let program_end = prg
            .len()
            .checked_sub(2)
            .and_then(|payload_len| PROGRAM_START.checked_add(payload_len as u16))
            .ok_or_else(|| IntroError::InvalidScript("generated program is too short".to_string()))?;
        if program_end > PROGRAM_LIMIT {
            return Err(IntroError::ProgramTooLarge {
                end: program_end,
                limit: PROGRAM_LIMIT,
            });
        }

        Ok(IntroBuild {
            name: entry_label,
            prg,
            plan,
            sequence,
            extra_prgs,
            debug_export,
        })
    }
}

impl Intro {
    pub fn new<K: ResourceKey>(entry_label: impl Into<String>) -> IntroBuilder<K> {
        IntroBuilder {
            entry_label: entry_label.into(),
            drive_ready_refreshes: DEFAULT_DRIVE_READY_REFRESHES,
            frame_resources: Vec::new(),
            frames: Vec::new(),
            blobs: Vec::new(),
            planner_config: None,
            extra_prgs: Vec::new(),
            debug: false,
            debug_export_path: None,
        }
    }
}

pub struct Intro;

/// Completed build. All composition details are private; use the accessors.
#[derive(Debug, Clone)]
pub struct IntroBuild {
    name: String,
    prg: Vec<u8>,
    plan: ResourcePlan,
    sequence: Sequence,
    extra_prgs: Vec<(String, Vec<u8>)>,
    debug_export: Option<DebugExport>,
}

#[derive(Debug, Clone)]
struct DebugExport {
    directory: PathBuf,
    frames: Vec<State>,
}

impl DebugExport {
    fn write(&self) -> io::Result<()> {
        fs::create_dir_all(&self.directory)?;
        for (index, frame) in self.frames.iter().enumerate() {
            let path = self.directory.join(format!("{index:04}.png"));
            try_write_png(path, frame)?;
        }
        Ok(())
    }
}

impl IntroBuild {
    pub fn prg(&self) -> &[u8] {
        &self.prg
    }

    pub fn plan_hash(&self) -> u64 {
        self.plan.plan_hash()
    }

    /// Re-annotates the timing report from the final sequence and formats it.
    pub fn report_markdown(&mut self) -> String {
        self.plan.annotate_timing(&self.sequence);
        ResourceReport::markdown_table(&self.plan.reports)
    }

    /// Master raw resource regions first, then add the intro PRG and any
    /// explicitly registered extra PRGs as ordinary DOS files. The finished
    /// layout is also written to `build-<introname>.md` next to the disk.
    pub fn write_disk(self, path: &Path, disk_name: &str, disk_id: &[u8], prg_name: &str) -> Result<(), IntroError> {
        let ranges = self.plan.mastered_ranges_checked()?;
        let mut disk = initialize_disk(path, Petscii::from_str(disk_name), Id::from_bytes(disk_id))?;
        write_master_ranges(&mut disk, &ranges)?;
        disk.add_bytes(&self.prg, Petscii::from_str(prg_name), FileType::PRG)?;
        for (name, bytes) in &self.extra_prgs {
            disk.add_bytes(bytes, Petscii::from_str(name), FileType::PRG)?;
        }

        let report = render_build_report(&self.name, disk_name, &disk, &self.plan, &ranges, &self.prg)?;
        let report_path = build_report_path(path, &self.name);
        fs::write(report_path, report)?;
        if let Some(debug_export) = &self.debug_export {
            debug_export.write()?;
        }
        Ok(())
    }
}

fn build_report_path(disk_path: &Path, intro_name: &str) -> std::path::PathBuf {
    let directory = disk_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    directory.join(format!("build-{intro_name}.md"))
}

fn validate_resource_names<K>(
    frame_resources: &[FrameResourceRegistration<K>],
    frames: &[ExplicitFrame<K>],
    blobs: &[BlobRegistration<K>],
) -> Result<(), PlanError> {
    let mut seen = BTreeSet::new();
    let names = frame_resources
        .iter()
        .map(FrameResourceRegistration::name)
        .chain(frames.iter().map(|frame| frame.name.as_str()))
        .chain(blobs.iter().map(|blob| blob.name.as_str()));
    for name in names {
        if name.is_empty() {
            return Err(PlanError::InvalidResource("name must not be empty".to_string()));
        }
        if !seen.insert(name) {
            return Err(PlanError::DuplicateName(name.to_string()));
        }
    }
    Ok(())
}

/// One script-observed transition whose predecessor belongs to a different
/// frame resource. Such transitions cannot be constrained locally, but the
/// target resource can preserve the predecessor's visible charset slots so the
/// planner can emit an aligned bridge instead of an absolute rebuild.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ExternalTransitionEdge {
    source: ResourceId,
    source_frame: u16,
    target: ResourceId,
    target_offset: u16,
}

fn resource_encoding_order(resource_count: usize, edges: &[ExternalTransitionEdge]) -> Vec<usize> {
    let mut adjacency = vec![BTreeSet::<usize>::new(); resource_count];
    let mut indegree = vec![0usize; resource_count];
    for edge in edges {
        let source = edge.source as usize;
        let target = edge.target as usize;
        if source >= resource_count || target >= resource_count || source == target {
            continue;
        }
        if adjacency[source].insert(target) {
            indegree[target] += 1;
        }
    }
    let mut ready = (0..resource_count)
        .filter(|index| indegree[*index] == 0)
        .collect::<BTreeSet<_>>();
    let mut order = Vec::with_capacity(resource_count);
    while let Some(index) = ready.pop_first() {
        order.push(index);
        for target in adjacency[index].iter().copied().collect::<Vec<_>>() {
            indegree[target] -= 1;
            if indegree[target] == 0 {
                ready.insert(target);
            }
        }
    }
    if order.len() < resource_count {
        // Keep deterministic progress on cyclic scripts; edges whose
        // predecessor has not been encoded yet fall back to absolute entries.
        for index in 0..resource_count {
            if !order.contains(&index) {
                order.push(index);
            }
        }
    }
    order
}

fn collect_resource_usages(
    sequence: &Sequence,
    resource_count: usize,
) -> (Vec<ResourceUsage>, Vec<ExternalTransitionEdge>) {
    let mut usages = vec![ResourceUsage::default(); resource_count];
    collect_usage_from_steps(&sequence.steps, &mut usages);
    let mut visible = UsageVisible::Boot;
    let mut external_edges = BTreeSet::new();
    collect_transition_usage(&sequence.steps, &mut visible, &mut usages, &mut external_edges);
    for usage in &mut usages {
        usage.transitions.sort_unstable();
        usage.transitions.dedup();
    }
    (usages, external_edges.into_iter().collect())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UsageVisible {
    Boot,
    Frame { resource: ResourceId, frame: u16 },
}

fn record_usage_play(
    visible: &mut UsageVisible,
    resource: ResourceId,
    offset: u16,
    count: u16,
    usages: &mut [ResourceUsage],
    external_edges: &mut BTreeSet<ExternalTransitionEdge>,
) {
    if let UsageVisible::Frame {
        resource: previous_resource,
        frame,
    } = *visible
    {
        if previous_resource == resource {
            if frame != offset {
                if let Some(usage) = usages.get_mut(resource as usize) {
                    usage.transitions.push(PlaybackTransition {
                        from_frame: frame,
                        target_offset: offset,
                    });
                }
            }
        } else {
            external_edges.insert(ExternalTransitionEdge {
                source: previous_resource,
                source_frame: frame,
                target: resource,
                target_offset: offset,
            });
        }
    }
    *visible = UsageVisible::Frame {
        resource,
        frame: offset.saturating_add(count),
    };
}

fn collect_transition_usage(
    steps: &[SequenceStep],
    visible: &mut UsageVisible,
    usages: &mut [ResourceUsage],
    external_edges: &mut BTreeSet<ExternalTransitionEdge>,
) {
    for step in steps {
        match step {
            SequenceStep::Init => *visible = UsageVisible::Boot,
            SequenceStep::PlayFrames {
                resource,
                offset,
                count,
                ..
            } => record_usage_play(visible, *resource, *offset, *count, usages, external_edges),
            SequenceStep::StreamPart { previous, frames, .. } => {
                record_usage_play(visible, *previous, 0, *frames, usages, external_edges);
                if let Some(usage) = usages.get_mut(*previous as usize) {
                    usage.transitions.push(PlaybackTransition {
                        from_frame: *frames,
                        target_offset: 0,
                    });
                }
                *visible = UsageVisible::Frame {
                    resource: *previous,
                    frame: *frames,
                };
            }
            SequenceStep::RepeatCount { count, prelude, body } => {
                if *count == 0 {
                    continue;
                }
                if prelude.is_empty() && !body.is_empty() {
                    collect_transition_usage(body, visible, usages, external_edges);
                    if *count > 1 {
                        collect_transition_usage(body, visible, usages, external_edges);
                    }
                } else {
                    collect_transition_usage(prelude, visible, usages, external_edges);
                    if *count > 1 {
                        collect_transition_usage(body, visible, usages, external_edges);
                    }
                }
            }
            SequenceStep::RepeatUntil { prelude, body, .. } => {
                if prelude.is_empty() && !body.is_empty() {
                    collect_transition_usage(body, visible, usages, external_edges);
                } else {
                    collect_transition_usage(prelude, visible, usages, external_edges);
                }
                // A post-check loop can run another pass, so its back edge must
                // be bridgeable as well.
                if !body.is_empty() {
                    collect_transition_usage(body, visible, usages, external_edges);
                }
            }
            _ => {}
        }
    }
}

fn collect_usage_from_steps(steps: &[SequenceStep], usages: &mut [ResourceUsage]) {
    for step in steps {
        match step {
            SequenceStep::PlayFrames {
                resource,
                offset,
                count,
                ..
            } => {
                if let Some(usage) = usages.get_mut(*resource as usize) {
                    usage.plays.push(PlaybackRange {
                        offset: *offset,
                        count: *count,
                    });
                }
            }
            SequenceStep::StreamPart { previous, frames, .. } => {
                if let Some(usage) = usages.get_mut(*previous as usize) {
                    usage.plays.push(PlaybackRange {
                        offset: 0,
                        count: *frames,
                    });
                }
            }
            SequenceStep::RepeatCount { prelude, body, .. } | SequenceStep::RepeatUntil { prelude, body, .. } => {
                collect_usage_from_steps(prelude, usages);
                collect_usage_from_steps(body, usages);
            }
            _ => {}
        }
    }
}

/// Replays the resolved script against the encoded resources so debug export
/// renders exactly the frames the authored sequence plays.
///
/// `RepeatUntil` has no build-time completion point; one prelude pass and one
/// back-edge pass are expanded, matching the two passes the planner analyses.
struct DebugPlayback<'a> {
    plan: &'a ResourcePlan,
    state: State,
    frames: Vec<State>,
}

impl<'a> DebugPlayback<'a> {
    fn new(plan: &'a ResourcePlan) -> Self {
        Self {
            plan,
            state: State::default(),
            frames: Vec::new(),
        }
    }

    fn expand(mut self, sequence: &Sequence) -> Result<Vec<State>, PlanError> {
        self.run_steps(&sequence.steps)?;
        Ok(self.frames)
    }

    fn run_steps(&mut self, steps: &[SequenceStep]) -> Result<(), PlanError> {
        for step in steps {
            match step {
                SequenceStep::Init => self.state = State::default(),
                SequenceStep::Load(_)
                | SequenceStep::WaitLoaded
                | SequenceStep::Recycle(_)
                | SequenceStep::WaitRefreshes(_)
                | SequenceStep::End => {}
                SequenceStep::SetPalette { background, foreground } => {
                    let foreground = Color::from(u8::from(*foreground) & 0x07);
                    self.state.apply_single_palette(*background, foreground);
                }
                SequenceStep::SetPaletteMulticolor { palette } => {
                    self.state.apply_multicolor_palette(palette.colors);
                }
                SequenceStep::PlayFrames {
                    resource,
                    offset,
                    count,
                    entry,
                } => {
                    let start = debug_playback_offset(self.plan, *resource, *offset, *entry)?;
                    self.play_records(*resource, start, *count)?;
                }
                SequenceStep::StreamPart {
                    previous,
                    frames,
                    entry,
                    rewind_entry,
                    ..
                } => {
                    let first = debug_playback_offset(self.plan, *previous, 0, *entry)?;
                    self.play_records(*previous, first, *frames)?;
                    let rewind = debug_playback_offset(self.plan, *previous, 0, *rewind_entry)?;
                    self.play_records(*previous, rewind, *frames)?;
                }
                SequenceStep::RepeatCount { count, prelude, body } => {
                    if *count == 0 {
                        continue;
                    }
                    if prelude.is_empty() && !body.is_empty() {
                        for _ in 0..*count {
                            self.run_steps(body)?;
                        }
                    } else {
                        self.run_steps(prelude)?;
                        for _ in 1..*count {
                            self.run_steps(body)?;
                        }
                    }
                }
                SequenceStep::RepeatUntil { prelude, body, .. } => {
                    if prelude.is_empty() && !body.is_empty() {
                        self.run_steps(body)?;
                        self.run_steps(body)?;
                    } else {
                        self.run_steps(prelude)?;
                        self.run_steps(body)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn play_records(&mut self, resource: ResourceId, start: u16, count: u16) -> Result<(), PlanError> {
        let mut current_resource = resource;
        let mut pointer = start;
        for _ in 0..count {
            let source = self
                .plan
                .resources
                .iter()
                .find(|item| item.id == current_resource)
                .ok_or_else(|| PlanError::InvalidResource(format!("unknown resource id {current_resource}")))?;
            let mut cursor = usize::from(pointer);
            let goto = decode_playback_record(&source.encoded_bytes, &mut cursor, &mut self.state)
                .map_err(|error| PlanError::Evaluation(format!("{}: {error}", source.name)))?;
            let record_name = source.name.clone();
            self.frames.push(self.state.clone());
            if let Some(goto) = goto {
                current_resource = goto.resource;
                pointer = goto.offset;
            } else {
                pointer = u16::try_from(cursor).map_err(|_| {
                    PlanError::InvalidResource(format!("{record_name}: playback offset exceeds 65535 bytes"))
                })?;
            }
        }
        Ok(())
    }
}

fn debug_playback_offset(
    plan: &ResourcePlan,
    resource: ResourceId,
    offset: u16,
    entry: EntryMode,
) -> Result<u16, PlanError> {
    match entry {
        EntryMode::Unresolved | EntryMode::Sequential => plan.frame_offset(resource, offset),
        EntryMode::Entry(key) => plan.entry_offset(&key),
    }
}

/// Builds `main`, `intro_sequence`, `resource_data`, the legacy `engine_data`
/// placeholder, and the engine modules installed by `add_engine()`.
fn build_application(
    plan: &ResourcePlan,
    sequence: &Sequence,
    entry_label: &str,
    debug: bool,
) -> Result<Application, IntroError> {
    let sequence_instructions = SequenceEmitter::new(plan).emit(sequence)?;

    let main = ModuleBuilder::default()
        .name("main")
        .instructions(
            InstructionBuilder::default()
                .add_basic_header()
                .label("main_entry_point")
                .jsr_addr(entry_label)
                .rts()
                .build(),
        )
        .build();

    let sequence_module = ModuleBuilder::default()
        .name("intro_sequence")
        .instructions(sequence_instructions)
        .build();

    let resource_module = ModuleBuilder::default()
        .name("resource_data")
        .instructions(
            InstructionBuilder::default()
                .label("resource_table")
                .raw(&plan.encode_resource_table())
                .build(),
        )
        .build();

    // `add_engine` installs legacy stream entry points for other applications.
    // They need a resolvable `engine_data` label even though the scripted
    // sequence never calls them.
    let legacy_stream_placeholder = ModuleBuilder::default()
        .name("legacy_stream_placeholder")
        .instructions(InstructionBuilder::default().label("engine_data").raw(&[0, 0]).build())
        .build();

    let mut builder = ApplicationBuilder::default();
    builder.name("Intro").include_vic2_defines();
    for (name, value) in plan.constants.iter() {
        builder.define_address(name, *value);
    }

    builder
        .module(main)
        .module(sequence_module)
        .module(resource_module)
        .module(legacy_stream_placeholder);
    let builder = if debug {
        builder.add_engine_with_interleave_debug(plan.config.interleave)
    } else {
        builder.add_engine_with_interleave(plan.config.interleave)
    };
    Ok(builder.build()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        builder::frame::FrameBuilder,
        charmap::encoding::CharEncoding,
        command::{
            update_chars::{UpdateChar, UpdateCharsU16Encoded},
            update_chars_1x2::{UpdateChar1x2, UpdateChars1x2Encoded},
            update_text_mode_screen::UpdateTextModeScreen,
            Command,
        },
        sequence::{BridgeStrategy, EntryKey, EntryMode, PlanError, Predecessor},
    };
    use c64::{image_container::DefaultImageContainer, image_io::read_png::try_read_png};
    use c64_assembler::generator::{DasmGenerator, Generator};
    use c64_colors::colors::SRGB;
    use cbm::disk::{file::FileOps, Disk, D64};
    use std::{
        cell::Cell,
        fs,
        io::Read,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn demo_with_frames(count: usize) -> EncodedFrames {
        let mut demo = EncodedFrames::default();
        for _ in 0..count {
            let mut frame = FrameBuilder::default();
            frame.update_text_mode_screen(UpdateTextModeScreen::filled(0x20));
            demo.frame(frame.build());
        }
        demo
    }

    fn demo_with_debug_chars() -> EncodedFrames {
        let mut demo = EncodedFrames::default();

        let mut first = FrameBuilder::default();
        first.update_charmap_u16(UpdateCharsU16Encoded {
            chars: vec![UpdateChar {
                char: 0x20,
                data: u64::MAX,
            }],
        });
        first.update_text_mode_screen(UpdateTextModeScreen::filled(0x20));
        demo.frame(first.build());

        let mut second = FrameBuilder::default();
        second.update_charmap_u16(UpdateCharsU16Encoded {
            chars: vec![UpdateChar { char: 0x21, data: 0 }],
        });
        demo.frame(second.build());

        demo
    }

    fn demo_with_single_colour_glyphs() -> EncodedFrames {
        let mut frame = FrameBuilder::default();
        frame.update_charmap_u16(UpdateCharsU16Encoded {
            chars: vec![
                UpdateChar { char: 0, data: 0 },
                UpdateChar {
                    char: 0x20,
                    data: u64::MAX,
                },
            ],
        });
        frame.update_text_mode_screen(UpdateTextModeScreen::filled(0x20));
        let mut demo = EncodedFrames::default();
        demo.frame(frame.build());
        demo
    }

    fn demo_with_multicolour_glyph() -> EncodedFrames {
        let mut frame = FrameBuilder::default();
        frame.push(Command::UpdateChars1x2Encoded(UpdateChars1x2Encoded {
            chars: vec![UpdateChar1x2 {
                char: 0x20,
                // Four double-width pixels per row: 00, 01, 10, 11.
                data: 0x1B1B_1B1B_1B1B_1B1B,
            }],
        }));
        frame.update_text_mode_screen(UpdateTextModeScreen::filled(0x20));
        let mut demo = EncodedFrames {
            char_encoding: CharEncoding::OneByTwo,
            ..Default::default()
        };
        demo.frame(frame.build());
        demo
    }

    fn temp_debug_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("c64-intro-debug-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn png_names(directory: &Path) -> Vec<String> {
        let mut names = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    fn pixel(image: &DefaultImageContainer, x: usize, y: usize) -> (u8, u8, u8) {
        let offset = (y * image.width + x) * image.components_per_pixel;
        (image.buffer[offset], image.buffer[offset + 1], image.buffer[offset + 2])
    }

    /// Every frame changes the glyph that the visible screen uses, so replaying
    /// the resource from its last frame to frame 1 has no safe bridge in either
    /// order. The glyph values must actually encode differently; the encoding is
    /// lossy, so a set of solid or alternating patterns is used.
    fn demo_with_changing_charset(count: usize) -> EncodedFrames {
        const GLYPHS: [u64; 4] = [
            0xFFFF_FFFF_FFFF_FFFF,
            0x0000_0000_0000_0000,
            0x0F0F_0F0F_0F0F_0F0F,
            0x3333_3333_3333_3333,
        ];
        let mut demo = EncodedFrames::default();
        for index in 0..count {
            let mut frame = FrameBuilder::default();
            frame.update_charmap_u16(UpdateCharsU16Encoded {
                chars: vec![
                    UpdateChar {
                        char: 0,
                        data: GLYPHS[index % GLYPHS.len()],
                    },
                    UpdateChar {
                        char: 0x20,
                        data: GLYPHS[index % GLYPHS.len()],
                    },
                ],
            });
            frame.update_text_mode_screen(UpdateTextModeScreen::filled(0x20));
            demo.frame(frame.build());
        }
        demo
    }

    fn replay_loop(
        builder: IntroBuilder,
        act1: &EncodedFrames,
        act2: &EncodedFrames,
    ) -> Result<IntroBuild, IntroError> {
        builder
            .resource_encoded("act1", act1)
            .resource_encoded("act2", act2)
            .script(|script| {
                script.load("act1");
                script.wait_loaded();
                script.load("act2");
                script.repeat_until(Condition::LoadComplete, |body| {
                    body.play("act1");
                });
                script.play("act2");
                Ok(())
            })
    }

    fn facade_build(act1: &EncodedFrames, act2: &EncodedFrames) -> IntroBuild {
        facade_build_with_debug(act1, act2, false)
    }

    fn facade_build_with_debug(act1: &EncodedFrames, act2: &EncodedFrames, debug: bool) -> IntroBuild {
        let builder = Intro::new("intro_main").drive_ready_refreshes(DEFAULT_DRIVE_READY_REFRESHES);
        let builder = if debug { builder.enable_debug() } else { builder };
        builder
            .resource_encoded("act1", act1)
            .resource_encoded("act2", act2)
            .script(|script| {
                script.load("act1");
                script.wait_loaded();

                script.load("act2");
                script.repeat_until(Condition::LoadComplete, |body| {
                    body.play("act1");
                });
                script.play("act2");
                Ok(())
            })
            .unwrap()
    }

    fn temp_disk_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("c64-intro-{tag}-{}-{nanos}.D64", std::process::id()))
    }

    #[test]
    fn each_registered_act_is_one_resource_and_one_load_range() {
        let build = facade_build(&demo_with_frames(5), &demo_with_frames(1));

        assert_eq!(build.plan.resources.len(), 2);
        assert_eq!(build.plan.ranges.len(), 2);
        assert_eq!(build.plan.resources[0].name, "act1");
        assert_eq!(build.plan.resources[1].name, "act2");
        assert_eq!(build.plan.resources[0].frame.unwrap().frame_count(), 5);
        assert_eq!(build.plan.resources[1].frame.unwrap().frame_count(), 1);
        assert_eq!(build.plan.encode_resource_table().len(), 14);
    }

    #[test]
    fn one_frame_resource_can_occupy_consecutive_slots() {
        let build = Intro::new("intro_main")
            .frames("big", 1, 1, 200, vec![0xAA; 9000])
            .script(|script| {
                script.load("big");
                script.wait_loaded();
                script.play("big");
                Ok(())
            })
            .unwrap();

        assert_eq!(build.plan.resources.len(), 1);
        assert_eq!(build.plan.resources[0].slot_count, 3);
        assert_eq!(build.plan.ranges[0].dest, 0x4000);
        assert_eq!(build.plan.ranges[0].payload_bytes, 9000);
    }

    #[test]
    fn script_spells_out_load_play_repeat_until_loaded() {
        let build = facade_build(&demo_with_frames(2), &demo_with_frames(1));
        let act1 = build.plan.id("act1");
        let act2 = build.plan.id("act2");
        let act1_play = SequenceStep::PlayFrames {
            resource: act1,
            offset: 0,
            count: 2,
            entry: EntryMode::Sequential,
        };
        let act1_replay = SequenceStep::PlayFrames {
            resource: act1,
            offset: 0,
            count: 2,
            entry: EntryMode::Entry(EntryKey {
                target: act1,
                offset: 0,
                from: Predecessor::Frame {
                    resource: act1,
                    frame: 2,
                },
            }),
        };
        let act2_play = SequenceStep::PlayFrames {
            resource: act2,
            offset: 0,
            count: 1,
            entry: EntryMode::Entry(EntryKey {
                target: act2,
                offset: 0,
                from: Predecessor::Frame {
                    resource: act1,
                    frame: 2,
                },
            }),
        };

        assert_eq!(build.sequence.steps[2], SequenceStep::Load(act1));
        assert_eq!(build.sequence.steps[3], SequenceStep::WaitLoaded);
        assert_eq!(build.sequence.steps[4], SequenceStep::Load(act2));
        assert_eq!(
            build.sequence.steps[5],
            SequenceStep::RepeatUntil {
                condition: Condition::LoadComplete,
                prelude: vec![act1_play],
                body: vec![act1_replay],
            }
        );
        assert_eq!(build.sequence.steps[6], act2_play);
        assert_eq!(
            build
                .sequence
                .steps
                .iter()
                .filter(|step| matches!(step, SequenceStep::WaitLoaded))
                .count(),
            1
        );
        assert!(!build
            .sequence
            .steps
            .iter()
            .any(|step| matches!(step, SequenceStep::StreamPart { .. } | SequenceStep::Recycle(_))));
    }

    #[test]
    fn palette_is_a_separate_top_level_script_element() {
        let build = Intro::new("intro_main")
            .resource_encoded("act1", &demo_with_frames(2))
            .resource_encoded("act2", &demo_with_frames(1))
            .script(|script| {
                script.load("act1");
                script.wait_loaded();
                script.load("act2");
                script.repeat_until(Condition::LoadComplete, |body| {
                    body.play("act1");
                });
                script.palette(Color::Black, Color::White);
                script.play("act1");
                script.play("act2");
                Ok(())
            })
            .unwrap();
        let act1 = build.plan.id("act1");
        let act2 = build.plan.id("act2");
        let steps = &build.sequence.steps;
        let palette_index = steps
            .iter()
            .position(|step| {
                matches!(
                    step,
                    SequenceStep::SetPalette {
                        background: Color::Black,
                        foreground: Color::White
                    }
                )
            })
            .expect("palette step missing");
        assert!(matches!(steps[palette_index - 1], SequenceStep::RepeatUntil { .. }));
        assert!(matches!(
            &steps[palette_index + 1],
            SequenceStep::PlayFrames { resource, .. } if *resource == act1
        ));
        assert!(matches!(
            &steps[palette_index + 2],
            SequenceStep::PlayFrames { resource, .. } if *resource == act2
        ));
        if let SequenceStep::RepeatUntil { prelude, body, .. } = &steps[palette_index - 1] {
            assert!(!prelude
                .iter()
                .chain(body.iter())
                .any(|step| matches!(step, SequenceStep::SetPalette { .. })));
        }

        let application = build_application(&build.plan, &build.sequence, "intro_main", false).unwrap();
        let source = DasmGenerator::default().generate(application).unwrap();
        assert!(source.contains("  lda #$00\n  ldx #$01\n  jsr engine__set_palette_single"));
    }

    #[test]
    fn multicolor_palette_emits_four_colors_and_validates_foreground() {
        let palette = Palette4 {
            colors: [Color::Black, Color::DarkGrey, Color::LightGrey, Color::White],
        };
        let build = Intro::new("intro_main")
            .resource_encoded("act1", &demo_with_frames(1))
            .script(|script| {
                script.load("act1");
                script.wait_loaded();
                script.palette_multicolor(palette);
                script.play("act1");
                Ok(())
            })
            .unwrap();
        assert!(build
            .sequence
            .steps
            .iter()
            .any(|step| matches!(step, SequenceStep::SetPaletteMulticolor { palette: p } if *p == palette)));

        let application = build_application(&build.plan, &build.sequence, "intro_main", false).unwrap();
        let source = DasmGenerator::default().generate(application).unwrap();
        assert!(source.contains(
            "  lda #$01\n  sta PALETTE_FOREGROUND\n  lda #$00\n  ldx #$0B\n  ldy #$0F\n  jsr engine__set_palette_multicolor"
        ));

        let grey_foreground = Palette4 {
            colors: [Color::Black, Color::DarkGrey, Color::LightGrey, Color::Grey],
        };
        let error = Intro::new::<&str>("intro_main")
            .script(|script| {
                script.palette_multicolor(grey_foreground);
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(error, IntroError::InvalidScript(_)));
    }

    #[test]
    fn facade_emits_sequence_assembly_and_resource_table() {
        let build = facade_build(&demo_with_frames(3), &demo_with_frames(1));
        let application = build_application(&build.plan, &build.sequence, "intro_main", false).unwrap();
        application.validate().unwrap();
        let source = DasmGenerator::default().generate(application.clone()).unwrap();

        assert!(source.contains("intro_main:"));
        assert!(source.contains("jsr engine__loader__start"));
        assert!(source.contains("jsr engine__loader__wait_loaded"));
        assert!(source.contains("jsr engine__resource__use"));
        assert!(source.contains("jsr engine__frame__play_n"));
        assert!(source.contains("resource_table:"));
        assert!(application.defines.iter().any(|define| define.name == "R_ACT1"));
        assert!(application
            .defines
            .iter()
            .any(|define| define.name == format!("FRAMES_ACT1")));
        assert!(source.contains("  jsr intro_main"));
        assert!(!source.contains("  jsr engine__stream__init"));
        assert!(!source.contains("  jsr engine__play_stream"));

        let table = build.plan.encode_resource_table();
        assert_eq!(table.len(), build.plan.resources.len() * 7);
        assert_eq!(table[0], 1);
        assert_eq!(table[1], 1);
    }

    #[test]
    fn loader_interleave_follows_the_planner_config() {
        let mut config = MasterPlannerConfig::default();
        config.interleave = 13;
        let build = Intro::new("intro_main")
            .planner_config(config)
            .blob("data", vec![0; 3000])
            .script(|script| {
                script.load("data");
                script.wait_loaded();
                Ok(())
            })
            .unwrap();

        assert_eq!(build.plan.ranges[0].sector_count, 12);
        let locations = build.plan.all_locations().unwrap();
        assert_eq!((locations[1].track, locations[1].sector), (1, 14));

        let application = build_application(&build.plan, &build.sequence, "intro_main", false).unwrap();
        assert_eq!(application.address_lookup.get("LOADER_INTERLEAVE"), Some(&13));
    }

    #[test]
    fn script_can_place_its_own_loop_around_frame_playback() {
        let build = Intro::new("intro_main")
            .resource_encoded("act1", &demo_with_frames(2))
            .script(|script| {
                script.load("act1");
                script.wait_loaded();
                script.play("act1");
                script.repeat_count(3, |body| {
                    body.play("act1");
                });
                Ok(())
            })
            .unwrap();
        let steps = format!("{:?}", build.sequence.steps);

        assert!(steps.contains("RepeatCount"));
        assert!(steps.contains("PlayFrames"));
        assert!(!steps.contains("StreamPart"));
    }

    #[test]
    fn loads_and_repeats_must_stay_at_the_top_level() {
        let demo = demo_with_frames(2);

        let nested_load = Intro::new("intro_main")
            .resource_encoded("act1", &demo)
            .script(|script| {
                script.repeat_count(2, |body| {
                    body.load("act1");
                });
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(nested_load, IntroError::InvalidScript(_)));

        let nested_wait = Intro::new("intro_main")
            .resource_encoded("act1", &demo)
            .script(|script| {
                script.load("act1");
                script.repeat_count(2, |body| {
                    body.wait_loaded();
                });
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(nested_wait, IntroError::InvalidScript(_)));

        let nested_repeat = Intro::new("intro_main")
            .resource_encoded("act1", &demo)
            .script(|script| {
                script.repeat_count(2, |body| {
                    body.repeat_until(Condition::LoadComplete, |inner| {
                        inner.play("act1");
                    });
                });
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(nested_repeat, IntroError::InvalidScript(_)));

        let nested_palette = Intro::new("intro_main")
            .resource_encoded("act1", &demo)
            .script(|script| {
                script.repeat_count(2, |body| {
                    body.play("act1");
                    body.palette(Color::Black, Color::White);
                });
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(nested_palette, IntroError::InvalidScript(_)));

        let nested_multicolor = Intro::new("intro_main")
            .resource_encoded("act1", &demo)
            .script(|script| {
                script.repeat_count(2, |body| {
                    body.play("act1");
                    body.palette_multicolor(Palette4 {
                        colors: [Color::Black, Color::DarkGrey, Color::LightGrey, Color::White],
                    });
                });
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(nested_multicolor, IntroError::InvalidScript(_)));
    }

    #[test]
    fn unknown_names_duplicates_and_bad_scripts_return_errors() {
        let demo = demo_with_frames(1);

        let error = Intro::new("intro_main")
            .resource_encoded("act1", &demo)
            .script(|script| {
                script.load("missing");
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(error, IntroError::InvalidScript(_)));

        let error = Intro::new("intro_main")
            .resource_encoded("act1", &demo)
            .frames("act1", 9, 1, 1, vec![1])
            .script(|_| Ok(()))
            .unwrap_err();
        assert!(matches!(error, IntroError::Plan(PlanError::DuplicateName(_))));

        let error = Intro::new::<&str>("intro_main")
            .script(|script| {
                script.wait_loaded();
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(error, IntroError::Emit(EmitError::Validation(_))));

        let error = Intro::new("intro_main")
            .blob("music", vec![0; 16])
            .script(|script| {
                script.load("music");
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(error, IntroError::Emit(EmitError::Validation(_))));

        let error = Intro::new::<&str>("intro_main")
            .script(|script| {
                for _ in 0..2000 {
                    script.wait_refreshes(1);
                }
                Ok(())
            })
            .unwrap_err();
        assert!(matches!(error, IntroError::ProgramTooLarge { .. }));
    }

    #[test]
    fn local_enum_keys_identify_resources() {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        enum ResourceKey {
            Act1,
            Music,
            Missing,
        }

        impl fmt::Display for ResourceKey {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self {
                    ResourceKey::Act1 => write!(f, "act1"),
                    ResourceKey::Music => write!(f, "music"),
                    ResourceKey::Missing => write!(f, "missing"),
                }
            }
        }

        let demo = demo_with_frames(1);
        let error = Intro::new("intro_main")
            .resource_encoded(ResourceKey::Act1, &demo)
            .blob(ResourceKey::Music, vec![0; 16])
            .script(|script| {
                script.load(ResourceKey::Act1);
                script.wait_loaded();
                script.play(ResourceKey::Act1);
                script.load(ResourceKey::Missing);
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "invalid intro script: unknown resource missing");

        let build = Intro::new("intro_main")
            .resource_encoded(ResourceKey::Act1, &demo)
            .blob(ResourceKey::Music, vec![0; 16])
            .script(|script| {
                script.load(ResourceKey::Act1);
                script.wait_loaded();
                script.play(ResourceKey::Act1);
                Ok(())
            })
            .unwrap();
        assert_eq!(build.plan.resources[0].name, "act1");
        assert_eq!(build.plan.resources[1].name, "music");
    }

    #[test]
    fn write_disk_masters_before_adding_dos_files() {
        let path = temp_disk_path("order");
        let report_path = build_report_path(&path, "intro_main");
        let _ = fs::remove_file(&report_path);
        let build = facade_build(&demo_with_frames(3), &demo_with_frames(1));
        let expected_prg = build.prg().to_vec();
        let ranges = build.plan.mastered_ranges_checked().unwrap();

        build.write_disk(&path, "development", b"FYR", "intro").unwrap();

        let disk = D64::open(&path, false).unwrap();
        let entry = disk.find_directory_entry(&Petscii::from_str("intro")).unwrap();
        let file = disk.open_file_from_entry(&entry).unwrap();
        let mut actual_prg = Vec::new();
        file.reader().unwrap().read_to_end(&mut actual_prg).unwrap();
        assert_eq!(actual_prg, expected_prg);

        let first = &ranges[0];
        let (track, sector) = first.locations[0];
        let mut location = disk.disk_format().unwrap().first_directory_location();
        location.0 = track;
        location.1 = sector;
        assert_eq!(disk.read_sector(location).unwrap(), first.sectors[0].to_vec());

        let report = fs::read_to_string(&report_path).unwrap();
        assert!(report.contains("# Build report: intro_main"));
        assert!(report.contains("packet-beta"));
        assert!(report.contains("bitsPerRow: 21"));
        assert!(report.contains("bitsPerRow: 32"));
        assert!(report.contains("index BAM"));
        assert!(report.contains("0: \"interleave\""));
        assert!(report.contains("\"Application\""));
        assert!(report.contains("\"Application free\""));
        assert!(report.contains("256-639: \"Resources\""));
        assert!(!report.contains("Frame slots"));
        assert!(report.contains("| intro | prg |"));
        assert!(!report.contains("T01/"));
        assert!(!report.contains("S00"));
        assert!(report.contains("Zero page"));
        assert!(report.contains("KERNAL ROM"));

        drop(disk);
        fs::remove_file(&path).unwrap();
        fs::remove_file(&report_path).unwrap();
    }

    #[test]
    fn disk_write_errors_are_reported_not_panics() {
        let error = Intro::new::<&str>("intro_main")
            .script(|_| Ok(()))
            .unwrap()
            .write_disk(&std::env::temp_dir(), "development", b"FY", "intro")
            .unwrap_err();
        assert!(matches!(error, IntroError::Io(_)));
    }

    #[test]
    fn builder_main_stays_short() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../builder/src/main.rs");
        let source = fs::read_to_string(path).unwrap();

        for required in [
            "Intro::new",
            ".resource(",
            "ResourceMode::BlackWhite",
            "ResourceMode::BlackWhiteBayer2x2",
            "ResourceMode::MulticolorBayer2x2",
            ".script(",
            ".load(",
            ".play(",
            ".palette(",
            ".palette_multicolor(",
            "repeat_until",
            "Condition::LoadComplete",
            ".write_disk(",
        ] {
            assert!(source.contains(required), "builder main is missing {required}");
        }
        for forbidden in [
            "MasterPlanner",
            "ResourceId",
            "SequenceStep",
            "ApplicationBuilder",
            "ProgramGenerator",
            "write_master_ranges",
            "stream_parts",
            "stream(",
            ".parts(",
            ".part(",
            ".demo(",
        ] {
            assert!(!source.contains(forbidden), "builder main still uses {forbidden}");
        }
    }

    fn temp_frame_dir(tag: &str, frames: &[&str]) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("c64-intro-frames-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        for frame in frames {
            fs::write(path.join(frame), []).unwrap();
        }
        path
    }

    #[test]
    fn resource_paths_are_validated_before_the_script_runs() {
        let ran = Cell::new(false);
        let missing = std::env::temp_dir().join("c64-intro-resource-does-not-exist");
        let _ = fs::remove_dir_all(&missing);
        let error = Intro::new("intro_main")
            .resource("act1", &missing, ResourceMode::BlackWhite)
            .script(|_| {
                ran.set(true);
                Ok(())
            })
            .unwrap_err();

        assert!(matches!(error, IntroError::RenderResource(_)));
        assert!(!ran.get());
    }

    #[test]
    fn resource_paths_supply_frame_counts_before_encoding() {
        // The frame files are empty, so encoding them would fail; the script
        // validating a play range against the path's frame count instead
        // proves the count is known before encoding runs.
        let path = temp_frame_dir("counts", &["0001.png", "0002.png"]);
        let error = Intro::new("intro_main")
            .resource("act1", &path, ResourceMode::BlackWhite)
            .script(|script| {
                script.play_range("act1", 0, 3);
                Ok(())
            })
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "invalid intro script: play range 0..3 exceeds resource frame count 2"
        );

        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn script_usage_records_play_ranges_in_order() {
        let sequence = Sequence {
            name: "usage".to_string(),
            steps: vec![
                SequenceStep::PlayFrames {
                    resource: 0,
                    offset: 0,
                    count: 2,
                    entry: EntryMode::Sequential,
                },
                SequenceStep::RepeatCount {
                    count: 3,
                    prelude: vec![SequenceStep::PlayFrames {
                        resource: 1,
                        offset: 0,
                        count: 1,
                        entry: EntryMode::Sequential,
                    }],
                    body: vec![SequenceStep::PlayFrames {
                        resource: 0,
                        offset: 1,
                        count: 1,
                        entry: EntryMode::Sequential,
                    }],
                },
            ],
        };

        let (usages, _) = collect_resource_usages(&sequence, 2);
        assert_eq!(
            usages[0].plays,
            vec![
                PlaybackRange { offset: 0, count: 2 },
                PlaybackRange { offset: 1, count: 1 },
            ]
        );
        assert_eq!(usages[1].plays, vec![PlaybackRange { offset: 0, count: 1 }]);
    }

    #[test]
    fn script_usage_records_deduplicated_same_resource_transitions() {
        let sequence = Sequence {
            name: "transitions".to_string(),
            steps: vec![
                SequenceStep::PlayFrames {
                    resource: 0,
                    offset: 0,
                    count: 2,
                    entry: EntryMode::Unresolved,
                },
                SequenceStep::RepeatCount {
                    count: 3,
                    prelude: Vec::new(),
                    body: vec![SequenceStep::PlayFrames {
                        resource: 0,
                        offset: 0,
                        count: 2,
                        entry: EntryMode::Unresolved,
                    }],
                },
                SequenceStep::StreamPart {
                    next: 1,
                    previous: 0,
                    frames: 3,
                    entry: EntryMode::Unresolved,
                    rewind_entry: EntryMode::Unresolved,
                },
            ],
        };

        let (usages, _) = collect_resource_usages(&sequence, 2);
        assert_eq!(
            usages[0].transitions,
            vec![
                PlaybackTransition {
                    from_frame: 2,
                    target_offset: 0,
                },
                PlaybackTransition {
                    from_frame: 3,
                    target_offset: 0,
                },
            ]
        );
        assert!(usages[1].transitions.is_empty());
    }

    #[test]
    fn replaying_a_charset_animation_needs_the_absolute_opt_in() {
        let act1 = demo_with_changing_charset(3);
        let act2 = demo_with_frames(1);
        let builder = Intro::new("intro_main").drive_ready_refreshes(DEFAULT_DRIVE_READY_REFRESHES);
        assert!(matches!(
            replay_loop(builder, &act1, &act2),
            Err(IntroError::Plan(PlanError::UnsafeEntry(_)))
        ));
    }

    #[test]
    fn facade_can_opt_into_absolute_entries() {
        let act1 = demo_with_changing_charset(3);
        let act2 = demo_with_frames(1);
        let build = replay_loop(
            Intro::new("intro_main")
                .drive_ready_refreshes(DEFAULT_DRIVE_READY_REFRESHES)
                .allow_absolute_entry(true),
            &act1,
            &act2,
        )
        .unwrap();

        assert!(build
            .plan
            .entries
            .iter()
            .any(|entry| entry.strategy == BridgeStrategy::Absolute));
    }

    #[test]
    fn script_usage_records_cross_resource_edges_and_encoding_order() {
        let sequence = Sequence {
            name: "cross-resource".to_string(),
            steps: vec![
                SequenceStep::PlayFrames {
                    resource: 0,
                    offset: 0,
                    count: 1,
                    entry: EntryMode::Unresolved,
                },
                SequenceStep::PlayFrames {
                    resource: 1,
                    offset: 0,
                    count: 1,
                    entry: EntryMode::Unresolved,
                },
                SequenceStep::PlayFrames {
                    resource: 0,
                    offset: 0,
                    count: 1,
                    entry: EntryMode::Unresolved,
                },
            ],
        };

        let (usages, edges) = collect_resource_usages(&sequence, 2);
        assert_eq!(
            edges,
            vec![
                ExternalTransitionEdge {
                    source: 0,
                    source_frame: 1,
                    target: 1,
                    target_offset: 0,
                },
                ExternalTransitionEdge {
                    source: 1,
                    source_frame: 1,
                    target: 0,
                    target_offset: 0,
                },
            ]
        );
        assert!(usages.iter().all(|usage| usage.transitions.is_empty()));
        assert_eq!(resource_encoding_order(2, &edges), vec![0, 1]);

        let reversed_dependency = vec![ExternalTransitionEdge {
            source: 1,
            source_frame: 2,
            target: 0,
            target_offset: 0,
        }];
        assert_eq!(resource_encoding_order(2, &reversed_dependency), vec![1, 0]);
    }

    #[test]
    fn debug_export_writes_frames_and_charset_flags_only_on_disk_write() {
        let root = temp_debug_root("frames");
        let disk_path = root.join("development.D64");
        let export_directory = root.join("debug").join("intro");

        let build = Intro::new("intro_main")
            .enable_debug()
            .debug_export(&export_directory)
            .resource_encoded("act", &demo_with_debug_chars())
            .script(|script| {
                script.load("act");
                script.wait_loaded();
                script.play("act");
                Ok(())
            })
            .unwrap();

        assert!(!export_directory.exists());
        assert_eq!(build.debug_export.as_ref().unwrap().frames.len(), 2);

        build.write_disk(&disk_path, "development", b"FYR", "intro").unwrap();

        assert_eq!(png_names(&export_directory), vec!["0000.png", "0001.png"]);

        let first = try_read_png(export_directory.join("0000.png")).unwrap();
        assert_eq!((first.width, first.height), (520, 200));
        assert_eq!(pixel(&first, 0, 0), (255, 255, 255));
        // Charset slot $20 is both new and used: yellow border.
        assert_eq!(pixel(&first, 320, 20), (255, 255, 0));

        let second = try_read_png(export_directory.join("0001.png")).unwrap();
        assert_eq!(pixel(&second, 0, 0), (255, 255, 255));
        // Slot $20 is used only (green); slot $21 is new only (red).
        assert_eq!(pixel(&second, 320, 20), (0, 255, 0));
        assert_eq!(pixel(&second, 330, 20), (255, 0, 0));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn debug_export_renders_active_single_and_multicolour_palettes() {
        let root = temp_debug_root("palettes");
        let disk_path = root.join("development.D64");
        let export_directory = root.join("debug").join("intro");
        let multicolour = Palette4 {
            colors: [Color::Black, Color::Red, Color::Green, Color::Blue],
        };

        Intro::new("intro_main")
            .allow_absolute_entry(true)
            .enable_debug()
            .debug_export(&export_directory)
            .resource_encoded("single", &demo_with_single_colour_glyphs())
            .resource_encoded("multi", &demo_with_multicolour_glyph())
            .script(|script| {
                script.load("single");
                script.wait_loaded();
                script.palette(Color::Blue, Color::Yellow);
                script.play("single");
                script.load("multi");
                script.wait_loaded();
                script.palette_multicolor(multicolour);
                script.play("multi");
                Ok(())
            })
            .unwrap()
            .write_disk(&disk_path, "development", b"FYR", "intro")
            .unwrap();

        assert_eq!(png_names(&export_directory), vec!["0000.png", "0001.png"]);
        let rgb = |color: Color| {
            let color = SRGB::from(color);
            (color.r, color.g, color.b)
        };

        let single = try_read_png(export_directory.join("0000.png")).unwrap();
        assert_eq!(pixel(&single, 0, 0), rgb(Color::Yellow));
        assert_eq!(pixel(&single, 321, 21), rgb(Color::Yellow));
        assert_eq!(pixel(&single, 321, 1), rgb(Color::Blue));
        assert_eq!(pixel(&single, 500, 100), rgb(Color::Blue));

        let multi = try_read_png(export_directory.join("0001.png")).unwrap();
        assert_eq!(pixel(&multi, 0, 0), rgb(Color::Black));
        assert_eq!(pixel(&multi, 2, 0), rgb(Color::Red));
        assert_eq!(pixel(&multi, 4, 0), rgb(Color::Green));
        assert_eq!(pixel(&multi, 6, 0), rgb(Color::Blue));
        assert_eq!(pixel(&multi, 321, 21), rgb(Color::Black));
        assert_eq!(pixel(&multi, 323, 21), rgb(Color::Red));
        assert_eq!(pixel(&multi, 325, 21), rgb(Color::Green));
        assert_eq!(pixel(&multi, 327, 21), rgb(Color::Blue));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn debug_export_runs_condition_loops_twice_and_counted_loops_by_count() {
        let root = temp_debug_root("loops");
        let disk_path = root.join("development.D64");
        let export_directory = root.join("debug").join("intro");

        Intro::new("intro_main")
            .enable_debug()
            .debug_export(&export_directory)
            .resource_encoded("act", &demo_with_frames(1))
            .script(|script| {
                script.load("act");
                script.wait_loaded();
                script.repeat_until(Condition::LoadComplete, |body| {
                    body.play("act");
                });
                script.repeat_count(3, |body| {
                    body.play("act");
                });
                Ok(())
            })
            .unwrap()
            .write_disk(&disk_path, "development", b"FYR", "intro")
            .unwrap();

        assert_eq!(
            png_names(&export_directory),
            vec!["0000.png", "0001.png", "0002.png", "0003.png", "0004.png"]
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn debug_export_follows_generated_entry_records() {
        let root = temp_debug_root("entries");
        let disk_path = root.join("development.D64");
        let export_directory = root.join("debug").join("intro");
        let act1 = demo_with_changing_charset(3);
        let act2 = demo_with_debug_chars();

        Intro::new("intro_main")
            .drive_ready_refreshes(DEFAULT_DRIVE_READY_REFRESHES)
            .allow_absolute_entry(true)
            .enable_debug()
            .debug_export(&export_directory)
            .resource_encoded("act1", &act1)
            .resource_encoded("act2", &act2)
            .script(|script| {
                script.load("act1");
                script.wait_loaded();
                script.load("act2");
                script.repeat_until(Condition::LoadComplete, |body| {
                    body.play("act1");
                });
                script.play("act2");
                Ok(())
            })
            .unwrap()
            .write_disk(&disk_path, "development", b"FYR", "intro")
            .unwrap();

        assert_eq!(
            png_names(&export_directory),
            vec!["0000.png", "0001.png", "0002.png", "0003.png", "0004.png", "0005.png", "0006.png", "0007.png"]
        );
        let last = try_read_png(export_directory.join("0007.png")).unwrap();
        // Act 2 is entered through a generated record: its first frame runs
        // through the bridge and GOTO, then its native second frame updates
        // charset slot $21.
        assert_eq!(pixel(&last, 320, 20), (0, 255, 0));
        assert_eq!(pixel(&last, 330, 20), (255, 0, 0));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn debug_export_requires_debug_to_be_enabled() {
        let root = temp_debug_root("disabled");
        let disk_path = root.join("development.D64");
        let export_directory = root.join("debug").join("intro");

        let build = Intro::new("intro_main")
            .debug_export(&export_directory)
            .resource_encoded("act", &demo_with_frames(1))
            .script(|script| {
                script.load("act");
                script.wait_loaded();
                script.play("act");
                Ok(())
            })
            .unwrap();
        assert!(build.debug_export.is_none());

        build.write_disk(&disk_path, "development", b"FYR", "intro").unwrap();
        assert!(!export_directory.exists());

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn debug_export_io_errors_are_reported_not_panics() {
        let root = temp_debug_root("error");
        let disk_path = root.join("development.D64");
        let export_path = root.join("blocked");
        fs::write(&export_path, b"not a directory").unwrap();

        let error = Intro::new("intro_main")
            .enable_debug()
            .debug_export(&export_path)
            .resource_encoded("act", &demo_with_frames(1))
            .script(|script| {
                script.load("act");
                script.wait_loaded();
                script.play("act");
                Ok(())
            })
            .unwrap()
            .write_disk(&disk_path, "development", b"FYR", "intro")
            .unwrap_err();
        assert!(matches!(error, IntroError::Io(_)));

        fs::remove_dir_all(root).unwrap();
    }
}
