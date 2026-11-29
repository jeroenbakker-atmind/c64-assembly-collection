//! High-level façade for building a scripted intro.
//!
//! Authors provide encoded acts, optional raw resources, and a short script.
//! The façade owns planner defaults, slot allocation, emission, application
//! assembly, validation, timing reports, and disk mastering order.

use std::{collections::BTreeMap, error, fmt, io, path::Path};

use c64::create_disk::{initialize_disk, write_master_ranges, PackageDisk};
use c64_assembler::{
    builder::{ApplicationBuilder, InstructionBuilder, ModuleBuilder},
    generator::{Generator, ProgramGenerator},
    validator::{Error as AssemblerError, Validator},
    Application,
};
use cbm::{
    disk::{directory::FileType, Id},
    Petscii,
};

use crate::{
    builder::demo::DemoBuilder,
    command::modules::EngineBuilder,
    sequence::{
        EmitError, MasterPlanner, MasterPlannerConfig, PlanError, ResourceId, ResourcePlan, ResourceReport, Sequence,
        SequenceEmitter, SequenceStep,
    },
};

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
    UnknownResource(String),
    MissingPart(String),
    InvalidScript(String),
    ProgramTooLarge { end: u16, limit: u16 },
}

impl fmt::Display for IntroError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IntroError::Plan(error) => write!(f, "{error}"),
            IntroError::Emit(error) => write!(f, "{error}"),
            IntroError::Assembler(error) => write!(f, "assembler error: {error:?}"),
            IntroError::Io(error) => write!(f, "disk error: {error}"),
            IntroError::UnknownResource(name) => write!(f, "unknown resource {name}"),
            IntroError::MissingPart(name) => write!(f, "no frame part or group named {name}"),
            IntroError::InvalidScript(message) => write!(f, "invalid intro script: {message}"),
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

mod private {
    pub trait Sealed {}
}

/// Opaque resource handles accepted by [`IntroScript::load`].
pub trait Handle: private::Sealed {
    #[doc(hidden)]
    fn resource_id(&self) -> ResourceId;
}

/// A frame resource plus its hidden frame count and numeric resource id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Part {
    id: ResourceId,
    frames: u16,
}

impl Part {
    pub fn frames(&self) -> u16 {
        self.frames
    }
}

impl private::Sealed for Part {}

impl Handle for Part {
    fn resource_id(&self) -> ResourceId {
        self.id
    }
}

/// A non-frame resource such as music or a lookup table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blob {
    id: ResourceId,
}

impl private::Sealed for Blob {}

impl Handle for Blob {
    fn resource_id(&self) -> ResourceId {
        self.id
    }
}

/// Name-to-handle lookups available inside an intro script.
#[derive(Debug, Clone, Default)]
pub struct IntroResources {
    parts_by_name: BTreeMap<String, Part>,
    part_groups: BTreeMap<String, Vec<Part>>,
    blobs_by_name: BTreeMap<String, Blob>,
}

impl IntroResources {
    /// Look up one explicitly named frame part.
    pub fn part(&self, name: &str) -> Result<Part, IntroError> {
        if let Some(part) = self.parts_by_name.get(name) {
            return Ok(*part);
        }
        if let Some(parts) = self.part_groups.get(name) {
            if let [part] = parts.as_slice() {
                return Ok(*part);
            }
            return Err(IntroError::UnknownResource(format!(
                "{name} is a group of {} parts; use parts()",
                parts.len()
            )));
        }
        Err(IntroError::UnknownResource(name.to_string()))
    }

    /// Look up one explicitly named blob.
    pub fn blob(&self, name: &str) -> Result<Blob, IntroError> {
        self.blobs_by_name
            .get(name)
            .copied()
            .ok_or_else(|| IntroError::UnknownResource(name.to_string()))
    }

