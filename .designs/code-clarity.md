# Code clarity improvement proposals

## 1. Goal and scope

Find places where a human reader has to reconstruct intent from magic numbers, duplicated control flow, opaque test assertions, or stale documentation, and propose small refactors that make the code say what it means.

This is a **proposal document only**. No implementation is included here.

Scope: the authored Rust crates under `src/`, plus `mk.sh`. Generated artifacts, `target/`, and vendored/third-party code are excluded. Line numbers refer to the working tree at commit `0bc5717`.

Most proposals are intended to be **behaviour-preserving**. The one exception is `C7`, which documents an existing indexing inconsistency that should be fixed deliberately, with a test.

## 2. Reading guide

- **P1 — semantic opacity:** the reader cannot infer the domain model from the code. These should be tackled first because they also hide bugs.
- **P2 — structural duplication and drift:** the same fact or algorithm is encoded more than once.
- **P3 — local polish:** naming, packaging, and error-context improvements that make individual files easier to read.

| ID | Area | Priority | One-line proposal |
|---|---|---|---|
| C1 | `loader_regular.rs` | P1 | Name IEC protocol states; split the giant builder chain. |
| C2 | Planner + loader | P1 | Derive 1541 geometry from one table. |
| C3 | `MasterPlannerConfig` | P1 | Make config values authoritative or remove them. |
| C4 | `sequence/emit.rs` | P1 | Emit one IR, render it as bytes or text. |
| C5 | `sequence/plan.rs` | P1 | Replace mutable out-parameters with a `SlotAllocator`. |
| C6 | `cube-encoder` frame builder | P1 | Name the timeline/slot state and split the pipeline. |
| C7 | `BitCharImage` / `DitheredText` | P1 | Fix inverted dimensions and shared char indexing. |
| C8 | Tests | P1 | Assert structure and behaviour, not formatting. |
| C9 | `intro.rs` façade | P1 | Correct stale docs and remove duplicated test fixture. |
| C10 | `cube-encoder` candidate choice | P1 | Use `Candidate` + `Result`; remove debug prints and dead flags. |
| C11 | Evaluator | P2 | Split decoding from tracing; reuse decoder helpers. |
| C12 | RLE encoder | P2 | Name run classification and packet splitting. |
| C13 | `create_disk.rs` | P2 | Use records for disk locations/files and split stages. |
| C14 | `standard_text.rs` | P2 | Split conversion strategies and remove debug print. |
| C15 | Reporting | P2 | Derive counters and labels from enums. |
| C16 | Image converters | P2 | Normalize converter trait and naming. |
| C17 | `builder/applications` | P2 | Wire or move orphaned applications; name build specs. |
| C18 | `mk.sh` | P3 | Replace commented-out noise with documented functions. |
| C19 | PNG I/O | P3 | Return staged errors; name encoding constants. |
| C20 | Block decoder | P3 | Generate scratch symbols; name screen stride. |

---

## 3. P1 proposals

### C1. Name the regular-loader protocol states and split `module()`

**Where:** `src/c64-encoder/src/command/modules/loader_regular.rs:115-961`, especially the `prepare_atn_byte` / `prepare_data_byte` calls around `575-702`, `on_irq` at `208-220`, and `on_send_done` at `1471-1567`.

**Problem:** The IEC state machine is expressed as bare literals `1..=14`. The numeric protocol phases are defined implicitly by their call sites and by a distant `cmp_imm(1..14)` dispatch. `fn module()` itself is a single ~850-line builder chain, so adding or renaming a step requires edits in three distant places.

**Proposal:**

- Add `#[repr(u8)] enum LoaderStep` with the actual protocol names (`Listen`, `Talk`, `Open`, `Data`, `Eoi`, `Turnaround`, `Untalk`, …), plus named phase-count constants such as `BITS_PER_BYTE = 8`.
- Make `prepare_send`, `prepare_recv`, `prepare_atn_byte`, `prepare_data_byte`, and `on_send_done` take/return `LoaderStep` instead of raw `u8`.
- Generate the `on_send_done` branch table from `const STEP_HANDLERS: &[(LoaderStep, &str)]` so the dispatch and the state enum cannot drift.
- Split `module()` into small private builders returning module fragments: `init_functions()`, `send_functions()`, `receive_functions()`, `irq_functions()`, `turnaround_functions()`.

**Acceptance:** Searching the file for `cmp_imm(1..=14)` no longer reveals unnamed protocol state; adding a handler requires one enum variant and one table row.

