use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;

use c64::create_disk::MasteredRange;

use crate::builder::frames::EncodedFrames;
use crate::charmap::encoding::CharEncoding;
use crate::command::{goto::GotoFrame, Command};
use crate::encoder::{
    transition::{build_absolute_entry_with_encoding, build_bridge_with_encoding, native_frame_is_safe},
    Encoder,
};
use crate::evaluator::{evaluate_records, split_frame_records};

use super::model::{Sequence, SequenceStep};
use super::report::{annotate_timing, EntryReport, ResourceReport, TimingStatus};
use super::resolver::resolve_entries;
use super::resources::{
    BridgeStrategy, DiskLocation, DiskResource, EntryKey, EntryRecord, FrameLayout, FrameRange, FrameSource,
    FrameState, LoadRange, Predecessor, ResourceId, ResourceRegion, SlotId,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MasterPlannerConfig {
    pub frame_region: ResourceRegion,
    pub music_region: ResourceRegion,
    pub slot_count: u8,
    pub slot_size: u16,
    pub condition_status_base: u16,
    pub interleave: u8,
    pub usable_sector_zero: bool,
    pub throughput_bytes_per_second: u32,
    /// Fixed U1/turnaround cost added per sector in the timing report.
    pub sector_fixed_overhead_ms: u16,
    pub refreshes_per_frame: u8,
    pub safety_margin_frames: u8,
    /// Strategy selection for generated transition records.
    pub transition_strategy: TransitionStrategy,
    /// Allow the state-independent fallback when neither A nor B is safe.
    pub allow_absolute_entry: bool,
}

/// How the finalizer chooses between the two bridge strategies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransitionStrategy {
    /// Pick the smaller available strategy, preferring input-aligned on ties.
    #[default]
    Auto,
    /// Force the input-aligned strategy.
    InputAligned,
    /// Force the output-aligned strategy.
    OutputAligned,
}

impl Default for MasterPlannerConfig {
    fn default() -> Self {
        Self {
            frame_region: ResourceRegion::new(0x4000, 0x6000, false),
            music_region: ResourceRegion::new(0xA000, 0x2000, true),
            slot_count: 6,
            slot_size: 0x1000,
            condition_status_base: 0x3E00,
            interleave: crate::DEFAULT_INTERLEAVE,
            usable_sector_zero: false,
            throughput_bytes_per_second: 4096,
            sector_fixed_overhead_ms: 8,
            refreshes_per_frame: 4,
            safety_margin_frames: 2,
            transition_strategy: TransitionStrategy::Auto,
            allow_absolute_entry: false,
        }
    }
}

impl MasterPlannerConfig {
    pub fn validate(&self) -> Result<(), PlanError> {
        if self.slot_count == 0 {
            return Err(PlanError::InvalidConfig("slot_count must be non-zero"));
        }
        if self.slot_size == 0 {
            return Err(PlanError::InvalidConfig("slot_size must be non-zero"));
        }
        if self.interleave == 0 {
            return Err(PlanError::InvalidConfig("interleave must be non-zero"));
        }
        if self.throughput_bytes_per_second == 0 {
            return Err(PlanError::InvalidConfig("throughput_bytes_per_second must be non-zero"));
        }

        let frame_end = self.frame_region.end_exclusive();
        let expected_frame_end = self.frame_region.base as u32 + self.slot_count as u32 * self.slot_size as u32;
        if frame_end < expected_frame_end {
            return Err(PlanError::InvalidConfig(
                "frame_region is smaller than slot_count * slot_size",
            ));
        }
        if frame_end > 0xA000 {
            return Err(PlanError::InvalidConfig("frame_region must stay below $A000"));
        }

        let music_end = self.music_region.end_exclusive();
        if music_end > 0xC000 {
            return Err(PlanError::InvalidConfig("music_region must stay below $C000"));
        }
        if (self.music_region.base as u32) < frame_end {
            return Err(PlanError::InvalidConfig("music_region overlaps frame_region"));
        }

        for sectors in [21u16, 19, 18, 17] {
            let modulus = if self.usable_sector_zero { sectors } else { sectors - 1 } as u32;
            if modulus == 0 || gcd(self.interleave as u32, modulus) != 1 {
                return Err(PlanError::InvalidConfig(
                    "interleave is not coprime with a sector modulus",
                ));
            }
        }

        Ok(())
    }
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a
}

fn track_at(index: usize) -> Option<u8> {
    match index {
        0..=16 => Some((index + 1) as u8),
        17..=33 => Some((index + 2) as u8),
        _ => None,
    }
}

fn sectors_per_track(track: u8) -> u16 {
    match track {
        1..=17 => 21,
        18..=24 => 19,
        25..=30 => 18,
        31..=35 => 17,
        _ => 0,
    }
}

#[derive(Debug, Clone)]
struct SectorCursor {
    config: MasterPlannerConfig,
    track_index: usize,
    position_in_track: usize,
}

impl SectorCursor {
    fn new(config: MasterPlannerConfig) -> Self {
        Self {
            config,
            track_index: 0,
            position_in_track: 0,
        }
    }

    fn allocate(&mut self, count: u16) -> Result<Vec<DiskLocation>, PlanError> {
        let mut result = Vec::with_capacity(count as usize);
        for _ in 0..count {
            result.push(self.next()?);
        }
        Ok(result)
    }

