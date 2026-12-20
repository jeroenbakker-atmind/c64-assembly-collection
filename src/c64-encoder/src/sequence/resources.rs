use std::collections::BTreeMap;

use crate::charmap::encoding::CharEncoding;

pub use crate::evaluator::state::FrameState;

/// Stable numeric resource identifier used by the emitted sequence.
pub type ResourceId = u8;

/// Frame-slot identifier within `$4000..$9FFF`.
pub type SlotId = u8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DiskLocation {
    pub track: u8,
    pub sector: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameRange {
    pub first: u16,
    pub last: u16,
    pub act: u32,
}

impl FrameRange {
    pub fn frame_count(&self) -> u16 {
        self.last.saturating_sub(self.first) + 1
    }
}

/// Parsed layout of a frame resource payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameLayout {
    pub frame_count: u16,
    /// Native records in frame order. `records[o]` is 0-based frame `o + 1`.
    pub records: Vec<Vec<u8>>,
    /// `frame_offsets.len() == frame_count + 1`.
    ///
    /// `frame_offsets[o]` is the byte offset of `records[o]`;
    /// `frame_offsets[frame_count]` is the native payload length.
    pub frame_offsets: Vec<u16>,
    /// `states.len() == frame_count + 1`; `states[i]` is `S[i]`.
    pub states: Vec<FrameState>,
}

/// The state a transition record expects to start from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Predecessor {
    /// The resource starts from the canonical boot state. Used for absolute
    /// entries and for the first play from boot.
    Boot,
    /// The screen shows output state `S[frame]` of `resource`.
    Frame { resource: ResourceId, frame: u16 },
}

/// Identity of one generated transition record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct EntryKey {
    /// Target resource.
    pub target: ResourceId,
    /// 0-based target offset. The rendered frame is `offset + 1`.
    pub offset: u16,
    pub from: Predecessor,
}

/// How a transition record reaches the target state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeStrategy {
    /// Bridge to the input state, then replay the native target frame.
    InputAligned,
    /// Bridge directly to the output state and skip the native target frame.
    OutputAligned,
    /// Clear and rebuild the state without relying on the predecessor.
    Absolute,
}

/// One generated entry record appended to the target resource.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryRecord {
    pub bytes: Vec<u8>,
    /// Byte offset inside the target resource payload.
    pub offset: u16,
    pub strategy: BridgeStrategy,
}

/// Registered frame source: native layout plus generated transition records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameSource {
    /// `None` for legacy/synthetic fixtures that are not decodable.
    pub layout: Option<FrameLayout>,
    /// Generated entry records keyed by target and predecessor.
    pub entries: BTreeMap<EntryKey, EntryRecord>,
}

impl Default for FrameSource {
    fn default() -> Self {
        Self {
            layout: None,
            entries: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceRegion {
    pub base: u16,
    pub max_bytes: usize,
    pub requires_bank_out: bool,
}

impl ResourceRegion {
    pub const fn new(base: u16, max_bytes: usize, requires_bank_out: bool) -> Self {
        Self {
            base,
            max_bytes,
            requires_bank_out,
        }
    }

    pub fn end_exclusive(&self) -> u32 {
        self.base as u32 + self.max_bytes as u32
    }

    pub fn contains(&self, address: u16) -> bool {
        let address = address as u32;
        address >= self.base as u32 && address < self.end_exclusive()
    }

    pub fn contains_range(&self, address: u16, len: usize) -> bool {
        let end = address as u32 + len as u32;
        address as u32 >= self.base as u32 && end <= self.end_exclusive()
    }
}

/// Build-time description of one disk resource.
///
/// `name` is a diagnostic/symbol name only; it is not stored in the PRG table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskResource {
    pub id: ResourceId,
    pub name: String,
    pub encoded_bytes: Vec<u8>,
    pub frame: Option<FrameRange>,
    pub dest: u16,
    /// First 4 KiB slot assigned to this resource; `None` before allocation.
    pub slot: Option<SlotId>,
    /// Number of consecutive slots needed by the whole resource.
    pub slot_count: u8,
    /// Parsed native layout and generated entries for frame resources.
    pub frame_source: Option<FrameSource>,
    /// Charset encoding used when generating bridge commands into this resource.
    pub char_encoding: CharEncoding,
}

impl DiskResource {
    pub fn layout(&self) -> Option<&FrameLayout> {
        self.frame_source.as_ref().and_then(|source| source.layout.as_ref())
    }
}

/// Loader metadata derived from a `DiskResource`.
///
/// This is the Rust form of one 7-byte `resource_table` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadRange {
    pub resource_id: ResourceId,
    pub name: String,
    pub start: DiskLocation,
    pub sector_count: u8,
    pub dest: u16,
    pub payload_bytes: u16,
}