    /// Expand demo names, in registration order, into their frame parts.
    pub fn parts(&self, demo_names: &[&str]) -> Result<Vec<Part>, IntroError> {
        let mut parts = Vec::new();
        for name in demo_names {
            if let Some(part) = self.parts_by_name.get(*name) {
                parts.push(*part);
            } else if let Some(group) = self.part_groups.get(*name) {
                parts.extend_from_slice(group);
            } else {
                return Err(IntroError::MissingPart((*name).to_string()));
            }
        }
        Ok(parts)
    }
}

/// Build-time script AST. It lowers to `SequenceStep` and then to ordinary
/// 6502 assembly; there is no runtime script interpreter.
#[derive(Debug, Clone)]
pub struct IntroScript {
    sequence: Sequence,
    error: Option<String>,
}

impl IntroScript {
    fn raw(name: impl Into<String>) -> Self {
        Self {
            sequence: Sequence::new(name),
            error: None,
        }
    }

    fn fail(mut self, message: impl Into<String>) -> Self {
        if self.error.is_none() {
            self.error = Some(message.into());
        }
        self
    }

    fn propagate_body_error(&mut self, body: &IntroScript) {
        if self.error.is_none() {
            self.error = body.error.clone();
        }
    }

    pub fn wait_refreshes(mut self, refreshes: u8) -> Self {
        if refreshes == 0 {
            return self.fail("WaitRefreshes count must be non-zero");
        }
        self.sequence = self.sequence.wait_refreshes(refreshes);
        self
    }

    pub fn load<H: Handle>(mut self, resource: H) -> Self {
        self.sequence = self.sequence.load(resource.resource_id());
        self
    }

    pub fn wait_loaded(mut self) -> Self {
        self.sequence = self.sequence.wait_loaded();
        self
    }

    /// Play the whole part.
    pub fn play(self, part: Part) -> Self {
        self.play_range(part, 0, part.frames)
    }

    pub fn play_range(mut self, part: Part, offset: u16, count: u16) -> Self {
        if count == 0 {
            return self.fail("play count must be non-zero");
        }
        if offset.checked_add(count).is_none_or(|end| end > part.frames) {
            return self.fail(format!(
                "play range {}..{} exceeds part frame count {}",
                offset,
                offset.saturating_add(count),
                part.frames
            ));
        }
        self.sequence = self.sequence.play(part.id, offset, count);
        self
    }

    /// Load the first part, then stream each remaining part while replaying the
    /// previous one, recycling the previous slot automatically.
    pub fn stream_parts(self, parts: &[Part]) -> Self {
        let Some((first, rest)) = parts.split_first() else {
            return self.fail("stream_parts requires at least one part");
        };
        let mut previous = *first;
        let mut script = self.load(previous).wait_loaded();
        for &next in rest {
            script = script.stream(next, previous);
            previous = next;
        }
        script.play(previous)
    }

    /// Lower-level interleave. The previous part's slot is released after the
    /// new load completes.
    pub fn stream(mut self, next: Part, previous: Part) -> Self {
        if next.id == previous.id {
            return self.fail("cannot stream a part into itself");
        }
        self.sequence = self
            .sequence
            .stream_part(next.id, previous.id, previous.frames)
            .recycle(previous.id);
        self
    }

    pub fn repeat_count<F>(mut self, count: u16, body: F) -> Self
    where
        F: FnOnce(IntroScript) -> IntroScript,
    {
        let body = body(IntroScript::raw("_repeat_body"));
        self.propagate_body_error(&body);
        self.sequence.steps.push(SequenceStep::RepeatCount {
            count,
            body: body.sequence.steps,
        });
        self
    }

    pub fn repeat_until<F>(mut self, condition: Condition, body: F) -> Self
    where
        F: FnOnce(IntroScript) -> IntroScript,
    {
        let body = body(IntroScript::raw("_until_body"));
        self.propagate_body_error(&body);
        self.sequence.steps.push(SequenceStep::RepeatUntil {
            condition,
            body: body.sequence.steps,
        });
        self
    }
}

#[derive(Debug, Clone)]
struct ExplicitFrame {
    name: String,
    act: u32,
    first: u16,
    last: u16,
    bytes: Vec<u8>,
}