    fn next(&mut self) -> Result<DiskLocation, PlanError> {
        loop {
            let track =
                track_at(self.track_index).ok_or_else(|| PlanError::InvalidConfig("disk geometry exhausted"))?;
            let total = sectors_per_track(track) as usize;
            let usable = if self.config.usable_sector_zero {
                total
            } else {
                total - 1
            };
            if self.position_in_track >= usable {
                self.track_index += 1;
                self.position_in_track = 0;
                continue;
            }

            let logical = self.position_in_track;
            let sector = if self.config.usable_sector_zero {
                logical as u8
            } else {
                (1 + ((logical * self.config.interleave as usize) % (total - 1))) as u8
            };
            self.position_in_track += 1;
            return Ok(DiskLocation { track, sector });
        }
    }
}

#[derive(Debug)]
pub enum PlanError {
    InvalidConfig(&'static str),
    InvalidResource(String),
    DuplicateName(String),
    OutOfMemory(String),
    TooManyResources,
    SectorCountOverflow(String),
    SlotExhausted(String),
    InvalidSlotLifetime(String),
    MissingFrameLayout(String),
    AmbiguousEntry(String),
    UnsafeEntry(String),
    Evaluation(String),
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlanError::InvalidConfig(message) => write!(f, "invalid planner config: {message}"),
            PlanError::InvalidResource(message) => write!(f, "invalid resource: {message}"),
            PlanError::DuplicateName(name) => write!(f, "duplicate resource name: {name}"),
            PlanError::OutOfMemory(message) => write!(f, "resource does not fit: {message}"),
            PlanError::TooManyResources => write!(f, "more than 255 resources"),
            PlanError::SectorCountOverflow(name) => {
                write!(f, "resource {name} needs more than 255 sectors")
            }
            PlanError::SlotExhausted(name) => {
                write!(f, "no free frame slot remains for resource {name}")
            }
            PlanError::InvalidSlotLifetime(message) => {
                write!(f, "invalid frame slot lifetime: {message}")
            }
            PlanError::MissingFrameLayout(message) => {
                write!(f, "frame layout is unavailable: {message}")
            }
            PlanError::AmbiguousEntry(message) => {
                write!(f, "ambiguous playback entry: {message}")
            }
            PlanError::UnsafeEntry(message) => {
                write!(f, "no safe transition for {message}")
            }
            PlanError::Evaluation(message) => {
                write!(f, "evaluation failed: {message}")
            }
        }
    }
}
impl std::error::Error for PlanError {}

/// Immutable assembler constants emitted alongside the sequence.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GeneratedConstants {
    values: BTreeMap<String, u16>,
}

impl GeneratedConstants {
    pub fn get(&self, name: &str) -> Option<u16> {
        self.values.get(name).copied()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &u16)> {
        self.values.iter()
    }

    pub fn emit_defines(&self) -> String {
        let mut out = String::new();
        for (name, value) in &self.values {
            out.push_str(&format!("{name} = ${value:04X}\n"));
        }
        out
    }
}

/// Build-time planner that turns encoded resources into a deterministic master plan.
#[derive(Debug, Clone)]
pub struct MasterPlanner {
    pub config: MasterPlannerConfig,
    resources: Vec<DiskResource>,
    constants: BTreeMap<String, u16>,
    frame_resource_index: usize,
    blob_offset: usize,
    finalized: bool,
}

impl MasterPlanner {
    pub fn new(config: MasterPlannerConfig) -> Result<Self, PlanError> {
        config.validate()?;
        let mut constants = BTreeMap::new();
        constants.insert("FRAME_SLOT_COUNT".to_string(), config.slot_count as u16);
        constants.insert("FRAME_SLOT_SIZE".to_string(), config.slot_size);
        constants.insert("MUSIC_BASE".to_string(), config.music_region.base);
        constants.insert("CONDITION_STATUS_BASE".to_string(), config.condition_status_base);
        constants.insert(
            "BANK_OUT_REQUIRED".to_string(),
            u16::from(config.music_region.requires_bank_out),
        );
        constants.insert("REFRESHES_PER_FRAME".to_string(), config.refreshes_per_frame as u16);
        constants.insert("ACT_GAP_REFRESHES".to_string(), 0);
        Ok(Self {
            config,
            resources: Vec::new(),
            constants,
            frame_resource_index: 0,
            blob_offset: 0,
            finalized: false,
        })
    }

    pub fn with_defaults() -> Result<Self, PlanError> {
        Self::new(MasterPlannerConfig::default())
    }

    pub fn set_constant(&mut self, name: impl Into<String>, value: u16) {
        self.constants.insert(name.into(), value);
    }

    pub fn add_frame_resource(
        &mut self,
        name: impl Into<String>,
        act: u32,
        first_frame: u16,
        last_frame: u16,
        encoded_bytes: Vec<u8>,
    ) -> Result<ResourceId, PlanError> {
        self.add_frame_resource_with_encoding(
            name,
            act,
            first_frame,
            last_frame,
            encoded_bytes,
            CharEncoding::TwoByTwo,
        )
    }

