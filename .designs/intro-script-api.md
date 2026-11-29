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
pub struct Intro;             // entry point
pub struct IntroBuilder;      // resources + config + script closure
pub struct IntroResources;    // name -> opaque handles
pub struct IntroScript;       // wraps Sequence internally
pub struct Part;              // Copy; carries hidden ResourceId + frame count
pub struct Blob;              // Copy; carries hidden ResourceId
pub struct IntroBuild;        // PRG + plan + reports; private fields
pub struct IntroConfig;       // defaults hide MasterPlannerConfig
pub enum IntroError { ... }   // PlanError / EmitError / AssemblerError / io::Error
```

API shape:

```rust
impl Intro {
    pub fn new(entry_label: impl Into<String>) -> IntroBuilder;
}

impl IntroBuilder {
    pub fn drive_ready_refreshes(self, refreshes: u8) -> Self;

    // One call per demo; maps to MasterPlanner::add_demo_resources.
    pub fn demo(self, name: impl Into<String>, demo: &DemoBuilder) -> Self;

    // Explicit resource definitions for non-demo data.
    pub fn frames(
        self,
        name: impl Into<String>,
        act: u32,
        first: u16,
        last: u16,
        bytes: Vec<u8>,
    ) -> Self;
    pub fn blob(self, name: impl Into<String>, bytes: Vec<u8>) -> Self;

    // Advanced escape hatch; not used by the example.
    pub fn planner_config(self, config: MasterPlannerConfig) -> Self;

    pub fn script<F>(self, script: F) -> Result<IntroBuild, IntroError>
    where
        F: FnOnce(&IntroResources, IntroScript) -> Result<IntroScript, IntroError>;

    // Optional DOS files besides the intro PRG. Defaults to none, matching the
    // current working-tree direction where extra PRGs were removed from package_dev.
    pub fn extra_prg(self, name: impl Into<String>, bytes: Vec<u8>) -> Self;
}

impl IntroResources {
    pub fn part(&self, name: &str) -> Result<Part, IntroError>;
    pub fn blob(&self, name: &str) -> Result<Blob, IntroError>;

    // Parts registered by demo name, in registration order; no prefix parsing.
    pub fn parts(&self, demo_names: &[&str]) -> Result<Vec<Part>, IntroError>;
}

impl IntroScript {
    // Init and End are appended by IntroBuilder; no user call needed.
    pub fn wait_refreshes(self, refreshes: u8) -> Self;
    pub fn load<H: Handle>(self, resource: H) -> Self;
    pub fn wait_loaded(self) -> Self;

    // Part carries its own frame count; no plan.frames(name) call.
    pub fn play(self, part: Part) -> Self;
    pub fn play_range(self, part: Part, offset: u16, count: u16) -> Self;

    // High-level interleave: first load + wait, stream the rest with automatic
    // Recycle of the previous part, then play the final part.
    pub fn stream_parts(self, parts: &[Part]) -> Self;

    // Lower-level handle-based form; still recycles `previous` automatically.
    pub fn stream(self, next: Part, previous: Part) -> Self;

    // Deferred: Goto/Label support is described in intro-loop-goto.md and is
    // deliberately not implemented by this API.
    // pub fn label(self, name: impl Into<String>) -> Self;
    // pub fn goto(self, name: impl Into<String>) -> Self;