/// Entry point for a short, author-facing intro file.
#[derive(Debug, Clone)]
pub struct IntroBuilder {
    entry_label: String,
    drive_ready_refreshes: u8,
    demos: Vec<(String, DemoBuilder)>,
    frames: Vec<ExplicitFrame>,
    blobs: Vec<(String, Vec<u8>)>,
    planner_config: Option<MasterPlannerConfig>,
    extra_prgs: Vec<(String, Vec<u8>)>,
}

impl IntroBuilder {
    pub fn drive_ready_refreshes(mut self, refreshes: u8) -> Self {
        self.drive_ready_refreshes = refreshes;
        self
    }

    /// Register one demo. Acts are numbered by registration order.
    pub fn demo(mut self, name: impl Into<String>, demo: &DemoBuilder) -> Self {
        self.demos.push((name.into(), demo.clone()));
        self
    }

    pub fn frames(mut self, name: impl Into<String>, act: u32, first: u16, last: u16, bytes: Vec<u8>) -> Self {
        self.frames.push(ExplicitFrame {
            name: name.into(),
            act,
            first,
            last,
            bytes,
        });
        self
    }

    pub fn blob(mut self, name: impl Into<String>, bytes: Vec<u8>) -> Self {
        self.blobs.push((name.into(), bytes));
        self
    }

    /// Advanced escape hatch. Defaults reproduce the long-standing memory map.
    pub fn planner_config(mut self, config: MasterPlannerConfig) -> Self {
        self.planner_config = Some(config);
        self
    }

    pub fn extra_prg(mut self, name: impl Into<String>, bytes: Vec<u8>) -> Self {
        self.extra_prgs.push((name.into(), bytes));
        self
    }

    pub fn script<F>(self, script: F) -> Result<IntroBuild, IntroError>
    where
        F: FnOnce(&IntroResources, IntroScript) -> Result<IntroScript, IntroError>,
    {
        let Self {
            entry_label,
            drive_ready_refreshes,
            demos,
            frames,
            blobs,
            planner_config,
            extra_prgs,
        } = self;

        let mut planner = match planner_config {
            Some(config) => MasterPlanner::new(config)?,
            None => MasterPlanner::with_defaults()?,
        };

        let mut demo_ids = Vec::new();
        for (act, (name, demo)) in demos.iter().enumerate() {
            let ids = planner.add_demo_resources(act as u32 + 1, name, demo)?;
            demo_ids.push((name.clone(), ids));
        }

        let mut explicit_frame_ids = Vec::new();
        for frame in frames {
            let id = planner.add_frame_resource(frame.name.clone(), frame.act, frame.first, frame.last, frame.bytes)?;
            explicit_frame_ids.push((frame.name, id));
        }

        let mut blob_ids = Vec::new();
        for (name, bytes) in blobs {
            let id = planner.add_blob(name.clone(), bytes)?;
            blob_ids.push((name, id));
        }

        let mut plan = planner.build()?;
        let resources = build_resources(&plan, demo_ids, explicit_frame_ids, blob_ids)?;

        let mut base_sequence = Sequence::new(entry_label).init();
        if drive_ready_refreshes > 0 {
            base_sequence = base_sequence.wait_refreshes(drive_ready_refreshes);
        }
        let scripted = script(
            &resources,
            IntroScript {
                sequence: base_sequence,
                error: None,
            },
        )?;
        if let Some(message) = scripted.error {
            return Err(IntroError::InvalidScript(message));
        }

        let sequence = scripted.sequence.end();
        plan.allocate_slots(&sequence)?;
        plan.annotate_timing(&sequence);

        let application = build_application(&plan, &sequence)?;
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
            prg,
            plan,
            sequence,
            extra_prgs,
        })
    }
}

impl Intro {
    pub fn new(entry_label: impl Into<String>) -> IntroBuilder {
        IntroBuilder {
            entry_label: entry_label.into(),
            drive_ready_refreshes: DEFAULT_DRIVE_READY_REFRESHES,
            demos: Vec::new(),
            frames: Vec::new(),
            blobs: Vec::new(),
            planner_config: None,
            extra_prgs: Vec::new(),
        }
    }
}