    /// Add a frame resource together with the charset encoding its native
    /// records and generated bridges use.
    pub fn add_frame_resource_with_encoding(
        &mut self,
        name: impl Into<String>,
        act: u32,
        first_frame: u16,
        last_frame: u16,
        encoded_bytes: Vec<u8>,
        char_encoding: CharEncoding,
    ) -> Result<ResourceId, PlanError> {
        let name = name.into();
        self.check_name(&name)?;
        if last_frame < first_frame {
            return Err(PlanError::InvalidResource(format!("{name}: last_frame < first_frame")));
        }
        if encoded_bytes.is_empty() {
            return Err(PlanError::InvalidResource(format!(
                "{name}: empty resources are not supported"
            )));
        }

        let required_slots =
            (encoded_bytes.len() + self.config.slot_size as usize - 1) / self.config.slot_size as usize;
        if required_slots > self.config.slot_count as usize {
            return Err(PlanError::OutOfMemory(format!(
                "{name}: {} bytes needs {required_slots} of {} frame slots",
                encoded_bytes.len(),
                self.config.slot_count
            )));
        }

        // A provisional placement keeps reports readable before sequence
        // lifetimes are known. `allocate_slots` is authoritative.
        let slot = (self.frame_resource_index % self.config.slot_count as usize) as SlotId;
        let dest = if slot as usize + required_slots <= self.config.slot_count as usize {
            self.config.frame_region.base + slot as u16 * self.config.slot_size
        } else {
            self.config.frame_region.base
        };
        if !self.config.frame_region.contains_range(dest, encoded_bytes.len()) {
            return Err(PlanError::OutOfMemory(format!(
                "{name}: destination ${dest:04X} outside frame region"
            )));
        }

        let frame = FrameRange {
            first: first_frame,
            last: last_frame,
            act,
        };
        let frame_source = build_frame_source(&name, frame.frame_count(), &encoded_bytes, self.config.slot_size)?;
        let resource = DiskResource {
            id: self.next_id()?,
            name,
            encoded_bytes,
            frame: Some(frame),
            dest,
            slot: Some(slot),
            slot_count: required_slots as u8,
            frame_source: Some(frame_source),
            char_encoding,
        };
        let id = resource.id;
        self.resources.push(resource);
        self.frame_resource_index += required_slots;
        Ok(id)
    }

    pub fn add_blob(&mut self, name: impl Into<String>, encoded_bytes: Vec<u8>) -> Result<ResourceId, PlanError> {
        let name = name.into();
        self.check_name(&name)?;
        if encoded_bytes.is_empty() {
            return Err(PlanError::InvalidResource(format!(
                "{name}: empty resources are not supported"
            )));
        }
        if self.blob_offset + encoded_bytes.len() > self.config.music_region.max_bytes {
            return Err(PlanError::OutOfMemory(format!(
                "{name}: blob region needs {} bytes, region has {}",
                self.blob_offset + encoded_bytes.len(),
                self.config.music_region.max_bytes
            )));
        }

        let dest = self.config.music_region.base + self.blob_offset as u16;
        let resource = DiskResource {
            id: self.next_id()?,
            name,
            encoded_bytes,
            frame: None,
            dest,
            slot: None,
            slot_count: 0,
            frame_source: None,
            char_encoding: CharEncoding::TwoByTwo,
        };
        let id = resource.id;
        self.resources.push(resource);
        self.blob_offset += self.resources.last().unwrap().encoded_bytes.len();
        Ok(id)
    }

    /// Add one encoded frame sequence as a single frame resource. The whole
    /// sequence is one load range; it may occupy several consecutive frame slots.
    pub fn add_encoded_frames(
        &mut self,
        act: u32,
        name: &str,
        frames: &EncodedFrames,
    ) -> Result<ResourceId, PlanError> {
        if frames.frames.is_empty() {
            return Err(PlanError::InvalidResource(format!("{name}: no frames")));
        }
        if frames.frames.len() > u16::MAX as usize {
            return Err(PlanError::InvalidResource(format!(
                "{name}: more than {} frames",
                u16::MAX
            )));
        }

        let mut encoded_bytes = Vec::new();
        for (index, frame) in frames.frames.iter().enumerate() {
            let frame_number = index + 1;
            let bytes = frame.frame_record_bytes();
            if bytes.len() > self.config.slot_size as usize {
                return Err(PlanError::OutOfMemory(format!(
                    "{name} frame {frame_number} is {} bytes, slot is {}",
                    bytes.len(),
                    self.config.slot_size
                )));
            }
            encoded_bytes.extend_from_slice(&bytes);
        }

        self.add_frame_resource_with_encoding(
            name,
            act,
            1,
            frames.frames.len() as u16,
            encoded_bytes,
            frames.char_encoding,
        )
    }

    pub fn id(&self, name: &str) -> Result<ResourceId, PlanError> {
        self.resources
            .iter()
            .find(|resource| resource.name == name)
            .map(|resource| resource.id)
            .ok_or_else(|| PlanError::InvalidResource(format!("unknown resource {name}")))
    }

    pub fn frames(&self, name: &str) -> Result<u16, PlanError> {
        self.resources
            .iter()
            .find(|resource| resource.name == name)
            .and_then(|resource| resource.frame.as_ref())
            .map(|frame| frame.frame_count())
            .ok_or_else(|| PlanError::InvalidResource(format!("no frame range for {name}")))
    }

    /// Frame range metadata for a resource id, before a plan is built.
    pub fn frame_range_by_id(&self, id: ResourceId) -> Option<FrameRange> {
        self.resources
            .iter()
            .find(|resource| resource.id == id)
            .and_then(|resource| resource.frame)
    }

    /// Borrow a registered resource by id.
    pub fn resource(&self, id: ResourceId) -> Option<&DiskResource> {
        self.resources.iter().find(|resource| resource.id == id)
    }

