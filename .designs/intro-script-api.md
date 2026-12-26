# Clean intro-script API with a short user example — Proposal

## 1. Goal

Make the user-facing intro file contain only: encode the acts, declare resources, script playback, and write the disk. Everything else — planner defaults, numeric resource IDs, slot allocation, emitter internals, engine module assembly, validation, report annotation, and mastering order — becomes reusable hidden machinery.

The low-level `c64_encoder::sequence` API remains available as an advanced escape hatch; it is no longer what an intro author must learn.

## 2. Current situation (research findings)

- The reusable API today is the lower-level `c64_encoder::sequence` surface re-exported by `src/c64-encoder/src/sequence/mod.rs:10-14`. It exposes `MasterPlanner`, `MasterPlannerConfig`, `ResourcePlan`, `ResourceId`, `Sequence`, `SequenceStep`, `SequenceEmitter`, reports, and raw disk/slot types.
- `src/builder` is binary-only (`src/builder/Cargo.toml:19-21`; no `src/builder/src/lib.rs`). `IntroBuild`, `build_intro()`, and `intro_application()` are `pub` only inside the binary, so they are not reusable.
- The actual composition is private boilerplate in `src/builder/src/applications/intro.rs`:
  - `build_plan` manually calls `MasterPlanner::with_defaults()` and `add_demo_resources()` (`:73-82`).
  - Parts are rediscovered by string prefixes `act1_p` / `act2_p` (`:90-110`).
  - `append_parts` manually interleaves `load`, `wait_loaded`, `stream_part`, `recycle`, and `play` (`:112-129`).
  - `build_application` hand-builds four assembler modules, copies constants, installs `add_engine()`, validates, and generates (`:131-184`).
  - `plan.allocate_slots(&sequence)` is a separate manual step (`:43-46`).
  - Errors are converted to panics with `.expect()` (`:46,74-81,132-134`).
- `build_intro_from_demos` prints raw reports but never calls `annotate_timing` (`:56-68`; see `plan.rs:597-604`).
- Disk mastering order is fragile: `package_dev()` must call `write_master_ranges` before `disk.add_bytes` (`src/builder/src/main.rs:60-75`; `src/c64/src/create_disk.rs:34-39`).
- The documented `ResourceBuilder` example at `.designs/scripted-sequence.md:142,919-932` is stale: the real `ResourceBuilder` in `src/c64-encoder/src/command/modules/resource.rs:19-28` is an assembler-address helper, and config field names differ (`throughput_bytes_per_second`, not `throughput_bps`).

## 3. Proposed public façade

Add a new high-level module in `c64-encoder`, e.g. `c64_encoder::intro`. Keep `c64_encoder::sequence` unchanged for advanced users.

Core types (conceptual; exact visibility/naming to be finalized during implementation):

```rust
pub trait ResourceKey: Clone + Ord + Display {} // blanket impl

pub struct Intro;                 // entry point
pub struct IntroBuilder<K>;       // keyed resources + config + script closure
pub struct IntroResources<K>;     // key -> opaque handles
pub struct IntroScript;           // wraps Sequence internally
pub struct FrameResource;         // Copy; one whole act: hidden ResourceId + frame count
pub struct Blob;                  // Copy; carries hidden ResourceId
pub struct IntroBuild;            // PRG + plan + reports; private fields
pub struct IntroConfig;           // defaults hide MasterPlannerConfig
pub enum IntroError { ... }       // PlanError / EmitError / AssemblerError / io::Error

pub enum ResourceMode {
    BlackWhite,             // single-colour, cutoff at 127
    BlackWhiteBayer2x2,     // single-colour, 2x2 ordered dithering
    BlackWhiteBayer4x4,     // single-colour, 4x4 ordered dithering
    BlackWhiteNewsprint(NewsprintRotation, NewsprintThickness), // single-colour, rotated 2/3/4 px newsprint line screen
    Multicolor(Palette4),             // multicolour text quantized against the playback palette
    MulticolorBayer2x2(Palette4),     // multicolour text, 2x2 ordered dithering against the palette
    MulticolorBayer4x4(Palette4),     // multicolour text, 4x4 ordered dithering against the palette
}

pub enum NewsprintRotation {
    Deg0,
    Deg45,
    Deg90,
    Deg135,
    Deg180,
    Deg225,
    Deg270,
    Deg315,
}

pub enum NewsprintThickness {
    TwoPixels,
    ThreePixels,
    FourPixels,
}
```

