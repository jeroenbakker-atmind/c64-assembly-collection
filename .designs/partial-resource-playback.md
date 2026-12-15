# Partial resource playback with `GOTO` — Design

**Status:** ready for implementation
**Scope:** scripted intro playback in `c64-encoder`
**Audience:** the engineer implementing this feature

This document is written to be implemented top to bottom. It states the runtime
model, the on-disk format, the build pipeline, the resolver, the exact data
structures and signatures, and a milestone order. Where a choice was made it is
written as a rule.

---

## 1. Goal

Play a sub-range of a frame resource starting from a frame that is **not
necessarily the one currently on screen**, without a visual corruption and
without an extra refresh at the seam.

The motivating script is:

```rust
// `a` is a 100-frame frame resource. `b` is loaded while `a` loops.
script.load(b);

script.play_range(a, 0, 10);       // frames  1.. 10, screen is S10
script.play_range(a, 10, 65);      // frames 11.. 75, screen is S75

script.repeat_until(Condition::LoadComplete, |body| {
    body.play_range(a, 10, 65);    // rewind to frame 11, 65 frames per pass
});                                // loop exits with screen S75

script.play_range(a, 75, 25);      // frames 76..100, sequential 75 -> 76
```

`play_range(resource, offset, count)` keeps its current meaning:

- `offset` is a **0-based frame offset**; the first played frame is frame
  `offset + 1`.
- `count` is a number of frames.
- `play(resource)` is `play_range(resource, 0, resource.frames())`.

So `play_range(a, 0, 10)` plays frames 1..10, `play_range(a, 10, 65)` plays
frames 11..75 and `play_range(a, 75, 25)` plays frames 76..100.

The broken edge is the loop back edge:

```
frame 75  ->  frame 11
```

Frame 11 is encoded as a delta from `S10`. When the screen shows `S75`, replaying
frame 11 on top of it blends `S75` with the `S10 -> S11` delta. The same problem
exists for any range jump (`10 -> 76`), any cross-resource entry, and every
`StreamPart` rewind.

### 1.1 Decisions

1. The predecessor ("from") frame is **always statically known from the
   script**. There is no runtime arbitrary seek and no runtime lookup of a
   predecessor.
2. Two partial-update strategies are supported and the planner picks the
   smaller one:
   - **A. Input-aligned** — bridge to the target's *input* state `S[o]`, then
     replay the native target record.
   - **B. Output-aligned** — bridge directly to the target's *output* state
     `S[o+1]`, skipping the native target record.
   - Default to A on a tie.
3. Each **emitted playback site** must have exactly one statically known
   predecessor. Loop peeling establishes this for loops. If a future construct
   can enter one emitted site from two different states, the build fails with an
   actionable error. We do not add conditional transition selection, a runtime
   dispatcher, or an explicit `play_from` override.
4. The on-disk layout is finalized **after** the script is known, because
   transition records add payload bytes and therefore sectors/slots.

### 1.2 Non-goals

- Runtime seeking to an arbitrary frame chosen at run time.
- General `if`/`else` script control flow (the current AST has only counted and
  condition loops).
- New compression commands. Bridges reuse the existing command set.
- Changing how frames are authored. A bridge is generated only at build time.

---

## 2. Current behaviour and why jumps break

A frame resource is a concatenation of variable-length frame records. Record
`i` (1-based) is the delta from the previous visual state to the next:

```
S0 --frame 1--> S1 --frame 2--> S2 --> ... --frame n--> Sn
```

- `S0` is the state the resource starts from (canonically the boot state).
- `S[i]` is the visible state after frame `i`.
- Frame `i` has **input state** `S[i-1]` and **output state** `S[i]`.

Each record is:

```
u16 command_count
command[0]
command[1]
...
command[command_count-1]
```

`PlayFrames` is currently emitted as:

```asm
lda #resource
ldx #<offset
ldy #>offset
jsr engine__resource__use       ; CURRENT_PTR = dest + offset
lda #<count
ldx #>count
jsr engine__frame__play_n       ; decode `count` records back to back
```

`engine__frame__play_n` assumes every record's output state is the next
record's input state. Starting at frame `i` is only correct if the screen
already shows `S[i-1]`.

There is a second, latent bug: the emitted `offset` is a **byte** offset
(`engine__resource__use` adds it to the resource destination), but
`IntroScript::play_range` validates and documents it as a **frame offset**.
Records are variable length, so the two only agree for offset zero. This design
replaces the byte offset with an explicit frame-to-byte-offset map.

Relevant code:

- `src/c64-encoder/src/builder/frame.rs` — `FrameBuilder::frame_record_bytes`
  writes `u16 command_count` then the commands.
- `src/c64-encoder/src/sequence/emit.rs` — `SequenceStep::PlayFrames` emission.
- `src/c64-encoder/src/command/modules/resource.rs` — `engine__resource__use`.
- `src/c64-encoder/src/command/modules/engine.rs` — `engine__frame__play_n`,
  `engine__frame__process`, and the generated command dispatcher.
- `src/c64-encoder/src/evaluator/mod.rs` — decodes a byte stream into per-frame
  `State`s. It currently prints, panics on unknown commands, and does not model
  border or palette.
- `src/cube-encoder/src/lib.rs` — `choose_best_text_mode_update`,
  `choose_best_charset_update`. These become shared bridge utilities.

---

## 3. State model

The build keeps a visual state per frame so it can synthesize a bridge between
two arbitrary frames.

```rust
// src/c64-encoder/src/sequence/resources.rs
use c64_colors::colors::Color;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameState {
    /// Text-mode screen chars, exactly the evaluator's `[u8; 1000]`.
    pub screen: [u8; 1000],
    /// Decoded 8x8 glyph per charset slot.
    pub charset: [u64; 256],
    /// The last authored 4-colour palette, if the stream has written one.
    pub palette: Option<[Color; 4]>,
    /// The current border colour, if the stream has written one.
    pub border: Option<Color>,
}
```

The palette is kept as the authored four colours so a bridge can re-emit the
same command. See section 9.3 for the exact runtime effect of `SET_PALETTE4`:
only two of the four entries reach the VIC/colour RAM today.

`FrameState` is produced by a silent, non-panicking form of the existing
evaluator. The evaluator already reconstructs `text_screen` and `charset`; it
needs:

- a quiet entry point (no `println!`),
- `SET_BORDER_COLOR` support (today it hits the `panic!` arm),
- palette/border capture in `State`,
- fallible decoding (`Result<State, EvalError>`, not `panic!`),
- accessors for the private `CharSet::chars` array.

Proposed evaluator additions:

```rust
// src/c64-encoder/src/evaluator/mod.rs
pub struct EvalOptions {
    pub log: bool,
}

pub fn evaluate_with_options(bytes: &[u8], options: EvalOptions) -> Result<Vec<State>, EvalError>;

/// Decode a resource payload that has no leading frame count. `records` are
/// complete records (`u16 command_count` + commands).
pub fn evaluate_records(records: &[Vec<u8>]) -> Result<Vec<State>, EvalError>;

/// Same, but starting from an explicit visual state. The returned vector has
/// the same length as `records`; `result[i]` is the state after `records[i]`.
pub fn evaluate_records_from(initial: State, records: &[Vec<u8>]) -> Result<Vec<State>, EvalError>;

/// Split a concatenated resource payload into complete records. Requires
/// exactly `expected` records and no trailing bytes. Used at registration to
/// derive `FrameLayout::records` and `frame_offsets`.
pub fn split_frame_records(bytes: &[u8], expected: u16) -> Result<Vec<Vec<u8>>, EvalError>;
```

`evaluate_records` is `evaluate_records_from(State::default(), records)` with the
boot state prepended, so it returns `records.len() + 1` states. `evaluate_records_from`
is what bridge tests use: pass the decoder's source state, apply the generated
bridge commands as one record, and assert the single result equals the target
state.

`split_frame_records` and the evaluator must share one command-size function so
registration and evaluation cannot disagree about where a record ends. A
`Command`-size helper that maps opcode plus payload to consumed bytes is the
single source of truth; `evaluate_records_from` uses the same cursor.

### 3.1 Layout of one frame resource

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameLayout {
    pub frame_count: u16,
    /// Native records in frame order. `records[o]` is 0-based frame `o + 1`.
    pub records: Vec<Vec<u8>>,
    /// `frame_offsets.len() == frame_count + 1`.
    /// `frame_offsets[o]` is the byte offset of `records[o]`.
    /// `frame_offsets[frame_count]` is the native payload length (end sentinel).
    pub frame_offsets: Vec<u16>,
    /// `states.len() == frame_count + 1`; `states[i]` is `S[i]`.
    pub states: Vec<FrameState>,
}
```

The offset convention is the single most important detail in this design:

- Start a sequential play at 0-based offset `o` with
  `frame_offsets[o]`.
- A transition that renders frame `o + 1` resumes the native chain at
  `frame_offsets[o + 1]`.
- `frame_offsets[frame_count]` is a valid end sentinel. It is never followed
  when the transition is the last frame (`count == 1`).

`FrameSource` is the registered resource:

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameSource {
    /// `None` only for legacy/synthetic fixtures that are not decodable.
    pub layout: Option<FrameLayout>,
    /// Generated entry records keyed by target and predecessor.
    pub entries: BTreeMap<EntryKey, EntryRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryRecord {
    pub bytes: Vec<u8>,
    /// Byte offset inside the target resource payload.
    pub offset: u16,
    pub strategy: BridgeStrategy,
}
```

`DiskResource` gains `pub frame_source: Option<FrameSource>` next to the
existing `frame: Option<FrameRange>` metadata. Blob resources leave it `None`.

### 3.2 Resource input-state assumption

