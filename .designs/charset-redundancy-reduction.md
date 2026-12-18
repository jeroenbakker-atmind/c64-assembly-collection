# Charset Redundancy Reduction — Implementation and Evaluation

## 1. Goal and constraints

Reduce charset-upload churn in the final animation stream, especially in Act 1, without changing the stream wire format, the 6502 decoders, or the rendered frames.

Constraints preserved throughout:

- The 16-bit (4×4) glyph representation stored in the stream is unchanged. The 160×100 frames map 2×2 to 320×200, so glyph rows/columns are duplicated, but C64 charset RAM still stores 8 bytes per glyph. Revisiting that representation is out of scope.
- The first frame keeps a full charset upload (including zero glyphs) because real C64 RAM is not assumed to be zero-initialized.
- Charset updates are emitted before screen updates, and a slot visible in the previous screen must not change underneath it.
- The stream format and decoder commands (`UpdateCharsU16Encoded`, `UpdateCharsRangedU16Encoded`) are unchanged.

## 2. Baseline

From `.designs/charset-redundancy.md`:

| Act | Uploads | Unique glyphs | Reuploads after eviction | Redundant B | Redundant % | Stream B | Commands |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1,207 | 846 | 361 | 1,085 | 31.57% | 10,405 | 105 |
| 2 | 170 | 170 | 0 | 2 | 0.59% | 1,956 | 47 |
| **total** | 1,377 | - | 361 | 1,087 | 28.78% | 12,361 | 152 |

Act 2 was measured with all 100 frames on disk and was already near optimal. The work focused on `build_frames_initial()` in `src/c64-encoder/src/render_resource.rs`.

## 3. Why churn happened

The original `build_frames_initial()`:

1. built `usages: HashMap<BitEncodedChar, Vec<usize>>`,
2. sorted glyphs by `(frame count, glyph bits)`,
3. assigned each glyph to the first slot whose frames were free,
4. reserved one extra frame after a run ended so a slot was not changed while its old glyph was still visible,
5. dilated gap frames so every slot had a value.

First-fit reuse during a gap evicted a glyph and forced it to be uploaded again when it reappeared. The 361 Act-1 reuploads and 1,085 B of redundant payload made that visible.

## 4. Algorithm survey

The problem is an offline, capacity-limited glyph cache (256 slots) with location-dependent write costs and a visibility guard on slot rewrites. Several related algorithm families were considered.

| Algorithm family | Property / guarantee | Fit and decision |
|---|---|---|
| Belady/MIN offline cache replacement | Optimal number of cache misses for a fixed-capacity cache when every miss has equal cost | Used to generate the residency segments. It ignores slot placement and exact command packing, and needs the visibility filter (cannot evict previous/current-frame glyphs). Ties broken deterministically. |
| Interval coloring / interval partitioning | Interval graphs are perfectly colorable; minimum colors equals maximum overlap | Segments become intervals. Reuse is gated by `available_at = last_use_frame + 2` to respect the visibility transition frame. The assignment is cost-aware rather than plain first-fit. |
| Dynamic storage allocation / interval allocation | First-fit/best-fit reuse for interval storage, compaction strategies | Similar model, but segments are unit-size slots and location changes command packing. Pure best-fit/first-fit does not optimize stream bytes, so it was used only as a conceptual reference. |
| Consecutive-ones / seriation / minimum linear arrangement | Orders items so related sets are contiguous; layout optimization is NP-hard in general | Captures the benefit of making per-frame changed slots contiguous for ranged commands. Solved here with deterministic local search exploiting the exact fast cost oracle. |
| Local search / simulated annealing | Pairwise/ordering moves improve a layout; annealing can escape local optima | Implemented as deterministic steepest-descent pairwise slot swaps. Simulated annealing was rejected: it would add randomness/tuning and runtime for a small residual gain over descent. |
| Exact partitioned dynamic programming | Optimal partition of a fixed changed set into indexed entries and contiguous ranged spans | Implemented in `transition.rs` (`choose_best_charset_delta`), with an exact `O(n)` helper (`charset_delta_cost_for_changed_slots`) for allocator evaluation. |

## 5. Implemented algorithm

### 5.1 Belady/MIN residency segments

`build_frames_initial()` in `src/c64-encoder/src/render_resource.rs`:

1. Builds per-glyph usage frames in a `BTreeMap` and `frame_glyphs: Vec<Vec<BitEncodedChar>>` for deterministic iteration.
2. Collects first-appearance glyphs and fills up to 256 slots at frame 1. Frame 1 keeps `allow_partial_updates = false`, emitting a full charset upload including zero glyphs to initialize unknown C64 RAM.
3. Walks frames in order. Missing glyphs either take a free slot or evict the resident glyph that is not in the previous frame's unique glyphs and not in the current frame's unique glyphs, maximizing `(next_use(after_frame), glyph, slot)` — Belady's farthest-next-use rule with deterministic tie-break.
4. Every load-to-eviction/end run becomes a `GlyphSegment { glyph, start_frame, last_use_frame }`.

