# Refresh-safe streaming during regular-loader disk reads — Design

## 0. Priority inversion replan (implemented)

The first implementation tried to keep the CIA2 Timer A NMI loader and throttle
receives inside it. That still let disk work preempt the raster/music path and
caused audible and visible stutter. The implemented design inverts ownership:

- Animation and music own the frame path. `engine__irq__handler` services the
  music tick first, then refresh accounting.
- The raster IRQ is the only interrupt the engine installs. There is no loader
  NMI and no CIA2 timer interrupt.
- `engine__loader__step` is ordinary main-loop work. `engine__refresh__wait`
  calls it only after the current frame is decoded and only while more than
  `LOADER_SLACK_RESERVE_REFRESHES` refreshes remain. Disk progress is therefore
  best effort; a slow drive makes the loader take longer, never the animation.
- `engine__loader__wait_loaded` still drives `engine__loader__step` directly in
  an unthrottled cold-start spin, because no playback is owed then.
- Border tracing and `REFRESH_LATE_FRAMES` exist only when `Intro::enable_debug()`
  selects the debug engine; release assembly contains no trace writes.

Sections below record the research that led here. Where they describe the old
loader NMI, budget, or stolen-refresh counters, section 0 and the current code
are authoritative.

## 1. Goal

Keep animation pacing predictable while the regular loader reads sectors, and make any remaining stall visible at build time and debug runtime.

This design does **not** add drive code, call KERNAL serial routines from an interrupt, or add a runtime bytecode interpreter. `Sequence`/`SequenceStep` still emit ordinary 6502 assembly. The loader is a host-side IEC bit-banger advanced by cooperative main-loop steps; raster refresh remains the once-per-frame `$0314` IRQ.

## 2. Current behaviour (research findings)

### 2.1 Streaming is interrupt-driven but coarsely synchronized

`build_sequence` in `src/builder/src/applications/intro.rs:90-129` builds:

1. `Init`
2. `WaitRefreshes(20)` (`intro.rs:14-17,94`) for drive readiness (~1.6 s PAL)
3. `Load(first).wait_loaded()` (`intro.rs:120`) — a cold-start blocking spin
4. `stream_part(next, previous, frames).recycle(previous)` for each later part (`intro.rs:121-127`)
5. final `play(previous, 0, frames)` (`intro.rs:128`)

`SequenceEmitter` emits `StreamPart` at `src/c64-encoder/src/sequence/emit.rs:113-130`:

```text
start next load
loop:
  check load_complete
  if complete -> done
  play all `frames` of previous resource
  jmp loop
done:
  wait_loaded
```

The completion check happens **once per whole previous part**, not once per displayed frame. The largest authored part is 100 frames (`intro.rs:37-38`; builder output shows `act2_p0 frames=100`), so a load that completes early can still wait ~8 s before the new resource is used. Conversely, if the transfer is slower than `frames * 80 ms`, the loop exits late and `wait_loaded` blocks.

### 2.2 Interrupt-driven loader work steals decode and music time (superseded)

The original loader ran from a CIA2 Timer A NMI roughly every 50 µs while a job
was active. Each owner NMI ran one bounded loader phase, and several phases
contained inline polling loops. Because NMI outranks the raster IRQ and the
KERNAL NMI entry is only `SEI; JMP ($0318)`, those cycles were unavailable to
frame decoding and the music tick. Per-refresh throttling reduced but did not
remove the preemption, which is why section 0 removes the loader interrupt
altogether.

### 2.3 The refresh model deliberately absorbs slow frames

`REFRESHES_PER_FRAME = 4` (`src/c64-encoder/src/command/modules/refresh.rs:8-9`). `engine__refresh__on_refresh` decrements a saturating byte (`refresh.rs:47-66`), and `engine__refresh__wait` polls it and reloads 4 (`refresh.rs:182-201`). A frame that decodes in more than four refreshes simply gets displayed longer; no debt is recorded. This is correct pacing. The cooperative loader now runs only in leftover slack, so disk work no longer lowers effective fps.

### 2.4 Build-time timing is computed but not shown

`ResourcePlan::annotate_timing` exists (`src/c64-encoder/src/sequence/plan.rs:597-604`) and `ResourceReport::markdown_table` formats a useful table (`report.rs:42-79`), but the only callers are sequence unit tests (`src/c64-encoder/src/sequence/tests.rs:375,389`). `build_intro_from_demos` prints only static resource facts (`intro.rs:56-68`), so `lead_frames`, `need_ms`, `margin_ms`, and `status` never reach the developer.

The throughput default is also optimistic: `MasterPlannerConfig::throughput_bytes_per_second = 4096` (`plan.rs:21,36`) and `need_ms` (`plan.rs:455`) ignore Timer A/B periods, settle phases, EOI polling, and U1 command bytes. `TimingStatus::Boot` exists (`report.rs:7-12`) but `annotate_timing` never assigns it; the cold-start load is therefore indistinguishable from a zero-lead underrun.

### 2.5 Error paths look like success