`states[0]` is the canonical boot state for every frame resource. A resource
that starts in the middle of an act must therefore either:

- have a self-contained first record (a full screen/charset update), or
- be registered with an explicit starting state.

The current `IntroBuilder::frames(name, act, first, last, bytes)` API has no
starting-state parameter. For now:

- `first`/`last` are act-relative **reporting metadata only**; offsets and
  states are resource-local.
- A resource registered this way must be a self-contained stream whose first
  record is valid from boot.
- If this becomes a real problem, add an optional
  `input_state: Option<FrameState>` (or `base: Option<(ResourceId, u16)>`) to
  registration and seed `states[0]` from it. This design does not require that
  extension.

### 3.3 Opaque fixtures

Parsing an explicit resource is attempted at registration. If the payload does
not walk as `frame_count` well-formed records, the resource is marked opaque
(`layout: None`) rather than failing registration. This preserves the existing
synthetic planner tests that pass repeated filler bytes.

Opaque resources are only usable for:

- `play_range(..., offset = 0, ...)`, and
- timing/slot planning.

Any of the following produce a `PlanError` when an opaque resource is involved:

- `offset > 0` (a byte offset cannot be derived),
- a transition entering or leaving the resource (states are unavailable).

Production intro resources are always structured (`add_encoded_frames`) or
parseable explicit frames, so they always have a layout.

---

## 4. `GOTO` command

### 4.1 Opcode and payload

Add the next free opcode. The current last opcode is `44`
(`UPDATE_SCREEN_BLOCKS_COL_4X4`), so:

```rust
pub const GOTO: u8 = 45;
```

Payload:

| byte | meaning |
|---|---|
| 0 | opcode `GOTO` |
| 1 | target resource id |
| 2 | target byte offset, low |
| 3 | target byte offset, high |

The command is added to `Command` as `Command::Goto(GotoFrame)`, implemented in
`src/c64-encoder/src/command/goto.rs`:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GotoFrame {
    pub resource: ResourceId,
    pub offset: u16,
}

impl Encoder for GotoFrame {
    fn byte_size(&self) -> usize { 3 } // payload; the opcode adds 1
    fn encode<'a>(&self, out: &'a mut [u8]) -> &'a mut [u8] {
        // resource, offset lo, offset hi
    }
}
```

`Command::byte_size()` and `Command::encode()` include the opcode byte like
every other command, so a `GOTO` is 4 bytes in a record.

### 4.2 Handler

`src/c64-encoder/src/command/modules/goto.rs`:

```asm
goto__process:
        ldy #1
        lda (CURRENT_PTR),y       ; target resource id
        sta RESOURCE_SCRATCH_ID
        iny
        lda (CURRENT_PTR),y       ; offset low
        tax
        iny
        lda (CURRENT_PTR),y       ; offset high
        tay
        lda RESOURCE_SCRATCH_ID
        jmp engine__resource__use ; CURRENT_PTR = table[id].dest + offset
```

Notes:

- `engine__frame__process` already advanced `CURRENT_PTR` by 2 to skip the
  record's `u16 command_count`, so payload offsets 1..3 are correct.
- The handler deliberately does **not** call `inc_current_ptr`. It replaces
  `CURRENT_PTR` outright.
- The tail `jmp` reuses `engine__resource__use`, so no new scratch addresses are
  needed. `RESOURCE_SCRATCH_ID/LO/HI` are at `$87/$88/$89`, `CURRENT_PTR` at
  `$FE`.
- `goto__process` must be registered in `all_decoder_modules()`. The generated
  dispatcher picks it up automatically.
- `GOTO` must be the **last command** in its record. The dispatcher calls
  `engine__commands_left__decrease` after the handler returns and then jumps
  back to `engine__frame_commands__next`, which dispatches whatever
  `CURRENT_PTR` now points at while `COMMANDS_LEFT` is still non-zero. If
  `GOTO` were not last, the remaining commands of the *entry* record would be
  skipped and the first command of the *target* frame would run as part of this
  frame. Build-time validation enforces "last command".

### 4.3 Transition record

A transition record is a normal frame record whose commands are a synthesized
bridge followed by one `GOTO`:

```
u16 command_count
[bridge commands ...]
GOTO(target_resource, frame_offsets[o + 1])
```

It is stored in the **target** resource payload, after all native records, in a
per-resource entry arena. It is entered from a known current state, renders
`S[o + 1]`, and jumps back into the native chain at `frame_offsets[o + 1]`.

Why the target resource:

- The bridge bytes are computed from both the source and target states, so the
  source resource does not need to be resident at runtime. Only the target is
  resident, which the script already guarantees for a play.
- Native frame offsets stay stable because entries are appended after them.

Why `GOTO`: the entry record is not physically adjacent to the native target
chain, and `GOTO` is what makes the record "partial update, then jump". It also
keeps every native frame at its originally computed offset.

Example:

```
native:       [1][2]...[10][11]...[75][76]...[100]
entries:      [E(S75 -> frame 11)] [E(...)] ...
frame_offsets[10] = offset of native frame 11
frame_offsets[11] = offset of native frame 12

E(S75 -> frame 11)
    = bridge(S75 -> S10) + native frame 11 + GOTO(A, frame_offsets[11])
```

Entering this record decodes exactly one frame: the display moves from `S75`
to `S11` and `CURRENT_PTR` then points at native frame 12. No extra refresh
happens at the seam.

### 4.4 Playback count

For a range starting at 0-based `o` with `count` frames, the native path decodes
`count` records: frames `o+1 ..= o+count`.

An entry record replaces the first of those records (it renders frame `o+1`
itself), so the emitted count is still `count`:

```
entry record (renders S[o+1]) + native frames o+2 ..= o+count
= count decoded records = count displayed frames
```

Example for `75 -> 11` in `11..=75` (`o = 10`, `count = 65`):

```asm
lda #A
ldx #<entry_offset
ldy #>entry_offset
jsr engine__resource__use
lda #<65
ldx #>65
jsr engine__frame__play_n        ; E(S75->11), then native 12..75
```

A transition therefore consumes exactly one frame budget, exactly like the
native record it replaces.

---

## 5. Entry keys and strategies

### 5.1 `EntryKey`

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Predecessor {
    /// The resource starts from the canonical boot state. Used for absolute
    /// entries and for the first play from boot.
    Boot,
    /// The screen shows output state `S[frame]` of `resource`.
    Frame { resource: ResourceId, frame: u16 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct EntryKey {
    /// Target resource.
    pub target: ResourceId,
    /// 0-based target offset. The rendered frame is `offset + 1`.
    pub offset: u16,
    pub from: Predecessor,
}
```

`EntryKey` is ordered so generation is deterministic (`BTreeMap`/`BTreeSet`).

The same target frame may be entered from different predecessors at different
call sites. Those are different keys and get different entry records. This is
expected and supported. What is not supported is one **emitted site** that can
have two predecessors; see section 6.6.

### 5.2 Strategy A — input-aligned

Let `C` be the current output state and `o` the 0-based target offset.

```
record A(C, o) =
    bridge(C -> S[o])
    || native_commands(o + 1)
    || GOTO(target, frame_offsets[o + 1])
```

- The bridge makes the screen and charset exactly `S[o]`.
- Native frame `o+1` then runs with its real precondition, so its screen
  writes, charset writes, palette and border commands are all valid unchanged.
- Replaying the native frame is only safe if its own charset delta does not
  touch a slot visible in `S[o]` while the charset commands run. Generated demo
  frames satisfy this by construction; for explicit frames, validate
  `changed_charset_slots(S[o] -> S[o+1]) ∩ slots_used_by(S[o].screen) == ∅`.
  If it fails, strategy A is unavailable for that edge.
- Size ≈ `size(bridge(C -> S[o])) + size(native(o+1)) + 4`.

### 5.3 Strategy B — output-aligned

```
record B(C, o) =
    bridge(C -> S[o + 1])
    || GOTO(target, frame_offsets[o + 1])
```

- The native record is skipped; the bridge lands directly on its output.
- Palette and border are part of the bridge (section 9.3), so the rendered result
  is exactly `S[o + 1]`. There is no separate side-effect replay step.
- Size ≈ `size(bridge(C -> S[o + 1])) + 4`.
- This is usually smaller when `S[o]` and `S[o+1]` are close and both differ from
  `C`, because the bridge does not have to reproduce the intermediate state.

Both strategies render exactly one frame and land on `S[o+1]`. The planner
computes both and picks the smaller, preferring A on ties.

### 5.4 Bridge generation

A bridge from state `C` to state `T` is a command list that makes the visible
state exactly `T`. Reuse the existing choosers:

- screen: `choose_best_text_mode_update(&C.screen, &T.screen, true, false)`
- charset: `choose_best_charset_update(&C.charset, &T.charset, true, false)`

These helpers currently live in `src/cube-encoder/src/lib.rs`. Move them to
`src/c64-encoder/src/encoder/transition.rs` (or make them `pub` and depend on
`c64-encoder` from `cube-encoder`; moving is cleaner because `c64-encoder` is the
lower crate). `cube-encoder` then calls the moved helpers.

Order and safety. Normal frames emit **charset first, then screen**. While the
charset commands run, the *from* screen is still visible. A glyph that is
visible at that moment must not change, or the viewer sees a mix of old and new
glyphs. This is the rule the cube encoder already asserts:

> a charset slot that is visible in the previous screen must not change.

Because an arbitrary bridge may not be able to satisfy that order, the bridge
generator tries two orders:

1. **charset-then-screen** (preferred, matches native frames):
   - safe iff `changed_charset_slots ∩ slots_used_by(C.screen) == ∅`.