API shape:

```rust
impl Intro {
    pub fn new<K: ResourceKey>(entry_label: impl Into<String>) -> IntroBuilder<K>;
}

impl<K: ResourceKey> IntroBuilder<K> {
    pub fn drive_ready_refreshes(self, refreshes: u8) -> Self;

    // One call per rendered frame directory, e.g. "resources/render/001/".
    // Encoding happens after the script is known. Single-colour modes accept
    // 320x200 or 160x100; multicolour modes require 160x100.
    pub fn resource(self, key: K, path: impl AsRef<Path>, mode: ResourceMode) -> Self;

    // Explicit resource definitions for non-demo data.
    pub fn frames(
        self,
        key: K,
        act: u32,
        first: u16,
        last: u16,
        bytes: Vec<u8>,
    ) -> Self;
    pub fn blob(self, key: K, bytes: Vec<u8>) -> Self;

    // Advanced escape hatch; not used by the example.
    pub fn planner_config(self, config: MasterPlannerConfig) -> Self;

    pub fn script<F>(self, script: F) -> Result<IntroBuild, IntroError>
    where
        F: FnOnce(&IntroResources<K>, &mut IntroScript) -> Result<(), IntroError>;

    // Optional DOS files besides the intro PRG. Defaults to none, matching the
    // current working-tree direction where extra PRGs were removed from package_dev.
    pub fn extra_prg(self, name: impl Into<String>, bytes: Vec<u8>) -> Self;

    // Runtime engine debug instrumentation and optional playback PNG export.
    pub fn enable_debug(self) -> Self;
    pub fn debug_export(self, path: impl AsRef<Path>) -> Self;
}

impl<K: ResourceKey> IntroResources<K> {
    pub fn get(&self, key: impl Borrow<K>) -> Result<FrameResource, IntroError>;
    pub fn blob(&self, key: impl Borrow<K>) -> Result<Blob, IntroError>;
}

impl IntroScript {
    // Init and End are appended by IntroBuilder; no user call needed.
    // Methods borrow the builder so the closure reads as ordinary statements.
    pub fn wait_refreshes(&mut self, refreshes: u8) -> &mut Self;
    pub fn load<H: Handle>(&mut self, resource: H) -> &mut Self;
    pub fn wait_loaded(&mut self) -> &mut Self;

    // Frame resources carry screen/charset updates only; the script owns the
    // palette and VIC-II mode. Top-level only, like load/wait_loaded.
    pub fn palette(&mut self, background: Color, foreground: Color) -> &mut Self;
    pub fn palette_multicolor(&mut self, palette: Palette4) -> &mut Self;

    // One `play` covers the whole registered resource. FrameResource carries
    // its own frame count; no plan.frames(name) call and no part iteration.
    pub fn play(&mut self, resource: FrameResource) -> &mut Self;
    pub fn play_range(&mut self, resource: FrameResource, offset: u16, count: u16) -> &mut Self;

    // Deferred: Goto/Label support is described in intro-loop-goto.md and is
    // deliberately not implemented by this API.
    // pub fn label(&mut self, name: impl Into<String>) -> &mut Self;
    // pub fn goto(&mut self, name: impl Into<String>) -> &mut Self;

    pub fn repeat_count<F>(&mut self, count: u16, body: F) -> &mut Self;
    pub fn repeat_until<F>(&mut self, condition: Condition, body: F) -> &mut Self;
}

impl IntroBuild {
    pub fn prg(&self) -> &[u8];
    pub fn report_markdown(&mut self) -> String; // annotate_timing + formatter
    pub fn plan_hash(&self) -> u64;

    // Hides write_master_ranges-before-add_bytes and disk init/flush.
    pub fn write_disk(
        self,
        path: &Path,
        disk_name: &str,
        disk_id: &[u8],
        prg_name: &str,
    ) -> Result<(), IntroError>;
}
```