    pub fn build(&self) -> Result<ResourcePlan, PlanError> {
        self.config.validate()?;
        let mut cursor = SectorCursor::new(self.config);
        let mut ranges = Vec::with_capacity(self.resources.len());
        let mut sector_image = Vec::new();
        let mut constants = self.constants.clone();
        let mut reports = Vec::with_capacity(self.resources.len());

        for resource in &self.resources {
            let payload_bytes = resource.encoded_bytes.len();
            let sector_count = (payload_bytes + 255) / 256;
            if sector_count > u8::MAX as usize {
                return Err(PlanError::SectorCountOverflow(resource.name.clone()));
            }
            let locations = cursor.allocate(sector_count as u16)?;
            let start = locations[0];

            let mut padded = resource.encoded_bytes.clone();
            padded.resize(sector_count * 256, 0);
            for sector in padded.chunks_exact(256) {
                let mut block = [0u8; 256];
                block.copy_from_slice(sector);
                sector_image.push(block);
            }

            let symbol = symbol_name(&resource.name);
            constants.insert(format!("R_{symbol}"), resource.id as u16);
            constants.insert(format!("DEST_{symbol}"), resource.dest);
            constants.insert(format!("SECTORS_{symbol}"), sector_count as u16);
            constants.insert(format!("PAYLOAD_{symbol}"), payload_bytes as u16);
            if let Some(frame) = resource.frame.as_ref() {
                constants.insert(format!("FRAMES_{symbol}"), frame.frame_count());
            }

            let payload_ms = (sector_count as f32 * 256.0 * 1000.0) / self.config.throughput_bytes_per_second as f32;
            let need_ms = payload_ms + sector_count as f32 * self.config.sector_fixed_overhead_ms as f32;
            reports.push(ResourceReport {
                resource_id: resource.id,
                name: resource.name.clone(),
                act: resource.frame.map(|frame| frame.act),
                frame_count: resource.frame.map(|frame| frame.frame_count()),
                bytes: payload_bytes,
                sectors: sector_count as u8,
                start,
                dest: resource.dest,
                lead_frames: None,
                need_ms,
                margin_ms: None,
                status: TimingStatus::Boot,
            });
            ranges.push(LoadRange {
                resource_id: resource.id,
                name: resource.name.clone(),
                start,
                sector_count: sector_count as u8,
                dest: resource.dest,
                payload_bytes: payload_bytes as u16,
            });
        }

        Ok(ResourcePlan {
            resources: self.resources.clone(),
            ranges,
            sector_image,
            constants: GeneratedConstants { values: constants },
            reports,
            entries: self.collect_entry_reports(),
            config: self.config,
        })
    }

    fn collect_entry_reports(&self) -> Vec<EntryReport> {
        let mut entries = Vec::new();
        for resource in &self.resources {
            let Some(source) = resource.frame_source.as_ref() else {
                continue;
            };
            for (key, entry) in &source.entries {
                let from_name = match key.from {
                    Predecessor::Boot => None,
                    Predecessor::Frame { resource: id, .. } => self
                        .resources
                        .iter()
                        .find(|item| item.id == id)
                        .map(|item| item.name.clone()),
                };
                entries.push(EntryReport {
                    target: key.target,
                    target_name: resource.name.clone(),
                    target_offset: key.offset,
                    from: key.from,
                    from_name,
                    strategy: entry.strategy,
                    bytes: entry.bytes.len() as u16,
                    offset: entry.offset,
                });
            }
        }
        entries
    }

    /// Resolve the sequence and generate every transition record.
    ///
    /// This must run after the script has been lowered to a `Sequence` and
    /// before [`Self::build`]. It mutates the sequence so the emitter and slot
    /// allocator see resolved entry modes and peeled loop bodies.
    pub fn finalize_resources(&mut self, sequence: &mut Sequence) -> Result<(), PlanError> {
        if self.finalized {
            return Err(PlanError::InvalidResource(
                "finalize_resources called twice".to_string(),
            ));
        }

        let edges = resolve_entries(sequence, &self.resources)?;
        let mut generated = Vec::with_capacity(edges.len());

        for key in edges {
            let record = self.build_entry(&key)?;
            generated.push((key, record));
        }

        for (key, record) in generated {
            let resource = self
                .resources
                .iter_mut()
                .find(|resource| resource.id == key.target)
                .ok_or_else(|| PlanError::InvalidResource(format!("unknown resource id {}", key.target)))?;
            let offset = u16::try_from(resource.encoded_bytes.len())
                .map_err(|_| PlanError::InvalidResource(format!("{}: payload exceeds 65535 bytes", resource.name)))?;
            let source = resource
                .frame_source
                .as_mut()
                .ok_or_else(|| PlanError::MissingFrameLayout(format!("{} has no frame source", resource.name)))?;
            source.entries.insert(
                key,
                EntryRecord {
                    bytes: record.bytes.clone(),
                    offset,
                    strategy: record.strategy,
                },
            );
            resource.encoded_bytes.extend_from_slice(&record.bytes);
        }

        for resource in &mut self.resources {
            if resource.frame.is_none() {
                continue;
            }
            let slot_size = self.config.slot_size as usize;
            let required = (resource.encoded_bytes.len() + slot_size - 1) / slot_size;
            if required > self.config.slot_count as usize {
                return Err(PlanError::OutOfMemory(format!(
                    "{}: {} bytes needs {required} of {} frame slots after transition records",
                    resource.name,
                    resource.encoded_bytes.len(),
                    self.config.slot_count
                )));
            }
            resource.slot_count = required as u8;
        }

        self.finalized = true;
        Ok(())
    }