---

### C2. Derive 1541 geometry from one source of truth

**Where:** `src/c64-encoder/src/sequence/plan.rs:80-118` and `src/c64-encoder/src/command/modules/loader_regular.rs:893-951`.

**Problem:** Disk geometry is encoded three ways:

- `MasterPlannerConfig::validate` tests `[21, 19, 18, 17]`.
- `track_at` and `sectors_per_track` repeat the same zone ranges with different representations.
- The emitted `next_track` / `track_modulus` code hardcodes zone boundaries and moduli `20/18/17/16` again.

A planner change can therefore silently break the runtime sector cursor.

**Proposal:**

```rust
const DISK_ZONES: &[(u8, u8, u8)] = &[
    (1, 17, 21),
    (18, 24, 19),
    (25, 30, 18),
    (31, 35, 17),
];
```

Put this in a neutral module (for example `c64-encoder/src/command/modules/disk_geometry.rs`) and derive:

- `validate()`’s coprimality checks,
- `track_at()` and `sectors_per_track()`,
- the emitted `next_track` and `track_modulus` assembly,
- timing-report sector counts.

Keep `usable_sector_zero` as an explicitly documented transform over the table, not as a second geometry source.

---

### C3. Make planner config values authoritative, or remove them

**Where:** `src/c64-encoder/src/sequence/plan.rs:18,24,35,40,248,253`; `src/c64-encoder/src/command/modules/condition.rs:9-21`; `src/c64-encoder/src/command/modules/refresh.rs:9,40,159,211`.

**Problem:** `MasterPlannerConfig` exposes `condition_status_base` and `refreshes_per_frame` and emits `CONDITION_STATUS_BASE` / `REFRESHES_PER_FRAME`, but the runtime modules define their own `MUSIC_POSITION_ADDR = 0x3E00` and `REFRESHES_PER_FRAME = 4`. Changing the public config does not change the generated engine.

**Proposal:**

- Either thread the config into `EngineBuilder` / `IntroBuilder::build_application` and have condition/refresh modules reference only symbolic addresses and constants, or delete the dead fields if they are not meant to be configurable.
- Add a test that changes a config value and asserts the emitted symbol/data changes.
- Document which plan constants are authoritative and which are derived.

**Acceptance:** No public config field exists whose mutation leaves generated bytes unchanged.

---

### C4. Emit sequence control flow once

**Where:** `src/c64-encoder/src/sequence/emit.rs:108-244` versus `263-403`, with duplicated helpers at `246-253` / `405-411` and `255-261` / `413-418`.

**Problem:** `emit_steps` and `emit_text_steps` implement the same sequence semantics twice, including the recently changed `StreamPart` latch-and-finish-pass logic. Comments are copied verbatim. Small divergences, such as `#<{frames}` versus `.lda_imm(*frames as u8)`, are easy to miss.

**Proposal:**

- Introduce a small internal IR: `EmittedOp::{Label, Jsr, LdaImm, StaAddr, Branch, Comment, Raw, ...}`.
- Implement one `emit_steps` that returns `Vec<EmittedOp>`.
- Render that IR twice: once through `InstructionBuilder`, once through a `Display` implementation for text output.
- Move resource/validation checks into the single IR-building pass.

**Acceptance:** A change to `StreamPart` semantics requires editing one function; binary and text outputs are generated from the same ordered operations.

---

### C5. Replace slot-allocation out-parameters with a named allocator

**Where:** `src/c64-encoder/src/sequence/plan.rs:350-405` and `650-722`.

**Problem:** `allocate_slots` creates `free`, `live`, `assigned`, and `retired`, then passes all four through `allocate_slots_in_steps` alongside `resources`, `steps`, and `in_loop`. `add_demo_resources` hides a side-effecting closure in a local `flush!` macro and ends with `let _ = part;`.

**Proposal:**

```rust
struct SlotAllocator<'a> {
    resources: &'a [DiskResource],
    free: Vec<SlotId>,
    live: BTreeMap<ResourceId, SlotId>,
    assigned: BTreeMap<ResourceId, SlotId>,
    retired: Vec<SlotId>,
}
```

Give it methods `load`, `recycle`, `play`, and `retire`. `allocate_slots_in_steps(&mut self, steps, in_loop)` then reads as a walk over the sequence instead of a data-flow diagram. Replace `flush!` with a named `flush_part(...)` function called explicitly.

---