pub struct Intro;

/// Completed build. All composition details are private; use the accessors.
#[derive(Debug, Clone)]
pub struct IntroBuild {
    prg: Vec<u8>,
    plan: ResourcePlan,
    sequence: Sequence,
    extra_prgs: Vec<(String, Vec<u8>)>,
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
    /// explicitly registered extra PRGs as ordinary DOS files.
    pub fn write_disk(self, path: &Path, disk_name: &str, disk_id: &[u8], prg_name: &str) -> Result<(), IntroError> {
        let mut disk = initialize_disk(path, Petscii::from_str(disk_name), Id::from_bytes(disk_id))?;
        write_master_ranges(&mut disk, &self.plan.mastered_ranges_checked()?)?;
        disk.add_bytes(&self.prg, Petscii::from_str(prg_name), FileType::PRG)?;
        for (name, bytes) in &self.extra_prgs {
            disk.add_bytes(bytes, Petscii::from_str(name), FileType::PRG)?;
        }
        Ok(())
    }
}

fn build_resources(
    plan: &ResourcePlan,
    demo_ids: Vec<(String, Vec<ResourceId>)>,
    explicit_frame_ids: Vec<(String, ResourceId)>,
    blob_ids: Vec<(String, ResourceId)>,
) -> Result<IntroResources, IntroError> {
    let mut resources = IntroResources::default();

    for (demo_name, ids) in demo_ids {
        let parts = ids
            .iter()
            .map(|id| part_from_plan(plan, *id))
            .collect::<Result<Vec<_>, _>>()?;
        for (index, part) in parts.iter().enumerate() {
            resources.parts_by_name.insert(format!("{demo_name}_p{index}"), *part);
        }
        resources.part_groups.insert(demo_name, parts);
    }

    for (name, id) in explicit_frame_ids {
        resources.parts_by_name.insert(name, part_from_plan(plan, id)?);
    }

    for (name, id) in blob_ids {
        resources.blobs_by_name.insert(name, Blob { id });
    }

    Ok(resources)
}

fn part_from_plan(plan: &ResourcePlan, id: ResourceId) -> Result<Part, IntroError> {
    let resource = plan
        .resources
        .iter()
        .find(|resource| resource.id == id)
        .ok_or_else(|| IntroError::InvalidScript(format!("resource {id} is missing from the plan")))?;
    let frame = resource
        .frame
        .as_ref()
        .ok_or_else(|| IntroError::InvalidScript(format!("resource {} is not a frame resource", resource.name)))?;
    Ok(Part {
        id,
        frames: frame.frame_count(),
    })
}

