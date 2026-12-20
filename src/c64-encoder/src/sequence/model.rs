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
    /// Set the single-colour text palette at this script point. Top-level only.
    ///
    /// `background` becomes the background and border colour; `foreground`
    /// fills colour RAM. VIC-II multicolour mode is cleared.
    SetPalette {
        background: Color,
        foreground: Color,
    },
    /// Set the four-colour multicolour palette and enable multicolour mode.
    ///
    /// `background`, `color1`, and `color2` become `$D021`..`$D023`;
    /// `foreground` fills colour RAM with bit 3 set and must be in 0..=7.
    /// Top-level only.
    SetPaletteMulticolor {
        background: Color,
        color1: Color,
        color2: Color,
        foreground: Color,
    },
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

    pub fn palette(mut self, background: Color, foreground: Color) -> Self {
        self.steps.push(SequenceStep::SetPalette { background, foreground });
        self
    }

    pub fn palette_multicolor(mut self, background: Color, color1: Color, color2: Color, foreground: Color) -> Self {
        self.steps.push(SequenceStep::SetPaletteMulticolor {
            background,
            color1,
            color2,
            foreground,
        });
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