### C6. Name the cube frame-building state and move the brainstorm out of code

**Where:** `src/cube-encoder/src/lib.rs:332-484`.

**Problem:** `build_frames_initial` interleaves usage indexing, greedy slot allocation, the end-of-run guard rule, dilation, charmap construction, command selection, and palette setup. Its state is `Vec<Vec<Option<u64>>>` plus `Vec<HashMap<u64,u8>>`, with invariants explained only in comments. Lines `345-356` are a design brainstorm, not documentation.

**Proposal:**

- Introduce `GlyphUsage`, `SlotMap`, and `CharmapTimeline` as small named types.
- Split into `build_usage_index()`, `allocate_slots()`, `dilate_timeline()`, `build_charmap_timeline()`, and `emit_frames()`.
- Name the continuation rule `RUN_END_GUARD` and document why the following frame is reserved.
- Move the TODO block into `.designs/ideas.md` or a dedicated design note.

---

### C7. Fix and name image geometry in `BitCharImage`

**Where:** `src/c64/src/image_container/bit_char.rs:22-29,60-68`; `src/c64/src/image_converter/dithered_text.rs:11-24`.

**Problem:** This is both a clarity and a correctness issue:

- `Image::height()` returns `self.width * 8`, and `width()` returns `self.height * 8` — the accessors are swapped.
- `get_char()` indexes with `char_y * char_y + char_x`, while `get_char_mut()` uses `char_y * self.width + char_x`.
- `DitheredText` asserts a 160×100 input but loops over 320×200 and hardcodes `320/8`, `200/8`, and `0x7F`.

**Proposal:**

- Rename fields to `chars_w` / `chars_h` and add one `fn char_index(cx, cy) -> usize` used by both accessors.
- Define `INPUT_W/H`, `OUTPUT_W/H`, `PIXELS_PER_CHAR`, and `LUMA_THRESHOLD` in `dithered_text.rs`.
- Add a round-trip test: `set_pixel_color(x, y)` followed by `get_pixel_color(x, y)`.

This is the one proposal here that intentionally changes behaviour; keep it in a separate review from pure readability refactors.

---

### C8. Make tests describe intent instead of text layout

**Where:** `src/c64-encoder/src/sequence/tests.rs:222-293`; `src/c64-encoder/tests/scripted_runtime.rs:25-46,780-784,825-877,1272-1375`.

**Problem:** Several tests assert on whitespace-sensitive generated assembly or raw byte vectors. They fail on harmless formatting changes and do not state what they protect. For example, the `StreamPart` test should say “latch completion but finish the current pass”, not compare indented multi-line strings; `vec![0x81, 0x03, 0x81]` does not explain itself.

**Proposal:**

- Reuse/extend the `jsr_targets` helper at `sequence/tests.rs:26` and assert label order, branch source/target pairs, and presence/absence of named operations.
- Add wrappers in the runtime test module: `engine_address_map()`, `assert_irq_mask_writes(...)`, `loader_status(cpu)`, `nmi_active(cpu)`.
- Keep raw numeric expectations only inside those wrappers.

**Acceptance:** A test name plus its assertions explains the contract without reading the generated assembly listing.

---

### C9. Make the façade’s application builder honest and reusable in tests

**Where:** `src/c64-encoder/src/intro.rs:565-617`, test helper `legacy_application` at `657-701`, test `facade_matches_the_legacy_pipeline_byte_for_byte` at `751-765`.

**Problem:** The doc says “same four-module application as the former builder-private code”, but the function adds four local modules plus `add_engine()`, which installs many more. The test copies the whole 40-line construction with a hardcoded `jsr intro_main`, so the byte-for-byte test compares two copies rather than an external contract.

**Proposal:**

- Change the signature to `build_application(plan, sequence, entry_label: &str)` and use `entry_label` in production and tests.
- Update the doc to name the actual modules: `main`, `intro_sequence`, `resource_data`, `legacy_stream_placeholder`, plus the engine modules from `add_engine()`.
- Delete `legacy_application`; keep one assertion that the façade output matches an independently checked golden PRG or hash.

---

### C10. Make candidate selection explicit and side-effect free

**Where:** `src/cube-encoder/src/lib.rs:44-104,107-225,227-278,289-330,504-611`.

**Problem:** `encode_act_demo` is documented as having no debug side effects, but `Strategy::all_possible_strategies` prints at `293-305`. “Best” is chosen repeatedly using `usize::MAX` sentinels plus `assert!` (`63-79`, `233-277`). `choose_best_text_mode_update_baseline` threads two booleans and an unused returned kind, and `choose_best_charset_update` takes an ignored `_allow_clear_and_update`.

