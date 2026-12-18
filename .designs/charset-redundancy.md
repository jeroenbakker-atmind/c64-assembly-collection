# Charset Upload Redundancy Report — Design

## 1. Goal

Quantify how much of the encoded character-set traffic is **churn**: a glyph is uploaded, later overwritten in its slot by a different glyph, and then uploaded again when it is needed again.

The checker is implemented in `src/c64-encoder-reporting/src/checks/char_redundancy.rs`, with its summary type in `src/c64-encoder-reporting/src/reports/command_report.rs`. Its results are printed as Markdown tables at the end of the `encode_cube` report.

The optimized allocator that produces the final stream is described in §3 and in more detail in `.designs/charset-redundancy-reduction.md`.

## 2. What is measured

The C64 decoder starts with an all-zero charset. Every `UpdateCharsU16Encoded` / `UpdateCharsRangedU16Encoded` command writes encoded 16-bit glyph values into charset slots. The checker walks the **final chosen stream** (not the candidate streams) in command order and compares each upload with the charset state it sees.

Comparison is done on the encoded `u16` value produced by `charmap::encoding::encode_char()`, because that is what is actually stored in charset memory.

### 2.1 Classification

For a glyph `G` uploaded into slot `S`:

| Category | Condition |
|---|---|
| **first upload** | `G` is not currently resident in any slot and was never uploaded before |
| **reupload after eviction** | `G` is not currently resident, but was uploaded earlier |
| **duplicate while resident** | `G` is already resident in another slot (or in multiple slots including `S`) |
| **same-slot rewrite** | `G` is resident only in `S`, so the write is a no-op |

The first three categories except `first upload` are counted as redundant. The report shows them separately so the cause of the churn is visible.

```mermaid
flowchart TD
    A[Upload glyph G into slot S] --> B{G resident?}
    B -- no --> C{G uploaded before?}
    C -- no --> D[first upload]
    C -- yes --> E[reupload after eviction]
    B -- yes --> F{Resident only in S?}
    F -- yes --> G[same-slot rewrite]
    F -- no --> H[duplicate while resident]
```

### 2.2 State maintained

- `charset: [u16; 256]` — current encoded glyph per slot, initialized to `0`.
- `resident: HashMap<u16, HashSet<usize>>` — slots currently holding each glyph. Initially glyph `0` is resident in all 256 slots.
- `uploaded_glyphs: HashSet<u16>` — every glyph value seen in an upload so far.

After each upload:

1. classify it,
2. remove `S` from the previous glyph's resident set (deleting the map key if it becomes empty),
3. set `charset[S] = G`,
4. add `S` to `G`'s resident set,
5. mark `G` as seen.

### 2.3 Byte accounting

| Command | Payload per entry | Command header |
|---|---:|---:|
| `UpdateCharsU16Encoded` | 3 B (slot + 16-bit glyph) | 1 B |
| `UpdateCharsRangedU16Encoded` | 2 B (16-bit glyph) | 2 B |

The report separates **upload payload bytes** from **command overhead bytes**. Redundancy percentages are relative to upload payload bytes only.

## 3. Final allocator design

The final `initial` encoder strategy in `src/c64-encoder/src/render_resource.rs` generates the charset stream with four phases.

### 3.1 Belady/MIN residency segments