`FrameResource` and `Blob` are opaque handles: `ResourceId` stays private, and the runtime table is unchanged at 7 bytes/resource (`track`, `start_sector`, `sector_count`, `dest_lo`, `dest_hi`, `payload_lo`, `payload_hi`). A registered act produces exactly one row even when its frames need several consecutive 4 KiB slots. Resource `name` remains build-time diagnostic/symbol data only.

## 4. Short example file

The user file should look roughly like this:

```rust
use c64_colors::colors::Color;
use c64_encoder::intro::{Condition, Intro, IntroError, ResourceMode};
use std::{fmt, path::Path};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Resource {
    Act1,
    Act2,
}

impl fmt::Display for Resource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Resource::Act1 => write!(f, "act1"),
            Resource::Act2 => write!(f, "act2"),
        }
    }
}

fn main() -> Result<(), IntroError> {
    // The same palette feeds the multicolour resource's build-time quantization
    // and the runtime VIC-II mode switch.
    let greyscale = Palette4 {
        colors: [Color::Black, Color::DarkGrey, Color::LightGrey, Color::White],
    };
    let intro = Intro::new("intro_main")
        .drive_ready_refreshes(20)
        .resource(Resource::Act1, "resources/render/001/", ResourceMode::BlackWhiteBayer2x2)
        .resource(Resource::Act2, "resources/render/002/", ResourceMode::MulticolorBayer2x2(greyscale))
        .script(|resources, script| {
            let act1 = resources.get(Resource::Act1)?;
            let act2 = resources.get(Resource::Act2)?;

            script.load(act1);
            script.wait_loaded();

            script.load(act2);
            script.palette(Color::Black, Color::White);
            script.repeat_until(Condition::LoadComplete, |body| {
                body.play(act1);
            });
            script.palette_multicolor(greyscale);
            script.play(act2);
            Ok(())
        })?;

    intro.write_disk(
        Path::new("development.D64"),
        "development",
        b"FYR",
        "intro",
    )
}
```

`repeat_until(LoadComplete, ...)` is a post-check loop: it always plays one complete pass before checking the load result, and every loop body is a complete pass. A load that finishes before the loop starts, or during a pass, therefore switches only at a pass boundary. The loop owns the final load-result check, including the abort path on error, so no second `wait_loaded()` is needed. The author sees only whole resources; the façade allocates consecutive frame slots and emits ordinary 6502 for the loop.

### Script debug PNG export

`.enable_debug()` keeps its existing role of selecting the runtime engine's trace instrumentation. Adding `.debug_export(directory)` requests a numbered PNG sequence of the script's displayed frames on disk; export is active only when `.enable_debug()` is also selected, so a release build can leave the path in place without producing debug artifacts. No PNG is written while the script is built: `write_disk(...)` creates the directory and writes `0000.png`, `0001.png`, … once the disk and build report have been produced. Any filesystem or encoder error is returned as `IntroError::Io`.

Each exported frame is the evaluator `State` after the record's commands complete, rendered as the same `320×200` screen plus right-hand charset panel used by the frame encoder. Screen and charset glyph pixels use the active text palette: `palette(background, foreground)` renders single-colour bitmaps with that background/foreground pair, and `palette_multicolor(palette)` renders each double-width two-bit pixel pair as `palette[0..3]` (background, colour 1, colour 2, foreground). Before any palette step the debug image falls back to white on black; palette changes affect subsequent frames. The panel marks glyphs written by that frame in red, glyphs referenced by the visible screen in green, and glyphs that are both new and used in yellow; those status borders stay independent of the active palette. Playback follows the resolved script rather than replaying the authored body: palette steps update the current state before subsequent frames, and generated transition records are decoded through their bridge commands and final `GOTO`, so cross-resource entries and replays export the actual target frames. Counted loops expand exactly `count` times. A wait-condition loop (`repeat_until`, including `StreamPart` in the advanced API) has no build-time completion point and is expanded for two passes: one first pass (`prelude`) followed by one later pass (`body`).