    /// Build one transition record for an edge. Returns the encoded record and
    /// the chosen strategy.
    fn build_entry(&self, key: &EntryKey) -> Result<GeneratedEntry, PlanError> {
        let target = find_resource(&self.resources, key.target)?;
        let layout = target.layout().ok_or_else(|| {
            PlanError::MissingFrameLayout(format!(
                "{} is played at frame offset {} from a non-sequential state but has no native layout",
                target.name, key.offset
            ))
        })?;
        let index = key.offset as usize;
        if index >= layout.records.len() {
            return Err(PlanError::InvalidResource(format!(
                "{} has no frame at offset {}",
                target.name, key.offset
            )));
        }
        let target_input = &layout.states[index];
        let target_output = &layout.states[index + 1];
        let next_offset = layout.frame_offsets[index + 1];

        let predecessor = match key.from {
            Predecessor::Boot => None,
            Predecessor::Frame { resource, frame } => {
                let source = find_resource(&self.resources, resource)?;
                let source_layout = source.layout().ok_or_else(|| {
                    PlanError::MissingFrameLayout(format!(
                        "{} precedes {} but has no native layout",
                        source.name, target.name
                    ))
                })?;
                let state = source_layout.states.get(frame as usize).ok_or_else(|| {
                    PlanError::InvalidResource(format!("{} has no state for frame {}", source.name, frame))
                })?;
                Some(state)
            }
        };

        let input_record = if let Some(from) = predecessor {
            native_frame_is_safe(target_input, target_output)
                .then(|| build_bridge_with_encoding(from, target_input, target.char_encoding))
                .flatten()
                .map(|bridge| {
                    encode_entry_record(&bridge.commands, Some(&layout.records[index]), key.target, next_offset)
                })
        } else {
            None
        };

        let output_record = if let Some(from) = predecessor {
            build_bridge_with_encoding(from, target_output, target.char_encoding)
                .map(|bridge| encode_entry_record(&bridge.commands, None, key.target, next_offset))
        } else {
            None
        };

        let chosen = match self.config.transition_strategy {
            TransitionStrategy::InputAligned => input_record
                .map(|bytes| GeneratedEntry {
                    bytes,
                    strategy: BridgeStrategy::InputAligned,
                })
                .ok_or_else(|| unsafe_entry(key, "input-aligned"))?,
            TransitionStrategy::OutputAligned => output_record
                .map(|bytes| GeneratedEntry {
                    bytes,
                    strategy: BridgeStrategy::OutputAligned,
                })
                .ok_or_else(|| unsafe_entry(key, "output-aligned"))?,
            TransitionStrategy::Auto => match (input_record, output_record) {
                (Some(input), Some(output)) => {
                    if input.len() <= output.len() {
                        GeneratedEntry {
                            bytes: input,
                            strategy: BridgeStrategy::InputAligned,
                        }
                    } else {
                        GeneratedEntry {
                            bytes: output,
                            strategy: BridgeStrategy::OutputAligned,
                        }
                    }
                }
                (Some(input), None) => GeneratedEntry {
                    bytes: input,
                    strategy: BridgeStrategy::InputAligned,
                },
                (None, Some(output)) => GeneratedEntry {
                    bytes: output,
                    strategy: BridgeStrategy::OutputAligned,
                },
                (None, None) => {
                    if !self.config.allow_absolute_entry {
                        return Err(unsafe_entry(key, "either strategy"));
                    }
                    let bridge = build_absolute_entry_with_encoding(target_output, target.char_encoding);
                    GeneratedEntry {
                        bytes: encode_entry_record(&bridge, None, key.target, next_offset),
                        strategy: BridgeStrategy::Absolute,
                    }
                }
            },
        };

        if chosen.bytes.len() > self.config.slot_size as usize {
            return Err(PlanError::OutOfMemory(format!(
                "transition {} -> {}@{} is {} bytes, slot is {}",
                describe_predecessor(key.from),
                target.name,
                key.offset,
                chosen.bytes.len(),
                self.config.slot_size
            )));
        }
        Ok(chosen)
    }

    fn next_id(&self) -> Result<ResourceId, PlanError> {
        if self.resources.len() >= u8::MAX as usize {
            Err(PlanError::TooManyResources)
        } else {
            Ok(self.resources.len() as ResourceId)
        }
    }

    fn check_name(&self, name: &str) -> Result<(), PlanError> {
        if name.is_empty() {
            return Err(PlanError::InvalidResource("name must not be empty".to_string()));
        }
        if self.resources.iter().any(|resource| resource.name == name) {
            return Err(PlanError::DuplicateName(name.to_string()));
        }
        Ok(())
    }
}

struct GeneratedEntry {
    bytes: Vec<u8>,
    strategy: BridgeStrategy,
}