`engine__loader__is_done` checks only `LOADER_STATUS_DONE` (`src/c64-encoder/src/command/modules/loader.rs:126-134`), `engine__loader__wait_loaded` loops only on DONE (`loader.rs:137-154`), and `engine__condition__load_complete` returns Z=1 whenever BUSY is clear (`src/c64-encoder/src/command/modules/condition.rs:89-110`). The regular backend sets `DONE | ERROR` on failure (`loader_regular.rs:446-447`), so a failed transfer is treated as a usable, partially written frame slot.

## 3. Proposed changes

### 3.1 Check load completion once per displayed frame, switch at the pass boundary

Change `SequenceStep::StreamPart` emission so the previous resource is played **one frame at a time**, with a fresh `engine__condition__load_complete` check before each frame. A completed load is latched in `SEQUENCE_LOAD_DONE`; the emitter only switches when the current replay pass reaches its end. This keeps the emitted loop a real repeat-until: the load can complete during the body, but the body is not truncated mid-animation.

Sketch of emitted shape:

```text
start next load
point CURRENT_PTR at previous resource once
load_done = 0
remaining = frames
loop:
  check load_complete
  if complete: load_done = 1
  if remaining != 0:
    play 1 frame of previous resource
    decrement remaining
    jmp loop
  if load_done:
    done
  point CURRENT_PTR at previous resource again
  remaining = frames
  jmp loop
done:
  wait_loaded
```

Implementation notes:

- Preserve the public AST: `stream_part(next, previous, frames)` keeps the same arguments and validation meaning (`frames` is still the authored replay budget/lead time). Only the emitted assembly granularity and switch boundary change.
- Use a dedicated scratch counter (`SEQUENCE_REMAINING_LO/HI`) or a balanced stack counter so the 16-bit `frames` value survives `PlayFrames`; do not reuse `X`/`Y` because `engine__frame__play_n` clobbers them. Add the new address defines to the engine address module and cover them in the layout regression test (`src/c64-encoder/tests/scripted_runtime.rs`).
- `SEQUENCE_LOAD_DONE` is reset at the start of every `StreamPart` and set when the condition check reports completion. A one-shot or already-terminal loader status cannot make a later stream exit before its first pass.
- `engine__resource__use` runs once before the loop and again only when the replay budget is exhausted. Calling it inside every iteration would rewind `CURRENT_PTR` to frame 0 and freeze the image.
- The budget is a rewind interval and the minimum length of the final pass. If the load completes early, the rest of the current pass still plays; if the transfer outlasts `frames` displayed frames, wrap to the previous resource's first frame and keep playing until the next pass boundary with `load_done` set. The intro never halts on the last replay frame for the rest of a slow load.
- Keep `engine__refresh__wait` inside each `engine__frame__play_n` call, so every replayed frame still gets its four-refresh budget.
- Add a generator assertion that a `StreamPart` with `frames > 1` contains one `load_complete` check per loop iteration, a CPU test where the stub loader completes in the middle of an N-frame pass and expects all N frames before switching, and a second CPU test where completion arrives after the budget and expects the old animation to wrap before switching.

This removes the "load finished but we keep showing stale frames" window without skipping frames of the previous animation. The post-completion switch can wait until the end of the current pass, but that wait is bounded by the authored `frames` budget rather than an arbitrary whole-part replay.

### 3.2 Make refresh starvation observable without loader preemption

`REFRESH_LATE_FRAMES` (`$3E39`) exists only in debug builds. It is incremented at
the top of `engine__refresh__wait` when `engine__refresh__remaining` is already
0, which counts frames whose decode consumed the whole four-refresh budget. It is
not a loader metric: the loader cannot postpone a refresh because it runs in
slack rather than an interrupt.

Debug builds also trace the raster handler with sticky border colors: black for
decode, yellow for raster work, and light blue for another VIC source. The border
is reset to black at the start of each decoded frame, so the bands remain visible
without becoming permanent state. Release builds emit none of these writes.

There is no `LOADER_PHASES_LEFT`, `LOADER_PHASE_SKIPS`, `LOADER_PAUSED`,
`LOADER_UNTHROTTLED`, or `REFRESH_STOLEN_REFRESHES` state. The cooperative step
is enabled purely by the build-emitted call site:

```text
engine__refresh__wait:
  if remaining already 0: increment late counter (debug only)
  while remaining != 0:
    if remaining <= LOADER_SLACK_RESERVE_REFRESHES: spin until 0
    else: jsr engine__loader__step
  remaining = 4
```

`engine__loader__wait_loaded` loops `engine__loader__step` until DONE or ERROR,
so a cold-start load is never limited by playback slack.

`SEQUENCE_REMAINING_LO/HI` (`$3E37/$3E38`) hold the 16-bit replay budget used by the per-frame `StreamPart` loop. `SEQUENCE_LOAD_DONE` (`$3E3B`) latches completion so the switch happens only at a pass boundary.

Do **not** add debt/catch-up logic: it would make frame times uneven and conflict with the agreed saturating countdown design. These counters are for observability and build/test thresholds only.

Do not add a `LOADER_WAIT_REQUIRED` runtime latch; single-job discipline remains build-time validation.