Build-time rules keep the script flat: `load`, `wait_loaded`, `palette`, and `palette_multicolor` are only legal at the top level, and repeats (`repeat_count`/`repeat_until`) must not be nested. A body may contain only playback and refresh steps. The façade returns `IntroError::InvalidScript` for violations, and the low-level emitter validator rejects the same shapes.

Each `.resource(key, path, mode)` selects how that resource's frames are interpreted at build time. Input images are converted to greyscale with Rec. 601 luma when loaded. `BlackWhite` thresholds at 127; `BlackWhiteBayer2x2` and `BlackWhiteBayer4x4` use ordered Bayer dithering per 2x2 pixel block of the 320x200 output grid — the single-colour charset stores one bit per block, so the dither decision is made per block and all four of its pixels are set or left clear together. Single-colour modes accept 320x200 or 160x100 frames; 160x100 frames are box-rescaled to 320x200. `BlackWhiteNewsprint(rotation, thickness)` is a single-colour newsprint line screen using only luminance: pixels are compared against a threshold that is constant along lines rotated in 45° steps (`NewsprintRotation::Deg0` through `Deg315`; opposite angles share the same undirected lines) and ordered outward from the center of the 2 px, 3 px, or 4 px line pitch (`NewsprintThickness::TwoPixels`, `ThreePixels`, or `FourPixels`), so brighter luminance widens the lines toward both sides without introducing dots. `Multicolor`, `MulticolorBayer2x2`, and `MulticolorBayer4x4` carry a `Palette4` of the playback colours, require exactly 160x100 frames, and snap each pixel to the palette colour whose luminance is nearest; the Bayer threshold shifts that decision by up to half the luminance gap between the two neighbouring colours. Each source pixel becomes a 2x2 screen block, packed as four two-bit pixels per character row, and the dither is decided once per source pixel so the two raster rows of a block stay equal — the 1x2 charset encoding stores every other row and duplicates it. The mode enum controls only build-time encoding; `.palette(...)` and `.palette_multicolor(...)` control the runtime VIC-II mode explicitly, and `.play(...)` does not switch it automatically.

Rendered frame resources contain only screen and charset updates; they no longer embed palette commands. The palette is a separate script element:

- `palette(background, foreground)` selects single-colour text mode: `background` sets `$D020`/`$D021`, `foreground` fills all colour RAM with bit 3 clear, and `$D016` bit 4 (MCM) is cleared while other bits are preserved. It emits `lda`/`ldx`/`jsr engine__set_palette_single`.
- `palette_multicolor(palette)` selects multicolour text mode: `palette.colors[0..3]` are background, colour 1 and colour 2, written to `$D020`..`$D023`, and colour RAM is filled with `0x08 | foreground` (bit 3 marks each character as multicolour). The foreground (`colors[3]`) must be in 0..=7 (Black through Yellow); larger values are rejected at build time. It sets `$D016` bit 4 while preserving other bits and emits `lda`/`sta PALETTE_FOREGROUND`/`lda`/`ldx`/`ldy`/`jsr engine__set_palette_multicolor`.

Both palette calls are top-level only, change VIC-II state exactly where the script calls them, and are rejected inside loops or repeats. The builder uses black/white `palette(Black, White)` before the loading animation, `BlackWhite` for Loading, `BlackWhiteBayer2x2` for Act 1, and a greyscale `palette_multicolor(Black, DarkGrey, LightGrey, White)` before `MulticolorBayer2x2` Act 2. Pass the same `Palette4` value to the multicolour `.resource(...)` mode and to `palette_multicolor(...)` so the build-time quantization target matches the runtime VIC-II colours; the builder does not cross-check the two, the author keeps them in sync.

Loop placement stays in the same script closure. Counted and condition loops are already scriptable with `repeat_count` / `repeat_until`; hand-written `Label`/`Goto` support from `.designs/intro-loop-goto.md` remains deferred:

```rust
.script(|resources, script| {
    let loop_resource = resources.get("act2_loop")?;
    script.load(loop_resource);
    script.wait_loaded();
    script.play(loop_resource);
    script.repeat_count(3, |body| {
        body.play(loop_resource);
    });
    Ok(())
})
```

