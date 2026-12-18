use c64_colors::colors::Color;

use super::resources::{EntryKey, ResourceId};

/// How a playback site starts inside its resource.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EntryMode {
    /// Not analysed yet. The emitter treats this as sequential for backward
    /// compatibility with raw sequences used in tests.
    #[default]
    Unresolved,
    /// The screen already shows the target's input state.
    Sequential,
    /// The screen shows `key.from`; jump through the entry record.
    Entry(EntryKey),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Condition {
    MusicBefore(u8),
    DiskTurned,
    /// Z=1 once the current `Load` has completed. `RepeatUntil` with this
    /// condition is a post-check loop: one body pass always runs first.
    LoadComplete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SequenceStep {
    Init,
    Load(ResourceId),
    WaitLoaded,
    /// Start loading `next` while replaying `previous` until the load completes.
    StreamPart {
        next: ResourceId,
        previous: ResourceId,
        frames: u16,
        /// Entry used before the first pass.
        entry: EntryMode,
        /// Entry used when a completed pass rewinds to frame 1 of `previous`.
        rewind_entry: EntryMode,
    },
    /// Build-time slot release marker; emits no runtime instructions.
    Recycle(ResourceId),
    PlayFrames {
        resource: ResourceId,
        offset: u16,
        count: u16,
        entry: EntryMode,
    },
    WaitRefreshes(u8),
    /// Set the text-mode palette at this script point. Top-level only.
    ///
    /// `palette[0]` becomes the background and border colour;
    /// `palette[1]` becomes the character colour written to colour RAM.
    /// The last two entries are kept in the four-colour palette model but
    /// are not displayed by the text-mode renderer.
    SetPalette([Color; 4]),
    RepeatCount {
        count: u16,
        /// First pass, analysed from the state before the loop.
        prelude: Vec<SequenceStep>,
        /// Remaining `count - 1` passes, analysed from the state after one pass.
        body: Vec<SequenceStep>,
    },
    RepeatUntil {
        condition: Condition,
        /// First pass, always executed before the first check.
        prelude: Vec<SequenceStep>,
        /// Later passes, analysed from the state after one pass.
        body: Vec<SequenceStep>,
    },
    End,
}

/// Build-time AST for the intro sequence.
///
/// This is not executed by the C64. `SequenceEmitter` turns it into 6502
/// instructions that are included in the PRG.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sequence {
    pub name: String,
    pub steps: Vec<SequenceStep>,
}

impl Sequence {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            steps: Vec::new(),
        }
    }

    pub fn init(mut self) -> Self {
        self.steps.push(SequenceStep::Init);
        self
    }

    pub fn load(mut self, resource: ResourceId) -> Self {
        self.steps.push(SequenceStep::Load(resource));
        self
    }

    pub fn wait_loaded(mut self) -> Self {
        self.steps.push(SequenceStep::WaitLoaded);
        self
    }

    /// Load the next part while the previous part is replayed during the transfer.
    pub fn stream_part(mut self, next: ResourceId, previous: ResourceId, frames: u16) -> Self {
        self.steps.push(SequenceStep::StreamPart {
            next,
            previous,
            frames,
            entry: EntryMode::Unresolved,
            rewind_entry: EntryMode::Unresolved,
        });
        self
    }

    /// Release a frame slot after its resource is no longer replayed.
    pub fn recycle(mut self, resource: ResourceId) -> Self {
        self.steps.push(SequenceStep::Recycle(resource));
        self
    }

    pub fn play(mut self, resource: ResourceId, offset: u16, count: u16) -> Self {
        self.steps.push(SequenceStep::PlayFrames {
            resource,
            offset,
            count,
            entry: EntryMode::Unresolved,
        });
        self
    }

    pub fn wait_refreshes(mut self, refreshes: u8) -> Self {
        self.steps.push(SequenceStep::WaitRefreshes(refreshes));
        self
    }

    pub fn set_palette(mut self, palette: [Color; 4]) -> Self {
        self.steps.push(SequenceStep::SetPalette(palette));
        self
    }

    pub fn repeat_count<F>(mut self, count: u16, body: F) -> Self
    where
        F: FnOnce(Sequence) -> Sequence,
    {
        let body = body(Sequence::new("_repeat_body"));
        self.steps.push(SequenceStep::RepeatCount {
            count,
            prelude: Vec::new(),
            body: body.steps,
        });
        self
    }

    pub fn repeat_until<F>(mut self, condition: Condition, body: F) -> Self
    where
        F: FnOnce(Sequence) -> Sequence,
    {
        let body = body(Sequence::new("_until_body"));
        self.steps.push(SequenceStep::RepeatUntil {
            condition,
            prelude: Vec::new(),
            body: body.steps,
        });
        self
    }

    pub fn end(mut self) -> Self {
        self.steps.push(SequenceStep::End);
        self
    }
}