/// Builds the same four-module application as the former builder-private code.
fn build_application(plan: &ResourcePlan, sequence: &Sequence) -> Result<Application, IntroError> {
    let sequence_instructions = SequenceEmitter::new(plan).emit(sequence)?;

    let main = ModuleBuilder::default()
        .name("main")
        .instructions(
            InstructionBuilder::default()
                .add_basic_header()
                .label("main_entry_point")
                .jsr_addr(&sequence.name)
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

    Ok(builder
        .module(main)
        .module(sequence_module)
        .module(resource_module)
        .module(legacy_stream_placeholder)
        .add_engine()
        .build()?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        builder::frame::FrameBuilder, command::update_text_mode_screen::UpdateTextModeScreen, sequence::SequenceEmitter,
    };
    use c64_assembler::generator::{DasmGenerator, Generator};
    use cbm::disk::{file::FileOps, Disk, D64};
    use std::{
        fs,
        io::Read,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn demo_with_frames(count: usize) -> DemoBuilder {
        let mut demo = DemoBuilder::default();
        for _ in 0..count {
            let mut frame = FrameBuilder::default();
            frame.update_text_mode_screen(UpdateTextModeScreen::filled(0x20));
            demo.frame(frame.build());
        }
        demo
    }

    fn legacy_parts(plan: &ResourcePlan, prefix: &str) -> Vec<Part> {
        plan.resources
            .iter()
            .filter(|resource| resource.name.starts_with(prefix))
            .filter_map(|resource| {
                resource.frame.as_ref().map(|frame| Part {
                    id: resource.id,
                    frames: frame.frame_count(),
                })
            })
            .collect()
    }

    fn legacy_application(plan: &ResourcePlan, sequence: &Sequence) -> Application {
        let sequence_instructions = SequenceEmitter::new(plan).emit(sequence).unwrap();
        let main = ModuleBuilder::default()
            .name("main")
            .instructions(
                InstructionBuilder::default()
                    .add_basic_header()
                    .label("main_entry_point")
                    .jsr_addr("intro_main")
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
            .module(legacy_stream_placeholder)
            .add_engine()
            .build()
            .unwrap()
    }

    fn legacy_build(act1: &DemoBuilder, act2: &DemoBuilder) -> (Vec<u8>, u64) {
        let mut planner = MasterPlanner::with_defaults().unwrap();
        planner.add_demo_resources(1, "act1", act1).unwrap();
        planner.add_demo_resources(2, "act2", act2).unwrap();
        let mut plan = planner.build().unwrap();

        let mut parts = legacy_parts(&plan, "act1_p");
        parts.extend(legacy_parts(&plan, "act2_p"));
        let (first, rest) = parts.split_first().expect("legacy build needs parts");
        let mut sequence = Sequence::new("intro_main")
            .init()
            .wait_refreshes(DEFAULT_DRIVE_READY_REFRESHES)
            .load(first.id)
            .wait_loaded();
        let mut previous = *first;
        for next in rest {
            sequence = sequence
                .stream_part(next.id, previous.id, previous.frames)
                .recycle(previous.id);
            previous = *next;
        }
        sequence = sequence.play(previous.id, 0, previous.frames).end();

        plan.allocate_slots(&sequence).unwrap();
        plan.annotate_timing(&sequence);
        let application = legacy_application(&plan, &sequence);
        application.validate().unwrap();
        let prg = ProgramGenerator::default().generate(application).unwrap();
        (prg, plan.plan_hash())
    }

    fn facade_build(act1: &DemoBuilder, act2: &DemoBuilder) -> IntroBuild {
        Intro::new("intro_main")
            .drive_ready_refreshes(DEFAULT_DRIVE_READY_REFRESHES)
            .demo("act1", act1)
            .demo("act2", act2)
            .script(|resources, script| {
                let parts = resources.parts(&["act1", "act2"])?;
                Ok(script.stream_parts(&parts))
            })
            .unwrap()
    }

    fn temp_disk_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("c64-intro-{tag}-{}-{nanos}.D64", std::process::id()))
    }

    #[test]
    fn facade_matches_the_legacy_pipeline_byte_for_byte() {
        let act1 = demo_with_frames(5);
        let act2 = demo_with_frames(1);
        let (legacy_prg, legacy_hash) = legacy_build(&act1, &act2);
        let mut build = facade_build(&act1, &act2);

        assert_eq!(build.prg(), legacy_prg.as_slice());
        assert_eq!(build.plan_hash(), legacy_hash);

        let report = build.report_markdown();
        assert!(report.contains("act1_p0"));
        assert!(report.contains("boot"));
        assert!(report.contains("| resource |"));
    }

    #[test]
    fn facade_emits_sequence_assembly_and_resource_table() {
        let build = facade_build(&demo_with_frames(3), &demo_with_frames(1));
        let application = build_application(&build.plan, &build.sequence).unwrap();
        application.validate().unwrap();
        let source = DasmGenerator::default().generate(application.clone()).unwrap();

        assert!(source.contains("intro_main:"));
        assert!(source.contains("jsr engine__loader__start"));
        assert!(source.contains("jsr engine__loader__wait_loaded"));
        assert!(source.contains("jsr engine__resource__use"));
        assert!(source.contains("jsr engine__frame__play_n"));
        assert!(source.contains("resource_table:"));
        assert!(application.defines.iter().any(|define| define.name == "R_ACT1_P0"));
        assert!(application
            .defines
            .iter()
            .any(|define| define.name == format!("FRAMES_ACT1_P0")));
        assert!(source.contains("  jsr intro_main"));
        assert!(!source.contains("  jsr engine__stream__init"));
        assert!(!source.contains("  jsr engine__play_stream"));

        let table = build.plan.encode_resource_table();
        assert_eq!(table.len(), build.plan.resources.len() * 7);
        assert_eq!(table[0], 1);
        assert_eq!(table[1], 1);
    }

    #[test]
    fn stream_parts_owns_the_load_replay_recycle_and_play_interleave() {
        let build = facade_build(&demo_with_frames(1), &demo_with_frames(1));
        let steps = format!("{:?}", build.sequence.steps);
        let p0 = build.plan.id("act1_p0");
        let p1 = build.plan.id("act2_p0");

        assert!(steps.contains(&format!("StreamPart {{ next: {p1}, previous: {p0}, frames: 1 }}")));
        assert!(steps.contains(&format!("Recycle({p0})")));
        assert!(steps.contains(&format!("PlayFrames {{ resource: {p1}, offset: 0, count: 1 }}")));
        assert!(!steps.contains("RepeatUntil { condition: LoadComplete"));
    }

    #[test]
    fn unknown_names_duplicates_and_bad_scripts_return_errors() {
        let demo = demo_with_frames(1);

        let error = Intro::new("intro_main")
            .demo("act1", &demo)
            .script(|resources, script| {
                resources.part("missing")?;
                Ok(script)
            })
            .unwrap_err();
        assert!(matches!(error, IntroError::UnknownResource(_)));

        let error = Intro::new("intro_main")
            .demo("act1", &demo)
            .script(|resources, script| {
                resources.parts(&["missing"])?;
                Ok(script)
            })
            .unwrap_err();
        assert!(matches!(error, IntroError::MissingPart(_)));

        let error = Intro::new("intro_main")
            .demo("act1", &demo)
            .frames("act1_p0", 9, 1, 1, vec![1])
            .script(|_, script| Ok(script))
            .unwrap_err();
        assert!(matches!(error, IntroError::Plan(PlanError::DuplicateName(_))));

        let error = Intro::new("intro_main")
            .script(|_, script| Ok(script.wait_loaded()))
            .unwrap_err();
        assert!(matches!(error, IntroError::Emit(EmitError::Validation(_))));

        let error = Intro::new("intro_main")
            .blob("music", vec![0; 16])
            .script(|resources, script| {
                let music = resources.blob("music")?;
                Ok(script.load(music))
            })
            .unwrap_err();
        assert!(matches!(error, IntroError::Emit(EmitError::Validation(_))));

        let error = Intro::new("intro_main")
            .script(|_, script| {
                let mut script = script;
                for _ in 0..2000 {
                    script = script.wait_refreshes(1);
                }
                Ok(script)
            })
            .unwrap_err();
        assert!(matches!(error, IntroError::ProgramTooLarge { .. }));
    }

    #[test]
    fn write_disk_masters_before_adding_dos_files() {
        let path = temp_disk_path("order");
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

        drop(disk);
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn disk_write_errors_are_reported_not_panics() {
        let error = Intro::new("intro_main")
            .script(|_, script| Ok(script))
            .unwrap()
            .write_disk(&std::env::temp_dir(), "development", b"FY", "intro")
            .unwrap_err();
        assert!(matches!(error, IntroError::Io(_)));
    }

    #[test]
    fn builder_main_stays_short() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../builder/src/main.rs");
        let source = fs::read_to_string(path).unwrap();

        for required in ["Intro::new", ".demo(", ".script(", ".write_disk("] {
            assert!(source.contains(required), "builder main is missing {required}");
        }
        for forbidden in [
            "MasterPlanner",
            "ResourceId",
            "SequenceStep",
            "ApplicationBuilder",
            "ProgramGenerator",
            "write_master_ranges",
        ] {
            assert!(!source.contains(forbidden), "builder main still uses {forbidden}");
        }
    }
}