### 3.3 Make blocking waits explicit and error-aware

- The cold-start `Load(first).wait_loaded()` remains; its report row keeps `TimingStatus::Boot` from plan construction instead of being mislabelled as `UNDERRUN_RISK`.
- `engine__condition__load_complete` returns Z=1 for any terminal state with BUSY clear and DONE set. `DONE|ERROR` is terminal so a failure reaches `wait_loaded` instead of spinning forever in the replay loop.
- `engine__loader__wait_loaded` returns C=0 on success and C=1 on `DONE|ERROR`. The emitter emits `bcc wait_ok / jmp seq_error_abort` after every wait. `seq_error_abort` is the normal `End` cleanup block, so the failure path costs no extra deinit code and never plays a partial slot.

### 3.4 Surface realistic timing at build time

- Call `plan.annotate_timing(&sequence)` inside `build_intro_from_demos` before printing resources.
- Print `ResourceReport::markdown_table(&plan.reports)` so every build shows lead frames, need time, margin, and status.
- `MasterPlannerConfig` gains `sector_fixed_overhead_ms` (default 8 ms). `need_ms` is now payload time plus fixed U1/turnaround overhead per sector. A full settle-phase profile remains a later refinement.
- Change `annotate_timing`'s `StreamPart` handling to record the authored lead as an upper bound and note in the report output that the runtime check is now per frame. This makes `TIGHT`/`UNDERRUN_RISK` meaningful without pretending to know exact drive timing.

### 3.5 Validation additions

In `SequenceEmitter::validate` (`emit.rs:293-404`):

1. `StreamPart.frames` must be > 0 (already enforced).
2. A `StreamPart` target must not be recycled before its completion wait; existing slot lifetime checks already cover this.
3. `RepeatUntil(LoadComplete)` bodies must contain at least one `PlayFrames`/`WaitRefreshes` step so a busy-wait loop cannot be emitted silently. The loop is post-check, so one whole pass always plays before completion is sampled.
4. Loading stays at the top level: `Init`, `Load`, and `WaitLoaded` are rejected inside any repeat body; repeats are also rejected inside repeats. The façade surfaces the same violations as `IntroError::InvalidScript`.
5. Cold-start waits remain explicit in the script; their zero-lead state is reported as `Boot` rather than being rejected.

`LOADER_WAIT_REQUIRED` is explicitly out of scope: it is not needed because validation guarantees only one active load.

## 4. Test and acceptance plan

1. `cargo test --workspace` plus generator assertions for the new `StreamPart` shape and error/abort paths.
2. CPU-level runtime tests with the stub loader:
   - loader BUSY for N frames: previous resource advances one frame per check and wraps at the budget;
   - loader completes in the middle of an N-frame pass: all N frames of that pass still play before the switch;
   - loader completes at a pass boundary: the switch happens without another replay pass;
   - loader ERROR: abort path runs, no frame is played from the failed resource;
   - `engine__refresh__late_frames` stays 0 in a representative paced stream; loader-busy frames do not add to it beyond the decode cost.
3. `cargo run --quiet --bin builder` output contains the timing table with a `Boot` row and non-placeholder margins for streamed parts.
4. Full VICE verification without `-warp`, launched through the real `mk.sh` path. Take one timing sample per fresh launch; the monitor may save a screenshot with `screenshot "<file>" 2` and resume with `x`, but paused time must not be used as timing proof. Confirm:
   - animation advances while each non-first part loads;
   - no `LOADING` state remains;
   - deinit restores `$D018=$15` and the BASIC prompt;
   - debug border bands show decode and raster work; release builds show none;
   - screenshot crops still match `resources/render/001/...` at representative frames.
5. Commit only after that no-warp launcher proof passes. Do not push.

## 5. Rejected alternatives / guardrails

Do not revisit previously reverted or prohibited experiments as part of this work:

- swapping `$80`/`$40` input masks, changing the `$C7` base port, asserting EOI at send `phase0`, ATN-first handoff, or adding an extra post-ACK pulse;
- re-arming CIA2 Timer A/B or reintroducing a loader NMI;
- stable-read double `cmp CIA2_DATA_PORT`, or `ASL VIC2_IRQ_STATUS`;
- leaving the VICE remote monitor paused during loading, or polling repeatedly without resuming (it halts the CPU and distorts timing). One screenshot-and-resume sample is fine for visual inspection; timing runs should take a single sample per launch.

A future faster backend can hide behind the same `LoaderBackend` contract, but it is out of scope here.

## 6. Risks

- Per-frame checks add a few instructions per frame; the program must stay below `$2800`. If needed, keep a counted loop rather than unrolling all 100 frames.
- New scratch addresses must be checked against `MUSIC_POSITION_ADDR=$3E00`, loader bytes at `$80..$8D`, condition latches, and refresh addresses around `$3E2F..$3E34`.
- Error handling changes the `engine__loader__wait_loaded` ABI; all generated tests and any direct callers must be updated together.
- The late-frame counter counts slow decode, not proof of a lost VIC latch. Treat it as an observability signal, not a correctness invariant.