## 5. What moves behind the façade

| Current user-visible concern | Hidden by façade |
|---|---|
| `MasterPlanner::with_defaults`, `add_encoded_frames`, `build` | `.resource(...)` and `script()` |
| `MasterPlannerConfig`, regions, slot count/size, interleave | defaults; `.planner_config(...)` only if needed |
| `ResourceId = u8`, `plan.id(name)`, numeric literals | opaque `FrameResource`/`Blob` handles |
| `plan.frames(name)` | `FrameResource` carries its hidden frame count |
| Slot-sized parts and prefix filters `act1_p` / `act2_p` | removed: one act is one resource/load range |
| `SequenceStep::{Load,WaitLoaded,RepeatUntil,PlayFrames}` | `load`, `wait_loaded`, `play`, `repeat_until` statements written in `script()` |
| Per-frame `SetPalette4`/`SetBorderColor` stream commands | `palette(...)` / `palette_multicolor(...)` script steps; frame resources carry screen/charset updates only |
| `Sequence::init()` / `.end()` | added automatically |
| Consecutive slot allocation for a multi-slot resource | automatic before emission |
| `SequenceEmitter::emit` | internal |
| `ApplicationBuilder`, four modules, constants loop, `add_engine()` | internal |
| `engine_data` legacy placeholder | internal |
| mastering order + disk init/flush | `write_disk(...)` |
| `annotate_timing` + report table | `report_markdown()` |

## 6. Implementation sequence

1. Extract the private helpers from `src/builder/src/applications/intro.rs` into `src/c64-encoder/src/intro.rs` and return `IntroError` instead of panicking.
2. Register each encoded act as one resource with one load range; remove slot-sized part names from the façade.
3. Give the allocator the ability to reserve consecutive slots for one resource while keeping the 4 KiB slot layout internal.
4. Use a borrowing script builder so the author writes `load`, `play`, and `repeat_until` as ordinary statements.
5. Add `IntroBuild::report_markdown()`, `plan_hash()`, and `write_disk()` with raw regions mastered before DOS files.
6. Keep extra PRGs explicit via `.extra_prg(...)`; do not add any implicitly.
7. Update `.designs/scripted-sequence.md` and the builder example to match the façade.

## 7. Validation and tests

- A test asserts that each registered act becomes one resource and one 7-byte resource-table row, even when its frames need several consecutive slots.
- A test asserts the authored sequence uses `load`, `play`, and `repeat_until(LoadComplete, play)` rather than an opaque stream primitive.
- Tests for unknown resource names, duplicate names, invalid script order, unbalanced load/wait, program-size limit, and disk write errors all return `IntroError` instead of panicking.
- Debug-export tests verify deferred PNG writing during `write_disk`, the `320×200` screen plus new/used charset panel flags, active single-colour and multicolour palette rendering, generated entry `GOTO` playback, two-pass wait loops, counted-loop expansion, disabled-debug behavior, and `IntroError::Io` on export failures.
- A compile test keeps the example file short: no `MasterPlanner`, `ResourceId`, `SequenceStep`, `ApplicationBuilder`, or `ProgramGenerator` imports.
- A disk test verifies mastered ranges are written before DOS files and that `LOAD"INTRO",8,1` + `RUN` still works from `mk.sh`.
- Full no-warp VICE proof through the real launcher path remains the final acceptance gate; do not push.

## 8. Non-goals

- No runtime bytecode/interpreter. `IntroScript` still lowers to `SequenceStep` and then to ordinary 6502 assembly.
- No `ResourceKind`; resource names remain build-time only.
- No change to the regular loader, CIA2 ownership, raster IRQ hook, or memory map.
- No automatic decision about which extra PRGs belong on the disk; that stays explicit via `.extra_prg(...)`.
- No author-facing `stream_parts(...)`, `stream(...)`, `part(...)`, or `parts(...)` helpers: they hide when loads start, what replays during them, and where loops belong. The author writes those steps in `script()`.
- The low-level `sequence` API keeps `StreamPart` as an advanced primitive; the façade does not use it.