The previous/current-frame filter prevents overwriting a slot while its old or new contents are visible.

### 5.2 Visibility-guarded interval coloring and cost-aware assignment

Segments are grouped by `start_frame`. A segment ending at `last_use_frame` is not reusable for one transition frame, so `available_at[slot] = last_use_frame + 2`; the slot is free at `frame >= available_at[slot]`. The resulting interval coloring asserts that enough free slots exist at every frame (Act 1 peaks at 256 required active segments).

For each start frame:

- sort the segment group by `(last_use_frame, segment_id)` so earlier-ending segments are placed first,
- if there is free capacity, choose the free slots greedily for the exact indexed/ranged cost of changing all slots assigned in that frame (`charset_delta_cost_for_changed_slots`),
- frame 1 simply uses the initial free slots.

The charset contents are then reconstructed frame by frame; slots retain their previous glyph until a new segment starts in them.

### 5.3 Local physical-slot permutation

After logical segment assignment, `optimize_charset_slot_order()` searches for a physical slot permutation that reduces the exact charset stream cost:

- Build `changed_logical_slots` for each frame transition.
- For every pair of logical slots, only frames touching either slot can change cost; evaluate each candidate swap incrementally on those frames using the fast exact cost helper.
- Repeatedly apply the single best improving swap until no swap improves, capped at 256 passes.

This is deterministic and typically converges in a few passes. It aligns co-changing slots so ranged commands cover more changes contiguously and indexed updates avoid extra command headers.

### 5.4 Exact indexed/ranged charset delta packing

`choose_best_charset_delta()` in `src/c64-encoder/src/encoder/transition.rs` computes the exact minimum byte cost for a fixed changed-slot set:

- indexed command: `2 + 3 * glyph_count` bytes (one shared header, 3 B per entry),
- ranged command: `3 + 2 * slot_count` bytes, with at most 255 slots per command; a ranged command may safely rewrite unchanged slots in a gap.

The DP partitions changed slots in ascending order into indexed entries and ranged spans. `charset_delta_cost_for_changed_slots()` is the streaming `O(n)` cost helper, including the 255-slot limit; tests verify it matches the exact DP and that emitted commands reproduce the target charset for slot-boundary cases and frame 1 full uploads.

## 6. Results

### 6.1 Stream size and command counts

| Act | Strategy | Baseline commands | Final commands | Baseline stream B | Final stream B | Delta |
|---:|---|---:|---:|---:|---:|---:|
| 1 | `initial` | 105 | 162 | 10,405 | 9,102 | -1,303 (-12.52%) |
| 2 | `one_charmap` | 47 | 47 | 1,956 | 1,956 | 0 |
| **total** | | **152** | **209** | **12,361** | **11,058** | **-1,303 (-10.54%)** |

The -1,303 B split is **-1,300 B** from the charset allocator/re-encoding and **-3 B** from removing the embedded `set_palette4` stream command: the palette is now a separate script step (`engine__set_palette4`) applied before Act 1. The stream command summary therefore reports `set_palette4: 0`.

### 6.2 Redundancy

| Act | Uploads | Unique glyphs | First uploads | Reuploads after eviction | Duplicates while resident | Same-slot rewrites | Redundant uploads | Upload payload B | Command overhead B | Redundant B | Redundant % | Stream B |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 baseline | 1,207 | 846 | 845 | 361 | 1 | 0 | 362 | 3,437 | 51 | 1,085 | 31.57% | 10,405 |
| 1 final | 924 | 846 | 845 | 73 | 1 | 5 | 79 | 1,935 | 195 | 181 | 9.35% | 9,102 |
| 2 baseline | 170 | 170 | 169 | 0 | 1 | 0 | 1 | 340 | 2 | 2 | 0.59% | 1,956 |
| 2 final | 170 | 170 | 169 | 0 | 1 | 0 | 1 | 340 | 2 | 2 | 0.59% | 1,956 |
| **total baseline** | 1,377 | - | 1,014 | 361 | 2 | 0 | 363 | 3,777 | 53 | 1,087 | 28.78% | 12,361 |
| **total final** | 1,094 | - | 1,014 | 73 | 2 | 5 | 80 | 2,275 | 197 | 183 | 8.04% | 11,058 |

Summary of change:

- Stream bytes: `12,361 -> 11,058` (`-1,303 B`, `-10.54%`).
- Upload payload: `3,777 -> 2,275 B` (`-1,502 B`).
- Command overhead: `53 -> 197 B` (`+144 B`) because indexed updates and changed slot transitions add headers.
- Redundant bytes: `1,087 -> 183 B` (`-904 B`, `-83.2%`).
- Redundant uploads: `363 -> 80`; reuploads after eviction: `361 -> 73`.
- Screen command bytes adjust slightly (`8,531 -> 8,586 B`, `+55 B`) because screen commands are re-encoded for the new slot assignments and the 3 B palette command moved out of the stream.
- Act 2 stays on `one_charmap`; its 2 B residual is the initial zero-glyph duplicate.