2. **screen-then-charset**:
   - write the screen first, then the charset; safe iff
     `changed_charset_slots ∩ slots_used_by(T.screen) == ∅`.

`changed_charset_slots` is `{ s | C.charset[s] != T.charset[s] }`. Rewriting an
unchanged slot is harmless; only *changed* visible slots are unsafe. If both
orders are unsafe, strategy A/B for this edge is not usable.

`choose_best_charset_update` may choose a full ranged update or a partial
update; safety is decided on the changed-slot set, not on the chosen encoding.
If the chosen command writes unchanged slots, that is fine.

### 5.5 Absolute entry

If neither strategy is safe for an edge, or if the predecessor is `Boot` and the
target is not frame 1, the only state-independent option is an **absolute
entry**. It is one frame record that renders `S[o+1]` without relying on `C`:

```
if T.palette is Some: SET_PALETTE4(T.palette)
if T.border  is Some: SET_BORDER_COLOR(T.border)
CLEAR_SCREEN_CHARS(0)
UPDATE_CHARS_RANGED_U16(offset 0, all 256 glyphs of T.charset)
UPDATE_TEXT_MODE_SCREEN(T.screen)          // full 1000 bytes
GOTO(target, frame_offsets[o + 1])
```

The clear hides the old screen while the charset is replaced, and the full
screen write installs `T`. Order is screen-clear, charset, full screen.

Absolute entries are controlled by config:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeStrategy {
    InputAligned,
    OutputAligned,
    Absolute,
}

pub struct MasterPlannerConfig {
    // existing fields ...
    /// Try A and B and pick the smaller. Forcing a strategy makes it directly
    /// testable; forcing a strategy that is unsafe is an error.
    pub transition_strategy: TransitionStrategy, // Auto | InputAligned | OutputAligned
    /// Allow the state-independent fallback. Disabled by default so authors
    /// notice expensive and visually heavier transitions.
    pub allow_absolute_entry: bool,
}
```

If both A and B are unsafe and `allow_absolute_entry == false`, fail with
`PlanError::UnsafeEntry` naming the edge. If it is true, generate one absolute
record and report `strategy = Absolute`.

Absolute entries are state-independent, but this design still keys them by
`(target, offset, from)` so emit and reporting are uniform. The duplicate bytes
are accepted because absolute entries are rare and only generated when enabled.

---

## 6. Script analysis and loop peeling

The resolver walks the lowered `Sequence`, assigns an entry mode to every
playback site, and peels loops so each emitted site has one predecessor.

### 6.1 Model changes

```rust
// src/c64-encoder/src/sequence/model.rs

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryMode {
    /// Not analysed yet. Emit treats this as sequential for backward
    /// compatibility with raw sequences used in tests.
    Unresolved,
    /// The screen already shows the target's input state.
    Sequential,
    /// The screen shows `key.from`; jump through the entry record.
    Entry(EntryKey),
}

pub enum SequenceStep {
    Init,
    Load(ResourceId),
    WaitLoaded,
    StreamPart {
        next: ResourceId,
        previous: ResourceId,
        frames: u16,
        entry: EntryMode,
        /// Entry used when a pass rewinds to frame 1 of `previous`.
        rewind_entry: EntryMode,
    },
    Recycle(ResourceId),
    PlayFrames {
        resource: ResourceId,
        offset: u16,
        count: u16,
        entry: EntryMode,
    },
    WaitRefreshes(u8),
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
```

Constructors (`Sequence::play`, `stream_part`, `repeat_count`, `repeat_until`)
initialise all new fields to `EntryMode::Unresolved` / empty `prelude`. The
resolver fills them in. `allocate_slots`, `annotate_timing`, the emitter and the
validator must visit `prelude` before `body`.

### 6.2 Abstract state

```rust
#[derive(Clone, Copy, PartialEq, Eq)]
enum Visible {
    Boot,
    /// The screen shows output state `S[frame]` (1-based) of `resource`.
    Frame { resource: ResourceId, frame: u16 },
}
```

State-preserving steps leave `Visible` unchanged:

- `Init` resets to `Boot` (it only appears once, at the start).
- `Load`, `WaitLoaded`, `Recycle`, `WaitRefreshes` do not change the screen.
- `End` does nothing.

`PlayFrames { resource, offset: o, count }`:

```
target input  = S[o]
target output = S[o + 1]
next Visible  = Frame { resource, frame: o + count }
```

`StreamPart { next, previous, frames: f }`:

```
target input  = S[0] of previous
target output = S[f] of previous
next Visible  = Frame { resource: previous, frame: f }
```

`StreamPart` plays `previous` from frame 1, advances one frame at a time, and
rewinds when a pass is complete. Every pass plays exactly `f` frames, so the
state before a rewind is always `S[f]`.

### 6.3 Choosing an entry mode

```rust
fn choose_entry(visible: Visible, target: ResourceId, offset: u16) -> EntryMode {
    match visible {
        Visible::Boot if offset == 0 => EntryMode::Sequential,
        Visible::Boot => EntryMode::Entry(EntryKey {
            target,
            offset,
            from: Predecessor::Boot,
        }),
        Visible::Frame { resource, frame } if resource == target && frame == offset => {
            EntryMode::Sequential
        }
        Visible::Frame { resource, frame } => EntryMode::Entry(EntryKey {
            target,
            offset,
            from: Predecessor::Frame { resource, frame },
        }),
    }
}
```

The `frame == offset` test is the sequential case: after a play that ended on
frame `o`, the next range starting at 0-based offset `o` is the natural
continuation. For example, after `play_range(a, 0, 10)` the visible frame is 10,
and `play_range(a, 10, 65)` is sequential.

A `Boot` predecessor at offset 0 is sequential only because of the resource
input-state assumption in section 3.2. A `Boot` predecessor at a non-zero offset
produces an `Entry` key with `from: Boot`; section 7 turns that into an absolute
entry or fails when absolute entries are disabled.

### 6.4 Resolver algorithm

```rust
fn resolve_entries(
    sequence: &mut Sequence,
    resources: &[DiskResource],
) -> Result<BTreeSet<EntryKey>, PlanError> {
    let mut edges = BTreeSet::new();
    let mut visible = Visible::Boot;
    resolve_steps(&mut sequence.steps, &mut visible, resources, &mut edges)?;
    Ok(edges)
}

fn resolve_steps(
    steps: &mut [SequenceStep],
    visible: &mut Visible,
    resources: &[DiskResource],
    edges: &mut BTreeSet<EntryKey>,
) -> Result<(), PlanError> {
    for step in steps {
        match step {
            SequenceStep::Init => *visible = Visible::Boot,
            SequenceStep::Load(_)
            | SequenceStep::WaitLoaded
            | SequenceStep::Recycle(_)
            | SequenceStep::WaitRefreshes(_)
            | SequenceStep::End => {}

            SequenceStep::PlayFrames { resource, offset, count, entry } => {
                let mode = choose_entry(*visible, *resource, *offset);
                assign(entry, mode, *resource, *offset, edges)?;
                *visible = Visible::Frame { resource: *resource, frame: offset + count };
            }

            SequenceStep::StreamPart {
                previous, frames, entry, rewind_entry, ..
            } => {
                let first = choose_entry(*visible, *previous, 0);
                assign(entry, first, *previous, 0, edges)?;

                let rewind = EntryMode::Entry(EntryKey {
                    target: *previous,
                    offset: 0,
                    from: Predecessor::Frame { resource: *previous, frame: *frames },
                });
                assign(rewind_entry, rewind, *previous, 0, edges)?;
                *visible = Visible::Frame { resource: *previous, frame: *frames };
            }

            SequenceStep::RepeatCount { count, prelude, body } => {
                let original = body.clone();
                if *count == 0 {
                    prelude.clear();
                    body.clear();
                    continue;
                }

                let mut after_first = *visible;
                *prelude = resolve_pass(original.clone(), &mut after_first, resources, edges)?;

                if *count == 1 {
                    body.clear();
                    *visible = after_first;
                } else {
                    let mut after_back = after_first;
                    *body = resolve_pass(original, &mut after_back, resources, edges)?;
                    *visible = after_back;
                }
            }

            SequenceStep::RepeatUntil { prelude, body, .. } => {
                let original = body.clone();

                let mut after_first = *visible;
                *prelude = resolve_pass(original.clone(), &mut after_first, resources, edges)?;

                let mut after_back = after_first;
                *body = resolve_pass(original, &mut after_back, resources, edges)?;
                *visible = after_back;
            }
        }
    }
    Ok(())
}

/// Resolve one complete pass. The pass is always a fresh clone, so every step
/// starts as `Unresolved`.
fn resolve_pass(
    mut steps: Vec<SequenceStep>,
    visible: &mut Visible,
    resources: &[DiskResource],
    edges: &mut BTreeSet<EntryKey>,
) -> Result<Vec<SequenceStep>, PlanError> {
    resolve_steps(&mut steps, visible, resources, edges)?;
    Ok(steps)
}

/// Assigning an already resolved site means the same emitted code can be
/// reached from two different states. That is the one case we refuse.
fn assign(
    slot: &mut EntryMode,
    mode: EntryMode,
    target: ResourceId,
    offset: u16,
    edges: &mut BTreeSet<EntryKey>,
) -> Result<(), PlanError> {
    if !matches!(slot, EntryMode::Unresolved) {
        return Err(PlanError::AmbiguousEntry(format!(
            "playback of resource {target} at offset {offset} is emitted from more than one predecessor"
        )));
    }
    *slot = mode;
    if let EntryMode::Entry(key) = mode {
        edges.insert(key);
    }
    Ok(())
}
```

Key consequences:

- `RepeatCount(n)` duplicates the body into `prelude` (one pass) and `body`
  (`n - 1` passes). `n == 0` emits nothing, `n == 1` emits only `prelude`.
- `RepeatUntil` duplicates the body into `prelude` (first pass, before the first
  check) and `body` (all later passes).
- `prelude` and `body` are resolved independently. The first playback in the
  body may be `Sequential` in `prelude` and `Entry(...)` in `body`; that is the
  motivating case and it is expected.
- The terminal visible state of a pass is determined by its last playback, so
  every later pass starts from the same state. The resolver should still assert
  this: after resolving `prelude` and `body`, compare the state after the first
  pass with the state after the second. If they differ, emit one more peeled
  pass or return `PlanError::InvalidResource("loop body is not state-stable")`.
  The current AST always satisfies this, but the check protects future step
  kinds.

Emitted code size: a `play_range` step emits only a handful of instructions
(`resource__use` + `play_n`), independent of the frame count. Duplicating a loop
body therefore duplicates the control skeleton, not the frames. Full peeling is
cheap enough for the current program budget.

### 6.5 `StreamPart` rewinds

`StreamPart` is not a `SequenceStep` body; the emitter builds its loop inline.
It has two entries:

- `entry`: used once before the first pass, chosen from the current `Visible`.
- `rewind_entry`: used every time a completed pass rewinds to frame 1. Its
  predecessor is always `S[frames]` of `previous`.

On rewind the emitter points `CURRENT_PTR` at the entry record instead of byte
offset 0. The entry record renders frame 1 and its `GOTO` resumes at frame 2;
the loop then plays one frame per iteration as before. That removes the
corruption that the current rewind-to-0 causes.

Validation:

- `frames >= 1`,
- `frames <= previous.frame_count`,
- `previous` is live before the `StreamPart` (already checked by
  `allocate_slots`).

If a `StreamPart` uses an opaque resource, resolving/generating the rewind entry
fails with a clear `PlanError`; update the synthetic stream tests to use
well-formed records (see section 13).

### 6.6 Multiple predecessors: hard failure

The resolver deliberately fails instead of choosing a transition at run time:

- One **emitted site** must have one predecessor.
- Peeling establishes that for loops.
- Resolving the same site twice is detected by `assign` (the slot is no longer
  `Unresolved`) and returns `PlanError::AmbiguousEntry`.
- Different sites entering the same target frame from different predecessors are
  fine: each gets its own `EntryKey` and its own entry record.

There is no runtime dispatcher, no `CURRENT_FRAME` variable, no
`play_from(..., from_frame)` override, and no conditional transition selection.
If a future script construct (for example an `if` or a shared `Goto` label) can
enter one site from multiple states, that construct must clone the site per
entry or be rejected. This is intentional: a runtime dispatcher would add
per-frame branching and a second state machine for a case the current AST cannot
express.

---

## 7. Deferred layout and the build pipeline

Entry records depend on script edges, so a resource's payload size, sector
count and destination are only final after the script is collected. The current
order is:

```
register resources -> planner.build() (sectors) -> run script -> allocate_slots
```

The new order is:

```
1. register frame sources (records, offsets, states; no entry records yet)
2. run the script and lower it to a Sequence
3. finalize_resources(&mut sequence):
     a. resolve entries and collect EntryKeys
     b. compute native frame offsets
     c. synthesize entry records (A, B or absolute) and append them
     d. recompute payload bytes / slot_count
4. planner.build(): sector count, interleave, sector image, resource table
5. plan.allocate_slots(&sequence): RAM slot lifetimes
6. plan.annotate_timing(&sequence)
7. emit the sequence with resolved frame/entry offsets
8. assemble, validate, master, write disk
```

### 7.1 Registration

```rust
impl MasterPlanner {
    /// Register a raw payload. `frame_count = last - first + 1`.
    /// Parses record boundaries and states when possible; otherwise stores an
    /// opaque source (see 3.3).
    pub fn add_frame_resource(
        &mut self,
        name: impl Into<String>,
        act: u32,
        first_frame: u16,
        last_frame: u16,
        encoded_bytes: Vec<u8>,
    ) -> Result<ResourceId, PlanError>;