/// Assemble one transition record: `u16 command_count`, bridge commands,
/// optionally the native frame's command bytes, then the final `GOTO`.
fn encode_entry_record(
    bridge: &[Command],
    native_record: Option<&[u8]>,
    target: ResourceId,
    next_offset: u16,
) -> Vec<u8> {
    let native_command_count = native_record
        .map(|record| u16::from_le_bytes([record[0], record[1]]))
        .unwrap_or(0);
    let command_count = bridge.len() as u16 + native_command_count + 1;

    let mut bytes = Vec::new();
    bytes.extend_from_slice(&command_count.to_le_bytes());
    for command in bridge {
        let size = command.byte_size();
        let start = bytes.len();
        bytes.resize(start + size, 0);
        command.encode(&mut bytes[start..]);
    }
    if let Some(record) = native_record {
        bytes.extend_from_slice(&record[2..]);
    }

    let goto = Command::Goto(GotoFrame {
        resource: target,
        offset: next_offset,
    });
    let size = goto.byte_size();
    let start = bytes.len();
    bytes.resize(start + size, 0);
    goto.encode(&mut bytes[start..]);
    bytes
}

fn unsafe_entry(key: &EntryKey, wanted: &str) -> PlanError {
    PlanError::UnsafeEntry(format!(
        "{} -> target {} at offset {} has no safe {wanted} bridge",
        describe_predecessor(key.from),
        key.target,
        key.offset
    ))
}

fn describe_predecessor(predecessor: Predecessor) -> String {
    match predecessor {
        Predecessor::Boot => "boot".to_string(),
        Predecessor::Frame { resource, frame } => format!("resource {resource} frame {frame}"),
    }
}

/// Parse a registered payload into a native frame layout when possible.
/// A payload that does not walk as exactly `frame_count` well-formed records is
/// kept opaque. Opaque resources can only be played at offset 0 and cannot
/// participate in a transition.
fn build_frame_source(
    name: &str,
    frame_count: u16,
    encoded_bytes: &[u8],
    slot_size: u16,
) -> Result<FrameSource, PlanError> {
    let records = match split_frame_records(encoded_bytes, frame_count) {
        Ok(records) => records,
        Err(_) => return Ok(FrameSource::default()),
    };

    let mut frame_offsets = Vec::with_capacity(records.len() + 1);
    let mut cursor = 0usize;
    for (index, record) in records.iter().enumerate() {
        if record.len() > slot_size as usize {
            return Err(PlanError::OutOfMemory(format!(
                "{name} frame {} is {} bytes, slot is {}",
                index + 1,
                record.len(),
                slot_size
            )));
        }
        let offset = u16::try_from(cursor)
            .map_err(|_| PlanError::InvalidResource(format!("{name}: payload exceeds 65535 bytes")))?;
        frame_offsets.push(offset);
        cursor += record.len();
    }
    let end = u16::try_from(cursor)
        .map_err(|_| PlanError::InvalidResource(format!("{name}: payload exceeds 65535 bytes")))?;
    frame_offsets.push(end);

    let states = evaluate_records(&records)
        .map_err(|error| PlanError::Evaluation(format!("{name}: {error}")))?
        .iter()
        .map(FrameState::from_state)
        .collect();

    Ok(FrameSource {
        layout: Some(FrameLayout {
            frame_count,
            records,
            frame_offsets,
            states,
        }),
        entries: BTreeMap::new(),
    })
}

pub fn symbol_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct ResourcePlan {
    pub resources: Vec<DiskResource>,
    pub ranges: Vec<LoadRange>,
    pub sector_image: Vec<[u8; 256]>,
    pub constants: GeneratedConstants,
    pub reports: Vec<ResourceReport>,
    pub entries: Vec<EntryReport>,
    pub config: MasterPlannerConfig,
}

impl ResourcePlan {
    pub fn id(&self, name: &str) -> ResourceId {
        self.resources
            .iter()
            .find(|resource| resource.name == name)
            .unwrap_or_else(|| panic!("unknown resource {name}"))
            .id
    }

    pub fn frames(&self, name: &str) -> u16 {
        self.resources
            .iter()
            .find(|resource| resource.name == name)
            .and_then(|resource| resource.frame.as_ref())
            .unwrap_or_else(|| panic!("no frame range for resource {name}"))
            .frame_count()
    }

    /// Byte offset of native 0-based frame `offset` of `resource`.
    ///
    /// Opaque resources expose only offset 0, which is the start of their
    /// payload. Offset `frame_count` is the end sentinel and resolves to the
    /// native payload length.
    pub fn frame_offset(&self, resource: ResourceId, offset: u16) -> Result<u16, PlanError> {
        let resource = self
            .resources
            .iter()
            .find(|item| item.id == resource)
            .ok_or_else(|| PlanError::InvalidResource(format!("unknown resource id {resource}")))?;
        match resource.layout() {
            Some(layout) => {
                if offset as usize > layout.frame_count as usize {
                    return Err(PlanError::InvalidResource(format!(
                        "{} has no frame offset {offset}",
                        resource.name
                    )));
                }
                layout.frame_offsets.get(offset as usize).copied().ok_or_else(|| {
                    PlanError::InvalidResource(format!("{} frame offsets are incomplete", resource.name))
                })
            }
            None if offset == 0 => Ok(0),
            None => Err(PlanError::MissingFrameLayout(format!(
                "{} is opaque and cannot be played at frame offset {offset}",
                resource.name
            ))),
        }
    }