**Proposal:**

- Introduce `Candidate { kind: CommandKind, commands: Vec<Command> }` and `pick_smallest(candidates) -> Result<Candidate, EncodeError>`.
- Remove unused flags and sentinel-plus-assert patterns.
- Move all printing into `c64-encoder-reporting`; the encoder should return data.
- Replace strategy label strings (`"full"`, `"partial"`, `"rle"`) with one `CommandKind` enum shared with reporting.
- Precompute glyph-to-screen-char maps and offset sets instead of linear searches per cell per frame.

---

## 4. P2 proposals

### C11. Split evaluator decoding from tracing

**Where:** `src/c64-encoder/src/evaluator/mod.rs:18-154`.

`evaluate` mixes command dispatch, `println!` tracing, screen geometry `25`/`40`, `[char; 1000]` state, and RLE decoding. Split it into `decode_frame(&[u8], &mut usize, &mut State, &mut dyn Trace)`, one function per command, and an injectable silent-by-default `Trace`. Reuse `SCREEN_WIDTH`, `SCREEN_HEIGHT`, and `SCREEN_CHARS` from `update_screen_blocks.rs`, and share `decode_rle_payload` with `validate_decode`.

### C12. Name RLE classification and packet splitting

**Where:** `src/c64-encoder/src/command/update_screen_chars_rle.rs:32,36,47-184,262,323`.

The transition function contains two near-identical classification passes and two packet builders. `RLE_MASK_FRAMES` actually masks a character count, and the doc says “may not go over 64” while code caps at 63.

Extract `classify(from, to) -> Vec<RunKind>` with `RunKind::{Skip, Repeat, Literal, Increment}`, then `split_runs(runs) -> Vec<RLEPacket>`. Rename `RLE_MASK_FRAMES` to `RLE_LENGTH_MASK`, `RLE_MASK_BITS` to `RLE_COMMAND_MASK`, and define `MAX_PACKET_CHARS = 63` used by encoder, validator, and docs. Replace the bare `panic!()` with a typed error or documented invariant assertion.

### C13. Give disk packaging named records and stages

**Where:** `src/c64/src/create_disk.rs:13-20,39-108,110-138`.

`write_master_ranges` validates, writes raw sectors, rebuilds directory locations, and updates the BAM in one function. `MasteredRange.locations: Vec<(u8,u8)>` and `AddFile = (&'static str, Petscii, FileType)` force readers to interpret `.0/.1/.2`.

Add `SectorLocation { track, sector }` and `DiskFileSpec { source, name, kind }`. Split into `validate_ranges()`, `write_sectors()`, and `reserve_in_bam()`. Document why `initialize_disk` must create the file before `D64::create`, or make that ownership explicit with `OpenOptions`. Consider dropping the single-implementation `PackageDisk` trait unless a second backend is planned.

### C14. Split `StandardCharacterMode` strategies

**Where:** `src/c64/src/image_converter/standard_text.rs:40-324`.

`StandardCharacterImage` is assembled three times with identical shape, and `find_best_matching_petscii_char_and_color` chains four opaque `.map()` stages. Line `302` contains a leftover `println!`.

Split strategies into `strategies/{each_char,each_char_fg,each_char_color,custom}.rs`, add `CHAR_PIXELS = 8`, `COLOR_COUNT = 16`, `CHARSET_SIZE = 256`, and one `build_standard_image(...)` helper. Use a named `CandidateChar` struct for the search and remove the debug print.

### C15. Derive reporting counters and labels from enums

**Where:** `src/c64-encoder-reporting/src/checks/char_redundancy.rs:7-18,25-94`; `src/c64-encoder-reporting/src/reports/command_report.rs:68-86,105-207`.

`CharRedundancyStats` has ten parallel count/byte fields and a manual `add()` that silently omits `unique_glyphs`. `print_command_summary` recomputes totals, and `command_catalog()` duplicates strategy names from `cube-encoder`.

Model `UploadClass::{First, Reupload, Duplicate, SameSlot}` with a `[ClassStats; 4]` array, implement `AddAssign` once, expose one `totals()` method, and generate report labels from `CommandKind` so reports cannot drift from encoder naming.

### C16. Normalize converter abstraction and naming