    /// Register a structured demo. Always produces a `FrameLayout`.
    pub fn add_encoded_frames(
        &mut self,
        act: u32,
        name: &str,
        demo: &EncodedFrames,
    ) -> Result<ResourceId, PlanError>;

    /// Used by `IntroBuilder` to build resource handles before the script.
    pub fn frame_range_by_id(&self, id: ResourceId) -> Option<FrameRange>;
}
```

Registration:

- assigns the stable `ResourceId` (registration order, as today),
- stores the native bytes and, when parseable, a `FrameLayout` with
  `frame_offsets` and `states`,
- validates `records.len() == frame_count`,
- validates every record fits `slot_size`,
- keeps the existing provisional slot/dest calculation for reports.

`add_encoded_frames` builds `records` from
`demo.frames[i].frame_record_bytes()` and evaluates them; it no longer goes
through `add_frame_resource`.

### 7.2 Finalization

```rust
impl MasterPlanner {
    /// Resolve the sequence and generate every entry record. Mutates the
    /// sequence so `EntryMode`s and peeled loop bodies are available to the
    /// emitter and slot allocator.
    pub fn finalize_resources(&mut self, sequence: &mut Sequence) -> Result<(), PlanError>;
}
```

Algorithm:

1. If already finalized, return
   `PlanError::InvalidResource("finalize_resources called twice")`.
2. `let edges = resolve_entries(sequence, &self.resources)?;`
3. For every resource that owns a native payload, keep
   `payload = native_records.concat()`. (Native offsets were computed at
   registration and are not changed by entries.)
4. Group `edges` in `BTreeSet` order (`target`, `offset`, `from`). For each
   `EntryKey`:
   - look up the target layout; error `MissingFrameLayout` if opaque,
   - compute `target_input = target.states[offset]` and
     `target_output = target.states[offset + 1]`,
   - if `from == Predecessor::Boot`, A and B are unavailable (the real machine
     boot screen/charset is not the evaluator's placeholder). Go straight to
     the absolute path below.
   - otherwise look up the predecessor layout and
     `source = predecessor.states[frame]`; error `MissingFrameLayout` if opaque,
   - compute strategy A and B sizes from the bridge generator; strategy A is
     unavailable when `native_frame_is_safe(S[o], S[o+1])` is false, and each
     strategy is unavailable when `build_bridge` returns `None`,
   - apply `transition_strategy`: `Auto` picks the smaller available strategy
     (A on tie); `InputAligned`/`OutputAligned` forces one and errors if it is
     unavailable,
   - if no candidate is available and `allow_absolute_entry`, generate an
     absolute record from `target_output`; otherwise return
     `PlanError::UnsafeEntry` naming `from -> target@offset`,
   - build the record as
     `FrameBuilder { bridge commands + GOTO(target, frame_offsets[offset + 1]) }`,
     encode it with `frame_record_bytes()`,
   - assert the last command is the `GOTO` and the record is non-empty,
   - reject a record larger than `slot_size` with `PlanError::OutOfMemory`
     naming the edge and size,
   - record `EntryRecord { offset: payload.len() as u16, bytes, strategy }`
     in the target resource, then append the bytes to `payload`.
5. Recompute each resource's `encoded_bytes`, `slot_count`
   (`ceil(len / slot_size)`) and re-check `slot_count <= config.slot_count`.
6. Set `self.finalized = true`.

Native `frame_offsets` never change because entries are appended after the
native region. No fixpoint is needed.

`build()` keeps working without `finalize_resources()` so existing planner tests
and purely sequential scripts continue to work. Without finalization there are
no entry records; if a resolved `EntryMode::Entry` reaches the emitter, emit
fails with "entry record was not generated". `build()` still validates total
slot counts.

### 7.3 Emitter lookup API

Add to `ResourcePlan`:

```rust
impl ResourcePlan {
    /// Byte offset of native 0-based frame `offset` of `resource`.
    pub fn frame_offset(&self, resource: ResourceId, offset: u16) -> Result<u16, EmitError>;

    /// Byte offset of the generated entry record for `key`.
    pub fn entry_offset(&self, key: &EntryKey) -> Result<u16, EmitError>;