    /// Byte offset of the generated entry record for `key`.
    pub fn entry_offset(&self, key: &EntryKey) -> Result<u16, PlanError> {
        self.resources
            .iter()
            .find(|resource| resource.id == key.target)
            .and_then(|resource| resource.frame_source.as_ref())
            .and_then(|source| source.entries.get(key))
            .map(|entry| entry.offset)
            .ok_or_else(|| {
                PlanError::InvalidResource(format!(
                    "entry record for target {} offset {} was not generated",
                    key.target, key.offset
                ))
            })
    }

    /// Strategy chosen for reporting and diagnostics.
    pub fn entry_strategy(&self, key: &EntryKey) -> Option<BridgeStrategy> {
        self.resources
            .iter()
            .find(|resource| resource.id == key.target)
            .and_then(|resource| resource.frame_source.as_ref())
            .and_then(|source| source.entries.get(key))
            .map(|entry| entry.strategy)
    }

    pub fn value(&self, name: &str) -> u16 {
        self.constants
            .get(name)
            .unwrap_or_else(|| panic!("unknown constant {name}"))
    }

    pub fn encode_resource_table(&self) -> Vec<u8> {
        let mut result = Vec::with_capacity(self.ranges.len() * 7);
        for range in &self.ranges {
            result.push(range.start.track);
            result.push(range.start.sector);
            result.push(range.sector_count);
            result.push(range.dest as u8);
            result.push((range.dest >> 8) as u8);
            result.push(range.payload_bytes as u8);
            result.push((range.payload_bytes >> 8) as u8);
        }
        result
    }

    /// Fallible form of [`Self::mastered_ranges`] for callers that must not panic.
    pub fn mastered_ranges_checked(&self) -> Result<Vec<MasteredRange>, PlanError> {
        let locations = self.all_locations()?;
        let mut result = Vec::with_capacity(self.ranges.len());
        let mut offset = 0usize;
        for range in &self.ranges {
            let count = range.sector_count as usize;
            result.push(MasteredRange {
                locations: locations[offset..offset + count]
                    .iter()
                    .map(|location| (location.track, location.sector))
                    .collect(),
                sectors: self.sector_image[offset..offset + count].to_vec(),
            });
            offset += count;
        }
        Ok(result)
    }

    /// Convenience wrapper for callers that already know the plan is valid.
    pub fn mastered_ranges(&self) -> Vec<MasteredRange> {
        self.mastered_ranges_checked()
            .expect("a built plan always has a valid sector cursor")
    }

    /// Replays the planner's sector cursor so mastering, tests, and diagnostics
    /// see the exact chain implied by every `LoadRange`.
    pub fn all_locations(&self) -> Result<Vec<DiskLocation>, PlanError> {
        self.config.validate()?;
        let mut cursor = SectorCursor::new(self.config);
        cursor.allocate(self.sector_image.len() as u16)
    }

    pub fn annotate_timing(&mut self, sequence: &Sequence) {
        annotate_timing(
            &mut self.reports,
            sequence,
            self.config.refreshes_per_frame,
            self.config.safety_margin_frames,
        );
    }

    /// FNV-1a over names, placement, and payloads; used to detect plan drift.
    pub fn plan_hash(&self) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for resource in &self.resources {
            mix(&mut hash, resource.name.as_bytes());
            mix_u16(&mut hash, resource.dest);
            mix(&mut hash, &[resource.slot.unwrap_or(u8::MAX), resource.slot_count]);
            if let Some(frame) = resource.frame.as_ref() {
                mix_u16(&mut hash, frame.first);
                mix_u16(&mut hash, frame.last);
                mix_u16(&mut hash, frame.act as u16);
            }
            mix_u16(&mut hash, resource.encoded_bytes.len() as u16);
            mix(&mut hash, &resource.encoded_bytes);
        }
        for range in &self.ranges {
            mix(
                &mut hash,
                &[
                    range.start.track,
                    range.start.sector,
                    range.sector_count,
                    range.payload_bytes as u8,
                    (range.payload_bytes >> 8) as u8,
                ],
            );
        }
        hash
    }

    /// Assign consecutive frame slots from explicit sequence lifetimes.
    ///
    /// A frame resource owns all of its slots from its `Load`/`StreamPart`
    /// until its `Recycle`. Slots are reused only after the explicit release,
    /// so the allocator cannot mistake "most recently played" for "still
    /// live". This is an internal layout detail: one logical resource has one
    /// load range even when it needs several slots.
    pub fn allocate_slots(&mut self, sequence: &Sequence) -> Result<(), PlanError> {
        let mut free: BTreeSet<SlotId> = (0..self.config.slot_count).collect();
        let mut live = BTreeMap::new();
        let mut assigned = BTreeMap::new();
        let mut retired = HashSet::new();
        allocate_slots_in_steps(
            &self.resources,
            &sequence.steps,
            &mut free,
            &mut live,
            &mut assigned,
            &mut retired,
            false,
        )?;

        let base = self.config.frame_region.base;
        let slot_size = self.config.slot_size;
        for resource in &mut self.resources {
            if resource.frame.is_none() {
                continue;
            }
            let slots = assigned.get(&resource.id).ok_or_else(|| {
                PlanError::InvalidSlotLifetime(format!("frame resource {} is never loaded", resource.name))
            })?;
            resource.slot = Some(slots[0]);
            resource.dest = base + slots[0] as u16 * slot_size;
        }

        let destinations: BTreeMap<ResourceId, u16> = self
            .resources
            .iter()
            .map(|resource| (resource.id, resource.dest))
            .collect();
        for range in &mut self.ranges {
            if let Some(dest) = destinations.get(&range.resource_id) {
                range.dest = *dest;
            }
        }
        for report in &mut self.reports {
            if let Some(dest) = destinations.get(&report.resource_id) {
                report.dest = *dest;
            }
        }
        for resource in &self.resources {
            if resource.frame.is_some() {
                let key = format!("DEST_{}", symbol_name(&resource.name));
                self.constants.values.insert(key, resource.dest);
            }
        }
        Ok(())
    }
}