    pub fn repeat_count<F>(self, count: u16, body: F) -> Self;
    pub fn repeat_until<F>(self, condition: Condition, body: F) -> Self;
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

`Part` and `Blob` should be opaque handles: `ResourceId` stays private, and the runtime table is unchanged at 7 bytes/resource (`track`, `start_sector`, `sector_count`, `dest_lo`, `dest_hi`, `payload_lo`, `payload_hi`). Resource `name` remains build-time diagnostic/symbol data only.

## 4. Short example file

The user file should look roughly like this:

```rust
use c64_encoder::intro::{Intro, IntroError};
use cube_encoder::encode_act_demo;
use std::path::Path;

fn main() -> Result<(), IntroError> {
    let act1 = encode_act_demo(1, 100);
    let act2 = encode_act_demo(2, 100);

    let intro = Intro::new("intro_main")
        .drive_ready_refreshes(20)
        .demo("act1", &act1.demo)
        .demo("act2", &act2.demo)
        .script(|resources, script| {
            let parts = resources.parts(&["act1", "act2"])?;
            Ok(script.stream_parts(&parts))
        })?;

    intro.write_disk(
        Path::new("development.D64"),
        "development",
        b"FYR",
        "intro",
    )
}
```

With the loop proposal from `.designs/intro-loop-goto.md`, the script closure becomes the only place where loop policy appears:

```rust
.script(|resources, script| {
    let intro = resources.parts(&["act1"]);
    let loop_part = resources.part("act2_loop");
    script.stream_parts(&intro).play_loop(loop_part)
})
```

## 5. What moves behind the façade

| Current user-visible concern | Hidden by façade |
|---|---|
| `MasterPlanner::with_defaults`, `add_demo_resources`, `build` | `.demo(...)` and `script()` |
| `MasterPlannerConfig`, regions, slot count/size, interleave | defaults; `.planner_config(...)` only if needed |
| `ResourceId = u8`, `plan.id(name)`, numeric literals | opaque `Part`/`Blob` handles |
| `plan.frames(name)` | `Part` carries its hidden frame count |
| Prefix filters `act1_p` / `act2_p` | `resources.parts(&["act1", ...])` |
| `SequenceStep::{Load,WaitLoaded,StreamPart,Recycle,PlayFrames}` | `stream_parts(&parts)` / `play(part)` |
| `Sequence::init()` / `.end()` | added automatically |
| `plan.allocate_slots(&sequence)` | automatic before emission |
| `SequenceEmitter::emit` | internal |
| `ApplicationBuilder`, four modules, constants loop, `add_engine()` | internal |
| `engine_data` legacy placeholder | internal |
| mastering order + disk init/flush | `write_disk(...)` |
| `annotate_timing` + report table | `report_markdown()` |

## 6. Implementation sequence

1. Extract the private helpers from `src/builder/src/applications/intro.rs:42-184` into `src/c64-encoder/src/intro/` without changing generated bytes.
2. Add `IntroError` and replace all `.expect()` calls in that path with `Result` propagation.
3. Add opaque `Part`/`Blob` handles and remove string-prefix discovery from the intro composition.
4. Add `IntroBuild::report_markdown()` with `annotate_timing` enabled.
5. Add `IntroBuild::write_disk()` preserving the raw-region-before-DOS-file order.
6. Reduce `src/builder/src/main.rs` to the short example. Keep the current uncommitted intent of not adding extra PRGs unless `.extra_prg(...)` is used.
7. Delete `src/builder/src/applications/intro.rs` once the façade is byte-for-byte equivalent, or leave a thin compatibility wrapper only if another caller exists.
8. Update `.designs/scripted-sequence.md` integration section so its signatures match reality.

## 7. Validation and tests

- A regression test asserts that the façade produces the same PRG bytes and `plan_hash()` as the current pipeline for the same act inputs.
- Tests for unknown resource names, duplicate names, missing parts, invalid script order, unbalanced load/wait, program-size limit, and disk write errors all return `IntroError` instead of panicking.
- A compile test keeps the example file short: no `MasterPlanner`, `ResourceId`, `SequenceStep`, `ApplicationBuilder`, or `ProgramGenerator` imports.
- A disk test verifies mastered ranges are written before DOS files and that `LOAD"INTRO",8,1` + `RUN` still works from `mk.sh`.
- Full no-warp VICE proof through the real launcher path remains the final acceptance gate; do not push.

## 8. Non-goals

- No runtime bytecode/interpreter. `IntroScript` still lowers to `SequenceStep` and then to ordinary 6502 assembly.
- No `ResourceKind`; resource names remain build-time only.
- No change to the regular loader, CIA2 ownership, raster IRQ hook, or memory map.
- No automatic decision about which extra PRGs belong on the disk; that stays explicit via `.extra_prg(...)`.