    /// Strategy chosen for reporting/diagnostics.
    pub fn entry_strategy(&self, key: &EntryKey) -> Option<BridgeStrategy>;
}
```

`frame_offset` returns `layout.frame_offsets[offset]`. For an opaque resource,
`offset == 0` returns `0` (byte offset zero is the first record) and any other
offset errors with `MissingFrameLayout`. It also errors for `offset >
frame_count`.

`entry_offset` returns `entry.offset`; it errors if the key is absent, which
means finalization was skipped or the resolver and finalizer disagree. These
lookups are read-only and must not panic on bad input.

`EmitError` lives in `sequence/emit.rs`. Importing it from `plan.rs` is a
module-level cycle that Rust allows, but if that is undesirable, define a
dedicated `ResourceLookupError` in `plan.rs` and have `emit.rs` map it into
`EmitError::Plan`.

### 7.4 `IntroBuilder::script` flow

```rust
let mut planner = ...;
for (act, (name, demo)) in frame_resources.iter().enumerate() {
    planner.add_encoded_frames(act as u32 + 1, name, demo)?;
}
for frame in frames {
    planner.add_frame_resource(frame.name, frame.act, frame.first, frame.last, frame.bytes)?;
}
for (name, bytes) in blobs {
    planner.add_blob(name, bytes)?;
}

// Registration ids are stable, so resource handles can be built now.
let resources = build_resources(&planner, frame_ids, explicit_frame_ids, blob_ids)?;

let mut script_builder = IntroScript { /* as today */ };
script(&resources, &mut script_builder)?;
if let Some(message) = script_builder.error {
    return Err(IntroError::InvalidScript(message));
}
let mut sequence = script_builder.sequence.end();

// Replaces the old `planner.build()` before the script.
planner.finalize_resources(&mut sequence)?;
let mut plan = planner.build()?;
plan.allocate_slots(&sequence)?;
plan.annotate_timing(&sequence);

let application = build_application(&plan, &sequence, &entry_label, debug)?;
```

The façade exposes `IntroBuilder::allow_absolute_entry(bool)` as a convenience
over `planner_config`. It is required for scripts that replay an animation
whose last frame cannot bridge back to the first frame, and it keeps the
underlying configuration type from leaking into the common `builder` binary.
`planner_config` remains available for the other advanced fields.

`build_resources` changes from `&ResourcePlan` to `&MasterPlanner` and
`frame_resource_from_plan` uses `planner.frame_range_by_id(id)`.

### 7.5 Error additions

Add to `PlanError`:

```rust
MissingFrameLayout(String), // opaque resource used for offset > 0 or a transition
AmbiguousEntry(String),     // one emitted site has more than one predecessor
UnsafeEntry(String),        // no safe bridge and absolute entries are disabled
Evaluation(String),         // silent evaluator rejected a command/stream
```

`Display` messages should include names, offsets and the predecessor, not just
resource ids, so an author can locate the script edge.

---

## 8. Emitter and runtime changes

### 8.1 Resolving an offset

`SequenceEmitter` resolves a `PlayFrames` start:

```rust
fn playback_offset(&self, resource: ResourceId, offset: u16, entry: EntryMode) -> Result<u16, EmitError> {
    match entry {
        // Raw, unresolved sequences behave as before. This keeps tests that
        // emit a hand-built sequential Sequence working.
        EntryMode::Unresolved | EntryMode::Sequential => self.plan.frame_offset(resource, offset),
        EntryMode::Entry(key) => self.plan.entry_offset(&key),
    }
}
```

Emission itself is unchanged apart from the offset immediate:

```rust
let start = self.playback_offset(*resource, *offset, *entry)?;
builder
    .lda_imm(*resource)
    .ldx_imm(start as u8)
    .ldy_imm((start >> 8) as u8)
    .jsr_addr("engine__resource__use")
    .lda_imm(*count as u8)
    .ldx_imm((*count >> 8) as u8)
    .jsr_addr("engine__frame__play_n");
```

The count is the authored `count`: an entry record replaces the first native
record, so the number of decoded records is unchanged (section 4.4).

`emit_asm_text` adds a comment such as
`; entry act1 frame 11 from act1 frame 75 (InputAligned, 318 bytes)`.

### 8.2 Loops with a prelude

A resolved loop always has a `prelude`. For backward compatibility, a raw
(unresolved) loop has an empty `prelude` and the original `body`; the emitter
must keep its old behaviour for that case. The rule is:

- if `prelude.is_empty() && !body.is_empty()`, the loop is unresolved; emit the
  legacy shape (body executed `count` times for `RepeatCount`, body-then-check
  for `RepeatUntil`);
- otherwise emit the peeled shape below.

`RepeatCount { count, prelude, body }`:

```
if unresolved:
    if count == 0: emit nothing
    else: emit body `count` times (legacy loop)
else:
    emit prelude
    if count > 1:
        LDX #(count - 1)
      loop:
        TXA; PHA                  ; preserve the counter (body clobbers X)
        emit body
        PLA; TAX; DEX; BNE loop
```

`count == 0` emits nothing; `count == 1` emits only `prelude`. The existing
implementation uses an 8-bit X counter, so `count - 1 <= 255`; validate and
report `RepeatCount` above 256 as an error (or keep the current wrap behaviour
and document it as a known limit; validation is preferable).

`RepeatUntil { condition, prelude, body }`:

```
if unresolved:
    label:
      emit body
      check
      BEQ done
      JMP label
    done:
else:
    emit prelude
    check
    BEQ done
    loop:
        emit body
        check
        BEQ done
        JMP loop
    done:
```

This is the current shape with `prelude` emitted once before the label. Loads
and recycles remain forbidden inside either part of a loop.

`allocate_slots_in_steps` and `report::walk_steps` must visit `prelude` and then
`body`, with `in_loop = true` for both.

### 8.3 `StreamPart`

Replace the two `resource__use` calls:

- before the loop, use `playback_offset(previous, 0, entry)`;
- in the rewind branch, use `playback_offset(previous, 0, rewind_entry)`.

Everything else stays: start the `next` load, latch completion, play one frame
per iteration, finish the current pass before switching. The per-pass frame
count is still `frames`, because the entry record counts as frame 1.

### 8.4 GOTO placement and validation

Transition records are assembled in the planner, not by `SequenceEmitter`.
`SequenceEmitter` never emits a `GOTO` instruction sequence; the sequence simply
points `CURRENT_PTR` at a record whose last command is `GOTO`.

Build-time validation for every generated entry record:

- exactly one `GOTO`,
- it is the last command,
- its target resource is the same resource that owns the record,
- its offset is `frame_offsets[offset + 1]` and is within the native payload
  (including the end sentinel),
- the record has fewer than `u16::MAX` commands.

For native records: `GOTO` must not appear. The evaluator rejects it, and the
emitter's resource validator can assert it as a defensive check.

### 8.5 Registers and zero page

`GOTO` reuses `RESOURCE_SCRATCH_ID`, `RESOURCE_SCRATCH_OFFSET_LO/HI` and
`engine__resource__use`, so no zero-page layout changes and no update to the
regression test in `src/c64-encoder/tests/scripted_runtime.rs` is required.

`GOTO` may clobber A/X/Y; the dispatcher does not rely on them after a handler
returns. The `COMMANDS_LEFT` decrement happens in
`engine__frame__process` after the handler returns.

### 8.6 Frame-index playback fix

`PlayFrames.offset` becomes an actual frame index, converted through
`frame_offsets`. This fixes `play_range(a, 10, 5)`, which today points at byte
offset 10 instead of the start of frame 11.

Opaque resources can still be played at offset 0 (byte offset 0 is frame 0);
any other offset errors with `MissingFrameLayout`.

---

## 9. Bridge generator module

Create `src/c64-encoder/src/encoder/transition.rs` (and declare it from
`encoder/mod.rs`). Move `choose_best_text_mode_update`,
`choose_best_text_mode_update_baseline` and `choose_best_charset_update` there as
`pub(crate)`/`pub` functions. `cube-encoder` imports them from `c64-encoder`.

### 9.1 Types

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeOrder {
    CharsetThenScreen,
    ScreenThenCharset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bridge {
    pub commands: Vec<Command>,
    pub order: BridgeOrder,
}

/// Returns `None` when no single-frame bridge can safely change the charset.
pub fn build_bridge(from: &FrameState, to: &FrameState) -> Option<Bridge>;
```

### 9.2 Algorithm

```rust
pub fn build_bridge(from: &FrameState, to: &FrameState) -> Option<Bridge> {
    let changed: BTreeSet<u8> = (0..=255)
        .filter(|s| from.charset[*s as usize] != to.charset[*s as usize])
        .map(|s| s as u8)
        .collect();

    let from_used = used_slots(&from.screen); // BTreeSet<u8>
    let to_used = used_slots(&to.screen);

    let order = if changed.is_disjoint(&from_used) {
        BridgeOrder::CharsetThenScreen
    } else if changed.is_disjoint(&to_used) {
        BridgeOrder::ScreenThenCharset
    } else {
        return None;
    };

    let (screen_commands, _) =
        choose_best_text_mode_update(&from.screen, &to.screen, true, false);
    let charset_commands = charset_commands(&from.charset, &to.charset);

    let mut commands = Vec::new();
    append_palette_delta(&mut commands, from, to);

    match order {
        BridgeOrder::CharsetThenScreen => {
            commands.extend(charset_commands);
            commands.extend(screen_commands);
        }
        BridgeOrder::ScreenThenCharset => {
            commands.extend(screen_commands);
            commands.extend(charset_commands);
        }
    }

    Some(Bridge { commands, order })
}
```

`used_slots(screen)` is the set of char codes referenced by the 1000 screen
cells. `append_palette_delta` implements the palette/border rules below.

#### Charset command chunking is mandatory

`choose_best_charset_update` currently casts `chars.len() as u8` when it builds
a ranged command (`src/cube-encoder/src/lib.rs`). A full charset has **256**
entries, which casts to `0`. The runtime handler treats a count of `0` as 255
after its `dex`, so a 256-entry ranged command reads past its payload and
corrupts the charset. Do not call the existing helper with a 256-entry slice.

Add a chunking wrapper in `transition.rs`:

```rust
/// Emit update commands that write every glyph in `to` that differs from
/// `from`. Each command carries at most 255 glyphs.
pub fn charset_commands(from: &[u64; 256], to: &[u64; 256]) -> Vec<Command> {
    let changed: Vec<(u8, u64)> = (0..256)
        .filter(|slot| from[*slot] != to[*slot])
        .map(|slot| (slot as u8, to[slot]))
        .collect();
    if changed.is_empty() {
        return Vec::new();
    }

    // Candidate 1: indexed writes, 255 glyphs per command.
    let indexed: Vec<Command> = changed
        .chunks(255)
        .map(|chunk| {
            Command::UpdateCharsU16Encoded(UpdateCharsU16Encoded {
                chars: chunk
                    .iter()
                    .map(|(slot, data)| UpdateChar { char: *slot, data: *data })
                    .collect(),
            })
        })
        .collect();

    // Candidate 2: ranged writes over runs of consecutive changed slots,
    // split at 255 glyphs per command.
    let mut ranged: Vec<Command> = Vec::new();
    let mut index = 0;
    while index < changed.len() {
        let start = index;
        while index + 1 < changed.len()
            && changed[index + 1].0 as usize == changed[index].0 as usize + 1
        {
            index += 1;
        }
        let mut run = &changed[start..=index];
        while !run.is_empty() {
            let take = run.len().min(255);
            let (head, tail) = run.split_at(take);
            ranged.push(Command::UpdateCharsRangedU16Encoded(
                UpdateCharsRangedU16Encoded {
                    offset: head[0].0,
                    chars: head
                        .iter()
                        .map(|(_, data)| UpdateCharRanged { data: *data })
                        .collect(),
                },
            ));
            run = tail;
        }
        index += 1;
    }

    let size = |commands: &[Command]| commands.iter().map(Command::byte_size).sum::<usize>();
    if size(&ranged) < size(&indexed) {
        ranged
    } else {
        indexed
    }
}
```

This is illustrative: the implementer may simplify by always using two ranged
chunks (0..=254, 255) for soundness. The hard requirements are:

- no command with more than 255 glyphs,
- `offset + count` never exceeds 256,
- a full-charset write is two commands,
- unchanged slots are optional to write, but changed slots must all be written,
- a command with count `0` must never be emitted.

The pre-existing `choose_best_charset_update` should also be fixed (or left
unused for 256-entry charsets) so `cube-encoder` cannot hit the same wrap.

Strategy A additionally requires the native target record to be safe on top of
`S[o]`. Add:

```rust
pub fn native_frame_is_safe(input: &FrameState, output: &FrameState) -> bool {
    let changed: BTreeSet<u8> = (0..=255)
        .filter(|s| input.charset[*s as usize] != output.charset[*s as usize])
        .map(|s| s as u8)
        .collect();
    changed.is_disjoint(&used_slots(&input.screen))
}
```

If this returns `false`, the planner does not offer strategy A for that edge.

### 9.3 Palette and border

Runtime semantics of the existing commands decide what the state must track:

- `SET_PALETTE4` writes `palette[0]` to both `VIC2_BACKGROUND_COLOR` and
  `VIC2_BORDER_COLOR`, then writes `palette[1]` to **all** colour RAM
  (`palette[2]`/`palette[3]` are encoded but not written by today's handler).
- `SET_BORDER_COLOR` changes only the border.

So the visible colour state is: background, border, and one uniform colour-RAM
value. `FrameState` stores the authored four-colour palette for round-tripping
and the final border separately. The bridge must reproduce the emitted
commands, not a hypothetical per-cell colour map.

The bridge makes palette/border match `to`, because the target frame's colours
are part of its visual state:

```
if to.palette is Some and to.palette != from.palette:
    SET_PALETTE4(to.palette)        // also sets border to to.palette[0]

border_after_palette =
    if to.palette is Some and to.palette != from.palette:
        to.palette[0]
    else:
        from.border

if to.border is Some and to.border != border_after_palette:
    SET_BORDER_COLOR(to.border)
```

Because `SET_PALETTE4` writes every colour-RAM cell, a bridge that emits it
also fixes any colour-RAM difference introduced by earlier commands. A bridge
that only changes the border must not emit `SET_PALETTE4`.

Palette/border commands are emitted before the charset/screen commands. They do
not affect slot visibility.

For strategy A this is important: after the bridge, the palette must be
`S[o]`'s palette before the native target record runs, otherwise the native
screen is shown in the wrong colours. Native palette/border commands inside the
target record are then replayed normally and win, as authored.

For strategy B the bridge sets `S[o + 1]`'s palette directly.

If a state never wrote a palette (`palette == None`), no palette command is
emitted and the current palette is carried over. This is the correct behaviour
for a resource that inherits the palette of whatever was on screen before it.
Authors of resources used as transition targets should set the palette in frame
1 so the state is complete.

### 9.4 Absolute entry builder

```rust
pub fn build_absolute_entry(target: &FrameState) -> Vec<Command> {
    let mut commands = Vec::new();
    if let Some(palette) = target.palette {
        commands.push(Command::SetPalette4(SetPalette4 { palette }));
    }
    if let Some(border) = target.border {
        commands.push(Command::SetBorderColor(SetBorderColor { color: border }));
    }
    commands.push(Command::ClearScreenChars(ClearScreenChars { screen_char: 0 }));

    // 256 glyphs do not fit in one ranged command: 255 + 1.
    commands.push(Command::UpdateCharsRangedU16Encoded(UpdateCharsRangedU16Encoded {
        offset: 0,
        chars: (0..255)
            .map(|slot| UpdateCharRanged { data: target.charset[slot] })
            .collect(),
    }));
    commands.push(Command::UpdateCharsRangedU16Encoded(UpdateCharsRangedU16Encoded {
        offset: 255,
        chars: vec![UpdateCharRanged { data: target.charset[255] }],
    }));

    commands.push(Command::UpdateTextModeScreen(UpdateTextModeScreen {
        chars: target.screen,
    }));
    commands
}
```

`UpdateCharsRangedU16Encoded.offset` is a `u8`; 255 is the highest legal
start, which is why the last glyph is its own command.

The record is state-independent: clear, full charset, full screen. The clear
makes every slot invisible while the charset is replaced. As with frame 1, the
VIC may briefly read the new glyph at the clear position during the decode, but
the screen is a uniform fill at that moment and the viewer never sees a mixed
old/new image. The full screen write installs the target image.

### 9.5 Size accounting

`Command::byte_size()` already includes the opcode. A frame record's encoded
size is `2 + sum(command.byte_size())`; the `2` is the `u16 command_count`. An
entry record is built with `FrameBuilder`, so its own count covers the bridge
commands, the inlined native commands, and the `GOTO`.

- Strategy A includes the native frame's **command bytes** (everything after
  its own `u16 command_count`), not the native record header.
- Strategy B contains only the bridge `GOTO`.
- An absolute entry contains the palette/border commands, the clear, both
  charset commands and the full screen, plus the `GOTO`.

All strategies append exactly one 4-byte `GOTO`. Compare full encoded record
sizes, not command counts. Report the chosen size.

---

## 10. Timing, report and diagnostics

- An entry record is exactly one frame record. It consumes the normal
  `refreshes_per_frame` budget and the existing refresh wait inside
  `engine__frame__process`. There is no second decode and no extra wait at the
  seam.
- A and B both finish on `S[o+1]` after that one frame. The viewer never sees
  `S[o]` as a separate displayed frame.
- Loop peeling means the first pass keeps its sequential entry; only the back
  edge points at an entry record. The loop still checks at pass boundaries, so
  the exit state is deterministic.
- `StreamPart` plays one frame per iteration; the entry record on rewind counts
  as frame 1 of the pass.

Add to `ResourcePlan`:

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryReport {
    pub target: ResourceId,
    pub target_name: String,
    pub target_offset: u16,
    pub from: Predecessor,
    pub from_name: Option<String>,
    pub strategy: BridgeStrategy,
    pub bytes: u16,
    pub offset: u16,
}

pub struct ResourcePlan {
    // existing fields ...
    pub entries: Vec<EntryReport>,
}
```

The markdown report gains a section:

```
| edge                | target frame | strategy      | bytes | offset |
|---------------------|--------------|---------------|-------|--------|
| act1@75 -> act1@10  | 11           | InputAligned  | 318   | 7342   |
```

`annotate_timing` is unchanged for entries, but `need_ms` for a resource now
includes the appended entry bytes because it is computed from the final
`encoded_bytes`.

`emit_asm_text` prints the entry strategy/from as a comment next to the
`resource__use` call. This is the fastest way to debug a suspicious seam.

---

## 11. Worked example

Script:

```rust
script.play_range(a, 0, 10);       // frames  1.. 10
script.play_range(a, 10, 65);      // frames 11.. 75
script.repeat_until(Condition::LoadComplete, |body| {
    body.play_range(a, 10, 65);    // frames 11.. 75, rewound
});
script.play_range(a, 75, 25);      // frames 76..100
```

Resolver:

1. `play_range(a, 0, 10)` from `Boot`, offset 0 → `Sequential`.
   Visible becomes `a@10`.
2. `play_range(a, 10, 65)` from `a@10` → `frame == offset` →
   `Sequential`. Visible becomes `a@75`.
3. `RepeatUntil`:
   - `prelude`: resolve one pass from `a@75`. The first playback is
     `play_range(a, 10, 65)` from `a@75`; `75 != 10` → `Entry(E(a, 10,
     from a@75))`. The pass terminal is `a@75`.
   - `body`: resolve the same pass from `a@75` again. It resolves to the same
     entry key; this is a second site, not an ambiguous site, so it is allowed
     and shares the generated entry record.
4. `play_range(a, 75, 25)` from the loop terminal `a@75` → `frame == offset` →
   `Sequential`.

For `E(a, offset 10, from a@75)`:

- target input `S10`, target output `S11`,
- A = `bridge(S75 -> S10) + native frame 11 + GOTO(a, frame_offsets[11])`,
- B = `bridge(S75 -> S11) + GOTO(a, frame_offsets[11])`,
- pick the smaller; report the choice.

Emitted loop:

```
play 11..75  (prelude, sequential)
check load_complete
beq done
loop:
  play entry(75 -> 11) + 12..75   (count 65)
  check load_complete
  beq done
  jmp loop
done:
play 76..100 (sequential from S75)
```

If the load completes before the loop starts or during the first pass, the
script still finishes the current pass at `S75` and then plays `76..100`
sequentially. No entry is used at `75 -> 76`.

Layout:

- native offsets for frames 1..100 are computed at registration;
- `E(a,10,a@75)` is appended after native frame 100;
- sectors/slots grow by the entry record;
- `allocate_slots` assigns destinations from the final sizes;
- the emitter fills in `frame_offsets[10]` for the sequential play, the entry
  offset for the rewind, and `frame_offsets[75]` for frame 76.

---

## 12. Implementation order

Do the work in this order. Each milestone leaves the tree building and the
existing tests meaningful.

### M1 — Evaluator groundwork

- Add `EvalOptions`, `evaluate_with_options`, `evaluate_records`,
  `evaluate_records_from`, `EvalError`.
- Remove unconditional `println!` from the evaluator path (keep it behind
  `options.log`).
- Add `SET_BORDER_COLOR`; capture `palette`/`border` in `State`; expose
  `CharSet` glyph accessors.
- `State::default()` plus the evaluator define `S0`; make that explicit and
  test it.
- Done when `evaluate_records` reconstructs `screen`, `charset`, `palette` and
  `border`, `evaluate_records_from` can start anywhere, and unknown commands
  return an error instead of panicking.

### M2 — `GOTO` command

- Add `GOTO = 45`, `Command::Goto`, `src/c64-encoder/src/command/goto.rs`.
- Add `src/c64-encoder/src/command/modules/goto.rs` and register it in
  `all_decoder_modules()`.
- Add a `FrameBuilder::goto(resource, offset)` helper.
- Done when a hand-built record `[GOTO]` points `CURRENT_PTR` at the target and
  the generated dispatcher includes `goto__process`.

### M3 — Resource layout and registration

- Add `FrameState`, `FrameLayout`, `FrameSource`, `EntryRecord`, `EntryKey`,
  `Predecessor`, `BridgeStrategy` in `sequence/resources.rs`.
- Change `DiskResource` to carry `frame_source: Option<FrameSource>`.
- Registration parses records, computes `frame_offsets`, evaluates `states`, and
  keeps the opaque fallback.
- `add_encoded_frames` builds a structured source directly.
- Done when native offsets are correct for a multi-frame resource and
  `play_range(..., o, ...)` can resolve `frame_offsets[o]`.

### M4 — Resolver and model

- Add `EntryMode`, new fields on `PlayFrames`/`StreamPart`, `prelude` on loops.
- Implement `resolve_entries` / `resolve_steps` / `assign` as in section 6.4.
- Traverse `prelude` in `allocate_slots_in_steps`, `report::walk_steps` and the
  emitter validator.
- Done when the motivating script produces the expected prelude/body entry
  modes, and resolving a reused site returns `AmbiguousEntry`.

### M5 — Bridge generator

- Move the three `choose_best_*` helpers into `c64-encoder`.
- Implement `build_bridge`, `used_slots`, `append_palette_delta`,
  `build_absolute_entry`.
- Unit-test both bridge orders, the unsafe case, palette/border deltas and the
  absolute record.
- Done when a forced A/B bridge can be round-tripped through
  `evaluate_records` from the source state and yields the target state.

### M6 — Finalization and entry generation

- Add `finalize_resources`, `frame_range_by_id`, `finalized`.
- Generate A/B/absolute records in `BTreeSet<EntryKey>` order, append them,
  update `encoded_bytes`/`slot_count`, and build `EntryReport`s.
- Add the new `PlanError` variants.
- Done when finalization of the motivating script produces one entry record at
  the expected offset and the record ends with the correct `GOTO`.

### M7 — Emitter and the frame-index fix

- Add `frame_offset` / `entry_offset` / `entry_strategy` to `ResourcePlan`.
- Use them in `PlayFrames`, `StreamPart` entry and `StreamPart` rewind.
- Emit `prelude` for both loop kinds.
- Done when `play_range(a, 10, 5)` points at frame 11's byte offset and a loop
  emits the prelude once and the body repeatedly.

### M8 — `IntroBuilder` pipeline

- Reorder `IntroBuilder::script` as in section 7.4.
- Change `build_resources` to take `&MasterPlanner`.
- Ensure `IntroBuild` exposes the final plan/sequence for tests and reporting.
- Done when the facade builds the motivating intro and `plan.entries` is
  populated.

### M9 — `StreamPart` correctness

- Resolve `entry`/`rewind_entry`.
- Emit the entry offset for the first pass and every rewind.
- Add the `frames` validation.
- Done when a rewind shows a clean frame 1 instead of a blend, and the existing
  stream lifetime tests still pass (with well-formed record fixtures).

### M10 — Report, tests, disk verification

- Add the entry report/table and `emit_asm_text` annotations.
- Finish the build/CPU/disk tests below.
- Run `cargo test` for `c64-encoder`, `cube-encoder`, and the workspace.
- Build the example intro and inspect seams under VICE without warp.

---

## 13. Test plan

### 13.1 Build-time tests

1. Resolver: the motivating script yields:
   - `play_range(a, 0, 10)` → `Sequential`,
   - `play_range(a, 10, 65)` → `Sequential`,
   - the repeat's `prelude` first play → `Entry(a, 10, from a@75)`,
   - the repeat's `body` first play → `Entry(a, 10, from a@75)`,
   - `play_range(a, 75, 25)` → `Sequential`.
2. Peeling: `RepeatCount(1)` leaves `body` empty; `RepeatCount(0)` leaves both
   empty; `RepeatUntil` always has a `prelude` and a `body`.
3. Ambiguity: construct a raw sequence where the same `PlayFrames` step is
   resolved twice (e.g. reuse a step by clone with an already assigned entry) and
   assert `PlanError::AmbiguousEntry`.
4. Frame-index playback: `play_range(a, 10, 5)` resolves to
   `frame_offsets[10]`, not `10`.
5. Entry offsets: `entry_offset` points inside the target's appended arena;
   `frame_offsets` are unchanged by appending entries.
6. `GOTO`: every entry record has exactly one `GOTO`, it is last, and its target
   is `frame_offsets[offset + 1]`.
7. Strategies: with `InputAligned`, only A is generated; with `OutputAligned`,
   only B; with `Auto`, the smaller is chosen and A wins ties.
8. Unsafe bridge: an edge with a changed charset slot visible in both candidate
   screens fails with `UnsafeEntry` when absolute is disabled, and produces an
   `Absolute` entry when enabled.
9. Size overflow: an entry record larger than `slot_size` fails with
   `OutOfMemory` naming the edge.
10. Opaque resource: `play_range(opaque, 1, 1)` and a transition involving an
    opaque resource fail with `MissingFrameLayout`.
11. Slot planning: final entry bytes change `slot_count` and
    `allocate_slots` still succeeds/fails deterministically.
12. Existing `sequence/tests.rs`, `intro.rs` tests and `scripted_runtime.rs`
    pass after fixture updates. In particular, `intro.rs`'s
    `script_spells_out_load_play_repeat_until_loaded` compares whole
    `SequenceStep` values; update it for the new `entry` field and assert the
    loop's `prelude`/`body` and their `EntryMode`s instead of the old single
    `body`. Facade tests that only inspect `build.plan` need no changes when
    the resource is opaque and played at offset 0.

### 13.2 CPU runtime tests

Use the existing `mos6502` harness in `src/c64-encoder/tests/scripted_runtime.rs`.
Fixtures should now use real records, for example a small helper that builds
`n` records with a full `UpdateTextModeScreen` and a full `UpdateCharset`
sequence so the expected screen/charset is easy to compute.

13. **GOTO primitive.** Build a resource with records `[frame1][frame2]`.
    Point `CURRENT_PTR` at a hand-written record `[GOTO(resource,
    frame_offsets[1])]`; run `engine__frame__process`; assert `CURRENT_PTR`
    equals `frame_offsets[1]` and `COMMANDS_LEFT` reached zero.
14. **Seam state.** Play native 1..3; then play an entry from `S3` back to frame
    2; then play 2..5. Compare the emulated `$3000` screen and `$2800` charset
    after every frame boundary with `plan`/evaluator states. There must be no
    blended frame.
15. **Strategy A and B.** Force each strategy for the same edge and assert both
    produce `S[o+1]` after one `play_n` call, with the expected `CURRENT_PTR`
    resume offset.
16. **Loop.** Run the peeled `RepeatUntil` loop with the stub condition; assert
    the visible state sequence equals a fully unrolled sequential run of the
    same passes.
17. **StreamPart rewind.** A two-frame replay budget plays frame 1, frame 2,
    rewind entry, frame 2, ... and exits after a completed pass. Assert the
    rewind `CURRENT_PTR` equals the entry offset, not 0.
18. **Cross-resource.** Resource B's entry bridges from A's last state; only B
    is resident when the entry runs. Assert the screen is B's target state.
19. **Refresh budget.** Count refresh waits/frame-process calls; an entry record
    consumes exactly one frame budget (no extra wait).
20. **Palette/border.** Force a transition whose source and target palettes
    differ; assert `$D020`/`$D021`/colour RAM match the target state after the
    entry.

### 13.3 Disk and VICE

21. Build the motivating intro and play it without warp. Inspect:
    - the first loop seam (`75 -> 11`),
    - a range jump (`10 -> 76` if added to the script),
    - a `StreamPart` rewind.
    No frame may show a blend or a flash.
22. Inspect the mastered disk: the entry bytes are in the target resource's
    sectors, and the resource table's payload length includes them.
23. Run the existing debug border trace on the seam to confirm the entry record
    is decoded in one refresh budget.

---

## 14. Risks and mitigations

- **Charset visibility in arbitrary bridges.** This is the main source of extra
  bytes. The two-order check plus absolute fallback covers it. The absolute
  record is large (full charset + full screen), so it may push a resource over a
  slot/sector boundary. Fail with a clear error and let the author split the
  resource.
- **Peeling code size.** Duplicating a loop body duplicates its control
  skeleton, not its frames. It is measurable but small. If it ever matters,
  duplicate only the first playback and keep the rest shared; do not add a
  runtime dispatcher.
- **Transition sector growth.** An entry can push a resource into another
  sector or slot. Finalization re-checks `slot_count`; `build()` re-checks the
  sector count and reports the resource name.
- **Evaluator completeness.** The silent evaluator must cover every command an
  explicit frame may contain. Missing commands become `PlanError::Evaluation`,
  not a panic. Border/palette/ranged charset updates are required for bridges.
- **Partial-act resources.** `states[0]` is boot. Resources that start mid-act
  must be self-contained or register an explicit input state (section 3.2).
  This is the most likely source of wrong bridges for imported content.
- **Opaque test fixtures.** Synthetic fixtures cannot support offsets or
  transitions. Keep them for sequential planner tests, and convert runtime
  fixtures to well-formed records.
- **Multiple site reuse.** The resolver fails hard rather than guessing. A
  future branching construct must clone the site or be rejected.
- **Music/loader interplay.** An entry is normal decode work; it does not start
  or wait for a load. `StreamPart`/`RepeatUntil` seams are handled by the
  rewind/back-edge entries, and each pass still finishes before switching.

---

## 15. File-by-file change list

- `src/c64-encoder/src/command/mod.rs`
  - add `GOTO = 45`, `Command::Goto`, `all_decoder_modules()` registration.
- `src/c64-encoder/src/command/goto.rs` (new)
  - `GotoFrame` encoder (3-byte payload).
- `src/c64-encoder/src/command/modules/goto.rs` (new)
  - `goto__process` as in section 4.2.
- `src/c64-encoder/src/builder/frame.rs`
  - `goto(...)` helper; optional assertion that `GOTO` is last.
- `src/c64-encoder/src/evaluator/mod.rs`, `evaluator/state.rs`
  - quiet/fallible evaluation, `SET_BORDER_COLOR`, palette/border capture,
    glyph accessors, `evaluate_records`.
- `src/c64-encoder/src/encoder/transition.rs` (new)
  - moved `choose_best_*`, `build_bridge`, `used_slots`,
    `append_palette_delta`, `build_absolute_entry`.
- `src/c64-encoder/src/encoder/mod.rs`
  - declare `transition`.
- `src/c64-encoder/src/sequence/resources.rs`
  - `FrameState`, `FrameLayout`, `FrameSource`, `EntryRecord`, `EntryKey`,
    `Predecessor`, `BridgeStrategy`; `DiskResource.frame_source`.
- `src/c64-encoder/src/sequence/model.rs`
  - `EntryMode`, new `PlayFrames`/`StreamPart` fields, loop `prelude`.
- `src/c64-encoder/src/sequence/plan.rs`
  - registration/layout parsing, `frame_range_by_id`,
    `finalize_resources`, entry generation, new errors, `frame_offset`/
    `entry_offset`/`entry_strategy`, `EntryReport`, prelude traversal.
- `src/c64-encoder/src/sequence/report.rs`
  - prelude traversal; entry report/table.
- `src/c64-encoder/src/sequence/emit.rs`
  - entry offsets, prelude emission, `StreamPart` entry/rewind,
    `emit_asm_text` annotations, validation.
- `src/c64-encoder/src/intro.rs`
  - reorder `script()`; `build_resources` takes `&MasterPlanner`.
- `src/cube-encoder/src/lib.rs`
  - use the moved bridge helpers.
- `src/c64-encoder/src/sequence/tests.rs`
  - resolver/peeling/entry/offset/error tests.
- `src/c64-encoder/tests/scripted_runtime.rs`
  - GOTO, seam, strategy, loop, stream rewind, cross-resource, refresh,
    palette/border tests; replace filler-byte fixtures with real records where
    offsets/transitions are involved.
- `src/c64-encoder/src/intro.rs` tests
  - facade pipeline/entry report tests.

---

## 16. Invariants checklist

Use this list when reviewing the implementation.

- [ ] `play_range.offset` is a 0-based frame offset everywhere; no byte offset
      is ever passed as a frame offset or vice versa.
- [ ] `frame_offsets` has `frame_count + 1` entries; index `o` is frame `o+1`;
      the last entry is the native payload length.
- [ ] A transition rendering frame `o+1` resumes at `frame_offsets[o+1]`.
- [ ] A `GOTO` is the last command in its record and never appears in a native
      record.
- [ ] `engine__frame__process` advances 2 bytes before dispatching; `GOTO`
      payload offsets are 1..3.
- [ ] Native frame offsets do not change when entries are appended.
- [ ] Every resolved `EntryMode::Entry` has a generated entry record; every
      generated entry record is reachable from at least one resolved site.
- [ ] No emitted site has more than one predecessor; no runtime dispatcher
      exists.
- [ ] Charset writes precede screen writes unless the screen-first order is the
      only safe one, and the changed-slot check uses the screen visible while
      that ordering runs.
- [ ] A bridge establishes the entire charset state of its target, not only the
      slots visible in the target screen.
- [ ] Palette and border are part of the bridge, and `SET_PALETTE4`'s border
      side effect is accounted for.
- [ ] A transition record consumes exactly one frame budget.
- [ ] `RepeatCount`/`RepeatUntil` emit their `prelude` exactly once.
- [ ] `StreamPart` uses its entry on the first pass and its rewind entry on every
      rewind.
- [ ] Finalization re-checks total slots and sectors; no panic on overflow.
- [ ] Opaque resources are rejected with a clear error when a layout is needed.

---

## 17. Implementation notes and deviations

These are the places where the implementation intentionally differs from the
sketch above, or where the code is more specific than the design.

- **`add_encoded_frames` still goes through `add_frame_resource`.**
  `EncodedFrames` frames are concatenated into one payload as
  `FrameBuilder::frame_record_bytes()` and then parsed by the same registration
  path as every other frame resource. This keeps one definition of frame-offset
  and state computation and makes opaque fallback uniform. The design's
  "structured source directly" was an optimisation, not a semantic difference.
- **`charset_commands` chooses the smaller spelling.** `build_bridge` emits
  either indexed `UPDATE_CHARS_U16` packets or ranged
  `UPDATE_CHARS_RANGED_U16` runs over consecutive changed slots, whichever is
  smaller, always splitting at 255 glyphs. `build_absolute_entry` deliberately
  emits the fixed `255 + 1` ranged pair because it must establish all 256
  glyphs regardless of which ones changed.
- **`evaluate_records` takes `&[Vec<u8>]`.** `split_frame_records` returns
  record byte vectors, so registration can keep the parsed records for entry
  generation and strategy selection without re-splitting the payload.
- **Errors are typed, not strings.** `EvalError` covers truncation, unknown
  opcodes, oversized writes, invalid RLE masks and block payloads, and a `GOTO`
  inside a native record. `PlanError::Evaluation` wraps those messages during
  registration.
- **`ResourcePlan.entries: Vec<EntryReport>` is populated by `build()`, not
  `finalize_resources()`.** Finalization appends the records and records their
  offsets on each `FrameSource`; `build()` walks the resources in id order and
  turns them into stable reports. This keeps report ordering deterministic.
- **`FrameBuilder::goto(resource, offset)` exists but is not used by native
  frames.** Generated entry records call the encoder directly so the `GOTO` can
  be appended after the optional native frame bytes. The helper is available
  for hand-written test fixtures.
- **`emit_asm_text` annotates entry sites.** A `PlayFrames` with
  `EntryMode::Entry` prints the predecessor and resolved entry offset; a
  `StreamPart` rewind prints its rewind entry offset. The executed instruction
  stream is unchanged.
- **Loop bodies are checked for state stability.** `RepeatCount` and
  `RepeatUntil` compare the abstract state after the first pass with the state
  after a later pass and return `PlanError::InvalidResource` instead of silently
  generating an edge whose predecessor varies.
- **Loop backs to offset 0 are data-dependent, not automatically unsafe.** The
  input-aligned bridge targets `S[0]`, which is the decoder's blank boot state,
  and then replays native frame 1. A changed glyph is therefore only unsafe if
  it is visible in the blank screen (`slot 0`) as well as in the predecessor, or
  if frame 1 itself changes a slot visible in `S[0]`. Ordinary glyph animation
  that never touches slot 0 can usually loop safely; a font swap that also
  changes slot 0 needs the absolute opt-in.
- **`IntroBuilder::allow_absolute_entry(bool)` is a façade convenience.**
  It sets `MasterPlannerConfig::allow_absolute_entry` without requiring callers
  to construct the full config. The `builder` example uses it because its act
  replays from the last frame back to frame 1 and changes slot 0.
- **Full-screen writes use the configured screen endpoint.** The absolute entry's
  `UPDATE_TEXT_MODE_SCREEN` exposed a stale hard-coded end address (`$C3E8`) in
  the decoder. That matched an old `$C000` test fixture but not the engine's
  `$3000` screen, so an absolute entry wrote far past screen memory and destroyed
  the loader state and frame payload. The decoder now compares against
  `SCREEN_CHARS_END` from the address map, and the CPU test uses a `$3000` screen
  with a sentinel immediately after the 1000 visible cells.
- **Test coverage.** The build-time matrix in section 13.1 is implemented in
  `sequence/tests.rs`, and the `GOTO` primitive has a CPU test in
  `tests/scripted_runtime.rs`. `intro.rs` adds façade-level tests for the
  absolute opt-in and for the `UnsafeEntry` failure when it is disabled. The
  full seam/loop/stream CPU tests and the VICE disk inspection in section
  13.2/13.3 remain manual verification: they need a built example intro and a
  real disk image, which this change does not add to the repository.