### 6.3 Residual capacity-driven churn

Act 1 uses **846 distinct glyphs** but only **256 charset slots**. Evictions are unavoidable. The final Act-1 residual of 73 reuploads after eviction plus the initial zero-glyph duplicate and 5 same-slot rewrites accounts for 79 redundant uploads / 181 B (9.35% of upload payload). This is a capacity limit, not an allocator bug: the `initial` strategy is chosen by stream byte size, and Belady/MIN minimizes item misses under uniform costs without modeling exact slot packing or the checker's redundancy metric.

### 6.4 Runtime

- Encoder: running the release `encode_cube` example completes in about `1.58 s` wall on the development machine, including reading the 202 source frames, encoding, printing the report, and writing the 202 debug PNGs.
- C64 playback: without warp, the 200 intro frames play at 4 refreshes per frame on PAL 50 Hz, i.e. a nominal `16.0 s`. Real VICE returned to BASIC `17.29 s` after the palette switch; that wall-clock interval includes sparse monitor probes and five screenshot pauses. Playback therefore keeps the expected frame pacing.
- The palette is applied once by the script (`engine__set_palette4`: A → `$D020/$D021`, X → 1024-byte color RAM loop) immediately before Act 1, rather than being decoded as a per-frame stream command.

## 7. Validation

### 7.1 Commands

```bash
cargo fmt --all -- --check
cargo test --workspace
cargo run --release --example encode_cube
```

Both formatting and the full workspace test suite pass (including 84 `c64-encoder` library tests and integration/doctests).

### 7.2 Rendered frames

The debug PNGs include a right-hand charset/panel that reflects physical slot assignments, so full-file hashes differ from baseline. Extracting only the `320×200` C64 screen region from all 202 debug PNGs produces the baseline aggregate hash:

```text
cb2d9442f18deb08632356580212c438da72707027fa1c97050aadf7210a25f6
```

Thus frame rendering is unchanged. The old full-PNG hash (`476e1fa29fd2bcdcfc833daf10c114e2f323623b59991c89c5fd8c3813d677cd`) is no longer an acceptance criterion because the debug panel intentionally changes with slot ordering.

### 7.3 Real VICE playback

Validated in VICE 3.8 `x64sc` (PAL, true 1541 `-drive8truedrive`, `+warp` = no warp) by loading and running `development.D64` through the normal `load"intro",8,1` / `run` path:

- **Initial BASIC screen**: `D018=$15`; border/background `$E/$6`; color RAM `$E`; `READY.` present.
- **Loading/looping animation**: engine active (`D018=$CB`), still using the BASIC palette (`$D020=$E`, `$D021=$6`, color RAM `$E`), confirming the loading animation inherits the BASIC palette instead of embedding a palette.
- **Separate script palette step**: at Act 1 start the script calls `engine__set_palette4`; monitor read `$D020=0`, `$D021=0`, and a full dump of `$D800..$DBFF` contained 1024/1024 entries with color `1` (white).
- **Act 1 / Act 2 frames**: screenshots during playback matched the rendered debug frames exactly in the `320×200` screen region (0 differing RGB bytes): Act 1 matched `debug.001.0001.png`, `.0027`, `.0061`; Act 2 matched `debug.002.0011.png`, `.0061`.
- **Return to BASIC**: `D018` restored to `$15`; monitor and screenshot show the prompt with `RUN` / `READY.` again. Playback returned to BASIC about `17.29 s` after the palette switch (monitor/screenshot pauses included; nominal `16.0 s` for 200 frames at 4 refreshes/frame PAL).

## 8. Risks, limits, and touchpoints

- The allocator relies on containing all active segments within 256 slots; violations fail with an assertion instead of emitting a corrupt stream.
- Belady/MIN + greedy interval coloring + local search is not a proof of global optimality for the combined cache/layout problem, but it gives a large measured reduction with deterministic output.
- Ranged updates benefit from contiguous slots and indexed updates add overhead; the exact DP and physical permutation explicitly trade these off, and command overhead is reported separately.
- The checker measures uploaded glyph values, not visual correctness; screen-region hashes and real VICE playback are the correctness checks.

Touchpoints:

- `src/c64-encoder/src/render_resource.rs` — Belady segment generation, visibility-guarded interval coloring, reconstruction, local slot permutation.
- `src/c64-encoder/src/encoder/transition.rs` — exact indexed/ranged charset delta DP, fast exact cost helper, focused tests.
- `.designs/charset-redundancy.md` — redundancy metric, final allocator summary, before/after measurements, acceptance evidence.
- `.designs/charset-redundancy-reduction.md` — this implementation/evaluation record.
- `src/c64-encoder-reporting/src/checks/char_redundancy.rs` — final-stream redundancy accounting (unchanged).