fn mix(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= *byte as u64;
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

fn mix_u16(hash: &mut u64, value: u16) {
    mix(hash, &[value as u8, (value >> 8) as u8]);
}

fn allocate_slots_in_steps(
    resources: &[DiskResource],
    steps: &[SequenceStep],
    free: &mut BTreeSet<SlotId>,
    live: &mut BTreeMap<ResourceId, Vec<SlotId>>,
    assigned: &mut BTreeMap<ResourceId, Vec<SlotId>>,
    retired: &mut HashSet<ResourceId>,
    in_loop: bool,
) -> Result<(), PlanError> {
    for step in steps {
        match step {
            SequenceStep::Load(resource) | SequenceStep::StreamPart { next: resource, .. } => {
                if in_loop {
                    return Err(PlanError::InvalidSlotLifetime(
                        "loads must not be created inside a loop body".to_string(),
                    ));
                }
                allocate_resource_slots(resources, *resource, free, live, assigned, retired)?;
                if let SequenceStep::StreamPart { previous, .. } = step {
                    if !live.contains_key(previous) {
                        return Err(PlanError::InvalidSlotLifetime(format!(
                            "resource {previous} is replayed before it is loaded"
                        )));
                    }
                }
            }
            SequenceStep::Recycle(resource) => {
                if in_loop {
                    return Err(PlanError::InvalidSlotLifetime(
                        "recycles must not be hidden inside a loop body".to_string(),
                    ));
                }
                let resource = find_resource(resources, *resource)?;
                if resource.frame.is_none() {
                    return Err(PlanError::InvalidSlotLifetime(format!(
                        "resource {} is not a frame slot",
                        resource.name
                    )));
                }
                if retired.contains(&resource.id) {
                    return Err(PlanError::InvalidSlotLifetime(format!(
                        "resource {} is recycled twice",
                        resource.name
                    )));
                }
                let slots = live.remove(&resource.id).ok_or_else(|| {
                    PlanError::InvalidSlotLifetime(format!("resource {} is recycled while not live", resource.name))
                })?;
                for slot in slots {
                    free.insert(slot);
                }
                retired.insert(resource.id);
            }
            SequenceStep::PlayFrames { resource, .. } => {
                if !live.contains_key(resource) {
                    return Err(PlanError::InvalidSlotLifetime(format!(
                        "resource {resource} is played before load or after recycle"
                    )));
                }
            }
            SequenceStep::RepeatCount { prelude, body, .. } | SequenceStep::RepeatUntil { prelude, body, .. } => {
                allocate_slots_in_steps(resources, prelude, free, live, assigned, retired, true)?;
                allocate_slots_in_steps(resources, body, free, live, assigned, retired, true)?;
            }
            SequenceStep::Init
            | SequenceStep::WaitLoaded
            | SequenceStep::WaitRefreshes(_)
            | SequenceStep::SetPalette { .. }
            | SequenceStep::SetPaletteMulticolor { .. }
            | SequenceStep::End => {}
        }
    }
    Ok(())
}

fn allocate_resource_slots(
    resources: &[DiskResource],
    id: ResourceId,
    free: &mut BTreeSet<SlotId>,
    live: &mut BTreeMap<ResourceId, Vec<SlotId>>,
    assigned: &mut BTreeMap<ResourceId, Vec<SlotId>>,
    retired: &mut HashSet<ResourceId>,
) -> Result<(), PlanError> {
    let resource = find_resource(resources, id)?;
    if resource.frame.is_none() {
        return Ok(());
    }
    if live.contains_key(&id) {
        return Err(PlanError::InvalidSlotLifetime(format!(
            "resource {} is loaded twice without recycle",
            resource.name
        )));
    }
    if retired.contains(&id) {
        return Err(PlanError::InvalidSlotLifetime(format!(
            "resource {} is loaded after recycle",
            resource.name
        )));
    }
    let count = resource.slot_count as usize;
    if count == 0 {
        return Err(PlanError::InvalidSlotLifetime(format!(
            "frame resource {} needs at least one slot",
            resource.name
        )));
    }
    let slots = find_consecutive_slots(free, count).ok_or_else(|| PlanError::SlotExhausted(resource.name.clone()))?;
    for slot in &slots {
        free.remove(slot);
    }
    live.insert(id, slots.clone());
    assigned.insert(id, slots);
    Ok(())
}

fn find_consecutive_slots(free: &BTreeSet<SlotId>, count: usize) -> Option<Vec<SlotId>> {
    let slots: Vec<SlotId> = free.iter().copied().collect();
    slots
        .windows(count)
        .find(|window| window[count - 1] as usize - window[0] as usize + 1 == count)
        .map(|window| window.to_vec())
}

fn find_resource(resources: &[DiskResource], id: ResourceId) -> Result<&DiskResource, PlanError> {
    resources
        .iter()
        .find(|resource| resource.id == id)
        .ok_or_else(|| PlanError::InvalidResource(format!("unknown resource id {id}")))
}