1. For every frame, collect the unique encoded glyphs it uses.
2. At frame 1, fill up to 256 slots with glyphs in first-use order. Frame 1 deliberately uploads the **full** charset, including zero glyphs, because real C64 RAM is not guaranteed to be zero-initialized.
3. For each later frame, load missing glyphs. Evict the resident glyph that is not needed by the previous or current frame, choosing the one whose next use is farthest in the future (Belady's offline MIN policy), with deterministic glyph/slot tie-breakers.
4. Each residency run between load and eviction/end of animation becomes a `GlyphSegment { glyph, start_frame, last_use_frame }`.

The previous/current-frame filter is the visibility guard: a slot referenced by the screen that is still visible, or by the new screen, is not overwritten.

### 3.2 Visibility-guarded interval coloring

A segment ending at `last_use_frame` keeps its slot unchanged through the following transition frame, so the slot becomes available again at `last_use_frame + 2`. The resulting interval graph is colored greedily by start frame:

- group segments by start frame,
- order the group by `(last_use_frame, segment_id)` (earliest-ending first),
- assign currently free slots, choosing the free slots that minimize the exact indexed/ranged charset delta command cost for that frame.

If the minimum number of simultaneous segments exceeds 256 the allocator asserts instead of producing an unsafe stream. Act 1 peaks at 256 active required segments; `free.len() >= group.len()` holds at every frame.

### 3.3 Local physical-slot permutation

The logical slot assignment is then mapped to physical charset slots by a deterministic local search over pairwise slot swaps:

- compute each frame's changed logical slots,
- initialize an identity physical ordering,
- evaluate swaps with `charset_delta_cost_for_changed_slots`, updating only frames in which either logical slot changes,
- repeatedly apply the best improving swap until a local optimum (at most 256 passes).

This aligns slots that change together so they are more likely to form cheap contiguous ranged updates or share one indexed command.

### 3.4 Exact indexed/ranged charset delta packing

For a sorted set of changed slots with opcode and header bytes included:

- an indexed command costs `2 + 3 * indexed_glyphs` (one shared header, 3 B per entry),
- a ranged command costs `3 + 2 * slot_count` and may bridge unchanged slots up to the 255-slot command limit.

`choose_best_charset_delta` computes the exact minimum by dynamic programming over the ascending changed slots, partitioning them into indexed entries and ranged spans. `charset_delta_cost_for_changed_slots` is the equivalent `O(n)` streaming cost helper used inside the slot-assignment and permutation searches; tests check parity with the exact DP and payload reconstruction.

The stream still uses the existing 16-bit (4×4) glyph representation expanded by the 6502 decoder. The 160×100 frames map 2×2 to 320×200, so odd/even rows and columns are duplicated; C64 charset memory still stores 8 bytes per glyph. Changing that representation is out of scope.

## 4. Related algorithms surveyed

The optimization problem is an offline, capacity-limited glyph cache with location-dependent write costs and a visibility guard. The implemented combination was chosen after reviewing:

| Algorithm family | What it gives | Use here |
|---|---|---|
| Belady/MIN offline cache replacement | Optimal miss count for a unit-cost cache of fixed capacity; ignores slot placement and command packing | Generates the residency segments; visibility guard and deterministic ties make it practical |
| Interval coloring / interval partitioning | Optimal coloring of interval graphs (`max overlap` slots) | Feasibility and slot reuse with `last_use_frame + 2`; assignment is cost-aware, not plain first-fit |
| Dynamic storage allocation / interval allocation | First-fit/best-fit reuse for interval-allocated storage | Related model, but segments are unit-size and location affects packing; best-fit alone was insufficient |
| Consecutive-ones, seriation, minimum linear arrangement | Orders slots so related changes are contiguous; layout optimization is NP-hard in general | Motivates the deterministic local-swap layout search |
| Local search / simulated annealing | Improves ordering beyond greedy; annealing can escape local optima | Steepest-descent pairwise swaps chosen for determinism and speed; annealing was unnecessary |
| Exact partitioned dynamic programming | Finds the optimal indexed/ranged command partition for a fixed changed set | Used directly in `transition.rs` and as the exact fast cost oracle in the allocator |

## 5. Measured results

### 5.1 Stream totals

| Act | Baseline commands | Final commands | Baseline stream B | Final stream B | Delta |
|---:|---:|---:|---:|---:|---:|
| 1 | 105 | 162 | 10,405 | 9,102 | -1,303 (-12.52%) |
| 2 | 47 | 47 | 1,956 | 1,956 | 0 |
| **total** | **152** | **209** | **12,361** | **11,058** | **-1,303 (-10.54%)** |

Of the -1,303 B total, -1,300 B comes from charset optimization and -3 B from moving the palette out of the frame stream into a separate script element (`engine__set_palette4`). Act 2 remains on `one_charmap` and was already near optimal. Act 1 uses the optimized `initial` strategy. The command count grew by 57 because indexed glyph updates and finer slot transitions add command headers, but upload payload fell by far more.

### 5.2 Baseline redundancy

| act | uploads | unique glyphs | first uploads | reuploads after eviction | duplicates while resident | same-slot rewrites | redundant uploads | upload payload B | command overhead B | redundant B | redundant % |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 1,207 | 846 | 845 | 361 | 1 | 0 | 362 | 3,437 | 51 | 1,085 | 31.57% |
| 2 | 170 | 170 | 169 | 0 | 1 | 0 | 1 | 340 | 2 | 2 | 0.59% |
| **total** | 1,377 | - | 1,014 | 361 | 2 | 0 | 363 | 3,777 | 53 | 1,087 | 28.78% |

### 5.3 Final redundancy

| act | uploads | unique glyphs | first uploads | reuploads after eviction | duplicates while resident | same-slot rewrites | redundant uploads | upload payload B | command overhead B | redundant B | redundant % |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 924 | 846 | 845 | 73 | 1 | 5 | 79 | 1,935 | 195 | 181 | 9.35% |
| 2 | 170 | 170 | 169 | 0 | 1 | 0 | 1 | 340 | 2 | 2 | 0.59% |
| **total** | 1,094 | - | 1,014 | 73 | 2 | 5 | 80 | 2,275 | 197 | 183 | 8.04% |

Totals changed as follows:

- uploads: `1,377 -> 1,094` (`-283`)
- reuploads after eviction: `361 -> 73` (`-288`)
- redundant uploads: `363 -> 80` (`-283`)
- upload payload: `3,777 B -> 2,275 B` (`-1,502 B`)
- command overhead: `53 B -> 197 B` (`+144 B`)
- redundant bytes: `1,087 B -> 183 B` (`-904 B`, `-83.2%`)
- residual screen-command bytes (stream minus charset payload/overhead): `8,531 B -> 8,586 B` (`+55 B`, due to re-encoded screen commands under the changed slot layout and the 3 B palette command moving out of the stream)
- net stream reduction: `12,361 B -> 11,058 B` (`-1,303 B`, `-10.54%`)

### 5.4 Cause of residual churn

Act 1 has **846 distinct glyphs** but only **256 charset slots**, so eviction is unavoidable. The final Act-1 stream still has 73 reuploads after eviction; together with the zero-glyph duplicate and 5 same-slot rewrites that is 79 redundant uploads / 181 B (9.35% of upload payload). Act 2 has only the zero-glyph duplicate (2 B, 0.59%).

The residual 181 B is capacity-driven, not an allocator failure visible to the checker. Belady/MIN is optimal for uniform miss costs without location costs, and the subsequent coloring/permutation minimizes exact stream bytes for the generated segments rather than the checker's redundant-byte count; a lower redundancy percentage is not equivalent to a smaller stream. The checker also ignores visibility conflicts and per-frame slot allocation costs, so it is a diagnostic metric, not an optimizer.

## 6. Validation

Commands run for the final implementation:

```bash
cargo fmt --all -- --check
cargo test --workspace
cargo run --release --example encode_cube
```

- `cargo fmt --all -- --check` passes.
- `cargo test --workspace` passes (including 84 `c64-encoder` library tests and the integration/doctests).
- `encode_cube` produces the totals above and regenerates the 202 `debug.*.png` files.

### 6.1 Rendered-frame equivalence

Full debug PNG hashes legitimately differ from the baseline because the right-hand debug charset panel displays the new slot assignments. The rendered C64 screen is the left `320×200` pixel region. Extracting that region for all 202 debug PNGs gives the same aggregate hash as the baseline:

```text
cb2d9442f18deb08632356580212c438da72707027fa1c97050aadf7210a25f6
```

The stale full-PNG hash (`476e1fa2...`) is therefore no longer an acceptance criterion; screen-region equivalence is.

### 6.2 Real VICE playback

Validated in VICE 3.8 `x64sc` (PAL, true 1541 `-drive8truedrive`, `+warp` = no warp) by loading and running `development.D64` through the normal `load"intro",8,1` / `run` path:

- **Initial BASIC screen**: `D018=$15`; border/background `$E/$6`; color RAM `$E`; `READY.` present.
- **Loading/looping animation**: engine active (`D018=$CB`), BASIC palette preserved (`$D020=$E`, `$D021=$6`, color RAM `$E`).
- **Script palette step at Act 1**: monitor read `$D020=0`, `$D021=0`, and `$D800..$DBFF` contained 1024/1024 entries with color `1` (white), applied by the separate `set_palette` script element via `engine__set_palette4`.
- **Act 1 / Act 2**: playback screenshots matched the rendered debug frames exactly in the `320×200` screen region (0 differing RGB bytes): Act 1 matched `debug.001.0001.png`, `.0027`, `.0061`; Act 2 matched `debug.002.0011.png`, `.0061`.
- **Return to BASIC**: `D018` restored to `$15`; the `READY.` prompt is visible again.

Playback returned to BASIC about `17.29 s` after the palette switch (with sparse monitor/screenshot pauses included), consistent with the nominal `16.0 s` for 200 frames at 4 refreshes/frame PAL.

## 7. Report placement

`print_command_summary()` prints:

1. per-act stream totals,
2. emitted command counts/bytes by opcode,
3. this redundancy table.

All three sections use Markdown tables. This keeps the output copyable into design documents and makes the metric visible next to the command statistics it explains.

## 8. Status and follow-ups

The allocator work is implemented in `src/c64-encoder/src/render_resource.rs` and the exact delta packing in `src/c64-encoder/src/encoder/transition.rs`. The earlier phases (Belady segments, visibility-guarded interval coloring, exact indexed/ranged DP, local slot permutation) are complete.

Remaining churn is constrained by the 256-slot VIC-II charset and the 846 Act-1 glyphs. Further reductions would require changing the glyph representation or stream format (explicitly out of scope), or a larger joint optimization over eviction and slot layout, which is not justified by the remaining 181 B.