**Where:** `src/c64/src/image_converter/mod.rs:1-16`; `src/c64/src/image_converter/palette_bitmap.rs:6-25`.

Most converters implement `ImageConverter`, but `convert_to_palette4` is a free function with two config arguments and `return result;`. `mod.rs` glob-re-exports everything, and image/container names alternate between `StandardCharImage`, `StandardCharacterImage`, `BitCharImage`, and `Palette4BitmapImage`.

Make palette conversion a `Palette4BitmapMode { palette, dithering }` implementing `ImageConverter`; replace glob re-exports with explicit `pub use`; use `*Converter` for converters and `*Image` for containers.

### C17. Wire or move the orphaned builder applications

**Where:** `src/builder/src/main.rs:6-23`; `src/builder/src/applications/{engine.rs,senimul.rs,set_black_border.rs}`.

`main.rs` never declares `mod applications`, so all three factories are dead code. `engine_application()` embeds a long unexplained hex blob and duplicates generate/print boilerplate from `senimul_application()`. Meanwhile `build_dev_disk()` hardcodes act numbers, frame count, resource names, label, disk ID, and refresh count.

Either wire the applications behind CLI subcommands or move them to `examples/`. Extract `compile_and_report(application)`. Introduce `ActSpec { id, frames, resource_name }` and `DiskSpec { path, label, id, menu }` so the build script reads as configuration. Turn the hex blob into an included `.asm` file or a commented structured table.

### C18. Make `mk.sh` self-describing

**Where:** `mk.sh:4-6,9-45`.

Two `: ' ... '` blocks leave about 24 lines that look active but do nothing. Line `6` hardcodes an absolute path under `/Users/jeroen`, line `5` hardcodes a macOS app bundle, and the keybuf escape sequence `load\x22intro\x22,8,1\x0drun\x0d` is opaque.

Define `compile_resources()`, `assemble_all()`, `build_disk()`, and `run_emulator()` functions controlled by environment flags. Derive the disk path from the repository root:

```bash
REPO_ROOT="$(cd "$(dirname "$0")" && pwd)"
DISK_IMAGE_PATH="${DISK_IMAGE_PATH:-$REPO_ROOT/development.D64}"
```

Comment the keybuf as `LOAD"INTRO",8,1` followed by `RUN`, and keep the emulator binary overridable rather than hardcoded.

---

## 5. P3 proposals

### C19. Return staged PNG errors and name encoding constants

**Where:** `src/c64/src/image_io/read_png.rs:7-24`; `src/c64/src/image_io/write_png.rs:5-34`.

Four `unwrap()` calls in `read_png` do not say whether open, header parsing, or frame decoding failed, and `buf.clone()` copies the whole decoded image. `write_png` has a stale “Width is 2 pixels” comment, sets gamma twice with different encodings, and passes four anonymous chromaticity tuples.

Return `Result<_, PngError { path, stage }>`, slice to `info.buffer_size()` instead of cloning, remove the stale comment, and name `SRGB_GAMMA` plus a small `Chromaticity` struct. Explain why both gamma representations are emitted.

### C20. Generate block-decoder scratch symbols and name the screen stride

**Where:** `src/c64-encoder/src/command/modules/update_screen_blocks.rs:13-47,303-359`.

The scratch builder defines 26 sequential zero-page addresses by literal, while the emitted decoder uses `kind.height() * 40` and `41 - width`. The Rust encoder already has `SCREEN_WIDTH = 40`, so these values can drift.

Define `SCREEN_STRIDE: u16 = SCREEN_WIDTH as u16 + 1` with a comment about the 40-column wrap. Generate scratch defines from a `#[repr(u8)] enum Scratch` or a base-address-plus-offset table so additions cannot collide silently.

---

## 6. Suggested execution order

1. **C7** first, as a separate behaviour-fix commit with a round-trip test.
2. **C1-C5**, which remove ambiguity from the loader/planner/emitter core and make later changes safer.
3. **C6, C10, C11, C12**, which reduce duplicated algorithms in the encoding pipeline.
4. **C8, C9** alongside the refactors they protect; changing tests and structure together keeps intent visible.
5. **C13-C20** as small independent commits.

## 7. Acceptance checks for any proposal

- `cargo fmt --all -- --check`
- `cargo build --workspace`
- `cargo test --workspace`
- `cargo run --quiet --bin builder`
- For pure readability refactors, generated PRG bytes and the `development.D64` hash should remain unchanged. If they change, split the behaviour change into its own commit and explain it.
