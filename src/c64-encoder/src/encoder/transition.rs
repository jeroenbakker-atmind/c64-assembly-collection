//! Build-time screen/charset delta helpers and single-frame bridge generation.
//!
//! These choosers used to live in the cube encoder. They now live in the lower
//! crate so both the cube encoder and the intro transition planner share one
//! implementation.

use std::collections::{BTreeSet, HashMap};

use crate::{
    charmap::encoding::CharEncoding,
    command::{
        clear_screen_chars::ClearScreenChars,
        partial_update_text_mode::PartialUpdateTextModeScreen,
        set_border_color::SetBorderColor,
        set_palette4::SetPalette4,
        update_chars::{UpdateChar, UpdateCharsU16Encoded},
        update_chars_1x1::{UpdateChar1x1, UpdateChars1x1Encoded},
        update_chars_1x2::{UpdateChar1x2, UpdateChars1x2Encoded},
        update_chars_ranged::{UpdateCharRanged, UpdateCharsRangedU16Encoded},
        update_chars_ranged_1x1::{UpdateCharRanged1x1, UpdateCharsRanged1x1Encoded},
        update_chars_ranged_1x2::{UpdateCharRanged1x2, UpdateCharsRanged1x2Encoded},
        update_screen_blocks::{BlockKind, UpdateScreenBlocks, SCREEN_CHARS, SCREEN_HEIGHT, SCREEN_WIDTH},
        update_screen_chars_rle::UpdateScreenCharsRLE,
        update_text_mode_screen::UpdateTextModeScreen,
        Command,
    },
    encoder::Encoder,
    evaluator::state::FrameState,
};

/// Which half of a bridge is allowed to run first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeOrder {
    /// Write glyphs first, then the screen. Matches native frame encoding.
    CharsetThenScreen,
    /// Write the screen first, then the glyphs.
    ScreenThenCharset,
}

#[derive(Debug, Clone)]
pub struct Bridge {
    pub commands: Vec<Command>,
    pub order: BridgeOrder,
}

/// Returns `None` when no single-frame bridge can safely change the charset.
pub fn build_bridge(from: &FrameState, to: &FrameState) -> Option<Bridge> {
    build_bridge_with_encoding(from, to, CharEncoding::TwoByTwo)
}

/// True when at least one command order can change `from` into `to` without
/// exposing a changed glyph slot on the visible screen.
pub fn bridge_is_safe(from: &FrameState, to: &FrameState) -> bool {
    let changed = changed_slots(&from.charset, &to.charset);
    changed.is_disjoint(&used_slots(&from.screen)) || changed.is_disjoint(&used_slots(&to.screen))
}

/// Like [`build_bridge`], but emits charset updates using `encoding`.
pub fn build_bridge_with_encoding(from: &FrameState, to: &FrameState, encoding: CharEncoding) -> Option<Bridge> {
    let changed = changed_slots(&from.charset, &to.charset);
    let from_used = used_slots(&from.screen);
    let to_used = used_slots(&to.screen);

    let order = if changed.is_disjoint(&from_used) {
        BridgeOrder::CharsetThenScreen
    } else if changed.is_disjoint(&to_used) {
        BridgeOrder::ScreenThenCharset
    } else {
        return None;
    };

    let (screen_commands, _) = choose_best_text_mode_update(&from.screen, &to.screen, true, false);
    let charset_commands = charset_commands_with_encoding(&from.charset, &to.charset, encoding);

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

/// Strategy A replays the native target frame. That is only safe when its own
/// charset delta does not touch a slot visible in the input state.
pub fn native_frame_is_safe(from: &FrameState, to: &FrameState) -> bool {
    changed_slots(&from.charset, &to.charset).is_disjoint(&used_slots(&from.screen))
}

/// State-independent entry used when no bridge is safe.
pub fn build_absolute_entry(target: &FrameState) -> Vec<Command> {
    build_absolute_entry_with_encoding(target, CharEncoding::TwoByTwo)
}

/// Like [`build_absolute_entry`], but emits charset updates using `encoding`.
pub fn build_absolute_entry_with_encoding(target: &FrameState, encoding: CharEncoding) -> Vec<Command> {
    let mut commands = Vec::new();
    if let Some(palette) = target.palette {
        commands.push(Command::SetPalette4(SetPalette4 { palette }));
    }
    if let Some(border) = target.border {
        commands.push(Command::SetBorderColor(SetBorderColor { color: border }));
    }
    commands.push(Command::ClearScreenChars(ClearScreenChars { screen_char: 0 }));
    commands.extend(full_charset_update(&target.charset, encoding));
    commands.push(Command::UpdateTextModeScreen(UpdateTextModeScreen {
        chars: target.screen,
    }));
    commands
}

fn changed_slots(from: &[u64; 256], to: &[u64; 256]) -> BTreeSet<u8> {
    (0..256)
        .filter(|slot| from[*slot] != to[*slot])
        .map(|slot| slot as u8)
        .collect()
}

fn used_slots(screen: &[u8; SCREEN_CHARS]) -> BTreeSet<u8> {
    screen.iter().copied().collect()
}

fn append_palette_delta(commands: &mut Vec<Command>, from: &FrameState, to: &FrameState) {
    let palette_changed = to.palette.is_some() && to.palette != from.palette;
    if palette_changed {
        // Safe: the check above proves `to.palette` is Some.
        let palette = to.palette.unwrap();
        commands.push(Command::SetPalette4(SetPalette4 { palette }));
    }

    let border_after_palette = if palette_changed {
        to.palette.map(|palette| palette[0])
    } else {
        from.border
    };
    if let Some(border) = to.border {
        if Some(border) != border_after_palette {
            commands.push(Command::SetBorderColor(SetBorderColor { color: border }));
        }
    }
}

/// Emit update commands that write every glyph in `to` that differs from
/// `from`. Each command carries at most 255 glyphs.
pub fn charset_commands(from: &[u64; 256], to: &[u64; 256]) -> Vec<Command> {
    charset_commands_with_encoding(from, to, CharEncoding::TwoByTwo)
}

/// Like [`charset_commands`], but emits charset updates using `encoding`.
pub fn charset_commands_with_encoding(from: &[u64; 256], to: &[u64; 256], encoding: CharEncoding) -> Vec<Command> {
    choose_best_charset_delta(from, to, encoding).0
}

/// Existing screen-update candidates only. Used as the baseline and for the
/// clear+update recursion.
pub fn choose_best_text_mode_update_baseline(
    from_screen: &[u8; SCREEN_CHARS],
    to_screen: &[u8; SCREEN_CHARS],
    allow_partial_updates: bool,
    allow_clear_and_update: bool,
) -> (Vec<Command>, usize, &'static str) {
    let mut best_commands;
    let mut best_byte_size;
    let mut best_kind;

    // Algorithm: Full update of the text mode screen.
    best_commands = vec![Command::UpdateTextModeScreen(UpdateTextModeScreen {
        chars: *to_screen,
    })];
    best_byte_size = byte_size(&best_commands);
    best_kind = "full";

    if allow_clear_and_update {
        let mut screen_char_count = HashMap::<u8, usize>::new();
        for screen_char in to_screen {
            *(screen_char_count.entry(*screen_char).or_default()) += 1;
        }
        let max_occurence = screen_char_count.iter().max_by_key(|(_k, v)| **v).unwrap();
        let clear_screen = [*max_occurence.0; SCREEN_CHARS];
        let (mut clear_and_update, _, _) = choose_best_text_mode_update_baseline(&clear_screen, to_screen, true, false);

        clear_and_update.insert(
            0,
            Command::ClearScreenChars(ClearScreenChars {
                screen_char: *max_occurence.0,
            }),
        );
        let clear_byte_size = byte_size(&clear_and_update);

        if clear_byte_size < best_byte_size {
            best_commands = clear_and_update;
            best_byte_size = clear_byte_size;
            best_kind = "clear+update";
        }
    }

    if allow_partial_updates {
        // Algorithm: In case both screens are identical there is nothing to do.
        if to_screen == from_screen {
            best_commands = vec![];
            best_byte_size = byte_size(&best_commands);
            best_kind = "none";
        }

        // Algorithm: Partial update, one char at a time.
        {
            let partial_update = vec![Command::PartialUpdateTextModeScreen(
                PartialUpdateTextModeScreen::transition(from_screen, to_screen),
            )];
            let partial_update_byte_size = byte_size(&partial_update);
            if partial_update_byte_size < best_byte_size {
                best_commands = partial_update;
                best_byte_size = partial_update_byte_size;
                best_kind = "partial";
            }
        }
        // Algorithm: Use RLE for subsequent updates including small gaps of 2 pixels,
        // and one char at a time for the rest.
        {
            let update_screen_chars_rle = vec![Command::UpdateScreenCharsRLE(UpdateScreenCharsRLE::transition(
                from_screen,
                to_screen,
            ))];
            let update_screen_chars_rle_byte_size = byte_size(&update_screen_chars_rle);
            if update_screen_chars_rle_byte_size < best_byte_size {
                best_commands = update_screen_chars_rle;
                best_byte_size = update_screen_chars_rle_byte_size;
                best_kind = "rle";
            }
        }
    }
    (best_commands, best_byte_size, best_kind)
}

/// Baseline candidates plus the 10 delta-block candidates.
pub fn choose_best_text_mode_update(
    from_screen: &[u8; SCREEN_CHARS],
    to_screen: &[u8; SCREEN_CHARS],
    allow_partial_updates: bool,
    allow_clear_and_update: bool,
) -> (Vec<Command>, usize) {
    let (mut best_commands, mut best_byte_size, _baseline_kind) =
        choose_best_text_mode_update_baseline(from_screen, to_screen, allow_partial_updates, allow_clear_and_update);

    for kind in BlockKind::ALL.iter() {
        let block = UpdateScreenBlocks::transition(from_screen, to_screen, *kind);
        if block.bands.is_empty() {
            continue;
        }

        let mut commands = vec![Command::UpdateScreenBlocks(block)];
        if kind.misses_changes(from_screen, to_screen) {
            // Heights that do not divide 25 leave row 24 uncovered. Keep those changes
            // on an existing command and include its bytes in the size comparison.
            let row24_from = *from_screen;
            let mut row24_to = *to_screen;
            let first_row24 = (SCREEN_HEIGHT - 1) * SCREEN_WIDTH;
            row24_to[..first_row24].copy_from_slice(&row24_from[..first_row24]);
            commands.push(Command::PartialUpdateTextModeScreen(
                PartialUpdateTextModeScreen::transition(&row24_from, &row24_to),
            ));
        }

        let size = byte_size(&commands);
        if size < best_byte_size {
            best_commands = commands;
            best_byte_size = size;
        }
    }

    (best_commands, best_byte_size)
}

pub fn choose_best_charset_update(
    from_charset: &[u64],
    to_charset: &[u64],
    allow_partial_updates: bool,
    allow_clear_and_update: bool,
) -> (Vec<Command>, usize) {
    choose_best_charset_update_with_encoding(
        from_charset,
        to_charset,
        allow_partial_updates,
        allow_clear_and_update,
        CharEncoding::TwoByTwo,
    )
}

/// Like [`choose_best_charset_update`], but emits charset updates using
/// `encoding`.
pub fn choose_best_charset_update_with_encoding(
    from_charset: &[u64],
    to_charset: &[u64],
    allow_partial_updates: bool,
    _allow_clear_and_update: bool,
    encoding: CharEncoding,
) -> (Vec<Command>, usize) {
    if allow_partial_updates {
        return choose_best_charset_delta(from_charset, to_charset, encoding);
    }

    let commands = full_charset_update(to_charset, encoding);
    let size = byte_size(&commands);
    (commands, size)
}

fn full_charset_update(to_charset: &[u64], encoding: CharEncoding) -> Vec<Command> {
    assert!(
        to_charset.len() <= 256,
        "a text-mode charset has at most 256 slots, got {}",
        to_charset.len()
    );
    to_charset
        .chunks(255)
        .enumerate()
        .map(|(chunk_index, chunk)| {
            let offset = (chunk_index * 255) as u8;
            match encoding {
                CharEncoding::TwoByTwo => Command::UpdateCharsRangedU16Encoded(UpdateCharsRangedU16Encoded {
                    offset,
                    chars: chunk
                        .iter()
                        .map(|char| UpdateCharRanged { data: *char })
                        .collect::<Vec<UpdateCharRanged>>(),
                }),
                CharEncoding::OneByTwo => Command::UpdateCharsRanged1x2Encoded(UpdateCharsRanged1x2Encoded {
                    offset,
                    chars: chunk
                        .iter()
                        .map(|char| UpdateCharRanged1x2 { data: *char })
                        .collect::<Vec<UpdateCharRanged1x2>>(),
                }),
                CharEncoding::OneByOne => Command::UpdateCharsRanged1x1Encoded(UpdateCharsRanged1x1Encoded {
                    offset,
                    chars: chunk
                        .iter()
                        .map(|char| UpdateCharRanged1x1 { data: *char })
                        .collect::<Vec<UpdateCharRanged1x1>>(),
                }),
            }
        })
        .collect()
}

#[derive(Debug, Clone, Copy)]
enum CharsetDeltaAction {
    Indexed,
    /// Ranged update covering changed glyph indices `[start, end)`.
    Ranged(usize),
}

#[derive(Debug, Clone, Copy)]
struct CharsetDeltaTrace {
    previous_index: usize,
    previous_used_indexed: bool,
    action: CharsetDeltaAction,
}

/// Find the smallest sequence of indexed and ranged commands that applies all
/// changed charset slots.
///
/// With command opcode and header bytes included:
/// - 2x2 (U16): indexed `2 + 3 * glyphs`, ranged `3 + 2 * slot_count`
/// - 1x2 (four row bytes): indexed `2 + 5 * glyphs`, ranged `3 + 4 * slot_count`
/// - 1x1 (raw glyph): indexed `2 + 9 * glyphs`, ranged `3 + 8 * slot_count`
///
/// A ranged command may also overwrite unchanged slots with their current
/// values. That is safe and lets it bridge small gaps between changed slots.
/// The DP partitions changed slots in ascending order into indexed entries and
/// ranged spans (at most 255 slots per ranged command), so hybrid solutions are
/// found exactly.
fn choose_best_charset_delta(
    from_charset: &[u64],
    to_charset: &[u64],
    encoding: CharEncoding,
) -> (Vec<Command>, usize) {
    assert!(
        to_charset.len() <= 256,
        "a text-mode charset has at most 256 slots, got {}",
        to_charset.len()
    );

    let indexed_entry_size = match encoding {
        CharEncoding::TwoByTwo => 3,
        CharEncoding::OneByTwo => 5,
        CharEncoding::OneByOne => 9,
    };
    let ranged_entry_size = match encoding {
        CharEncoding::TwoByTwo => 2,
        CharEncoding::OneByTwo => 4,
        CharEncoding::OneByOne => 8,
    };

    let changed = to_charset
        .iter()
        .enumerate()
        .filter(|(slot, data)| from_charset.get(*slot).copied().unwrap_or(0) != **data)
        .map(|(slot, data)| (slot, *data))
        .collect::<Vec<_>>();
    if changed.is_empty() {
        return (Vec::new(), 0);
    }

    const INF: usize = usize::MAX / 4;
    let count = changed.len();
    let mut cost_without_indexed = vec![INF; count + 1];
    let mut cost_with_indexed = vec![INF; count + 1];
    let mut trace_without_indexed = vec![None; count + 1];
    let mut trace_with_indexed = vec![None; count + 1];
    cost_without_indexed[0] = 0;

    for start in 0..count {
        for used_indexed in [false, true] {
            let current = if used_indexed {
                cost_with_indexed[start]
            } else {
                cost_without_indexed[start]
            };
            if current == INF {
                continue;
            }

            // Try ranged spans first. A span may bridge unchanged slots, but
            // never extends beyond the last changed slot it covers.
            for end in start..count {
                let slot_count = changed[end].0 - changed[start].0 + 1;
                if slot_count > 255 {
                    break;
                }
                let next = end + 1;
                let next_cost = current + 3 + ranged_entry_size * slot_count;
                let best = if used_indexed {
                    &mut cost_with_indexed[next]
                } else {
                    &mut cost_without_indexed[next]
                };
                if next_cost < *best {
                    *best = next_cost;
                    let trace = CharsetDeltaTrace {
                        previous_index: start,
                        previous_used_indexed: used_indexed,
                        action: CharsetDeltaAction::Ranged(next),
                    };
                    if used_indexed {
                        trace_with_indexed[next] = Some(trace);
                    } else {
                        trace_without_indexed[next] = Some(trace);
                    }
                }
            }

            // Index this glyph. Indexed glyphs share one command header (two
            // bytes), which is accounted for once when selecting the result.
            let next = start + 1;
            let next_cost = current + indexed_entry_size;
            if next_cost < cost_with_indexed[next] {
                cost_with_indexed[next] = next_cost;
                trace_with_indexed[next] = Some(CharsetDeltaTrace {
                    previous_index: start,
                    previous_used_indexed: used_indexed,
                    action: CharsetDeltaAction::Indexed,
                });
            }
        }
    }

    let indexed_total = cost_with_indexed[count].saturating_add(2);
    let used_indexed = indexed_total <= cost_without_indexed[count];
    let best_cost = if used_indexed {
        indexed_total
    } else {
        cost_without_indexed[count]
    };

    let mut actions = Vec::new();
    let mut index = count;
    let mut used_indexed = used_indexed;
    while index > 0 {
        let trace = if used_indexed {
            trace_with_indexed[index]
        } else {
            trace_without_indexed[index]
        }
        .expect("charset delta DP trace is missing");
        actions.push((trace.previous_index, trace.action));
        index = trace.previous_index;
        used_indexed = trace.previous_used_indexed;
    }
    actions.reverse();

    let mut ranged_commands = Vec::new();
    let mut indexed_entries = Vec::new();
    for (start, action) in actions {
        match action {
            CharsetDeltaAction::Indexed => {
                let (slot, data) = changed[start];
                indexed_entries.push((slot as u8, data));
            }
            CharsetDeltaAction::Ranged(end) => {
                let start_slot = changed[start].0;
                let end_slot = changed[end - 1].0;
                let command = match encoding {
                    CharEncoding::TwoByTwo => Command::UpdateCharsRangedU16Encoded(UpdateCharsRangedU16Encoded {
                        offset: start_slot as u8,
                        chars: to_charset[start_slot..=end_slot]
                            .iter()
                            .map(|data| UpdateCharRanged { data: *data })
                            .collect(),
                    }),
                    CharEncoding::OneByTwo => Command::UpdateCharsRanged1x2Encoded(UpdateCharsRanged1x2Encoded {
                        offset: start_slot as u8,
                        chars: to_charset[start_slot..=end_slot]
                            .iter()
                            .map(|data| UpdateCharRanged1x2 { data: *data })
                            .collect(),
                    }),
                    CharEncoding::OneByOne => Command::UpdateCharsRanged1x1Encoded(UpdateCharsRanged1x1Encoded {
                        offset: start_slot as u8,
                        chars: to_charset[start_slot..=end_slot]
                            .iter()
                            .map(|data| UpdateCharRanged1x1 { data: *data })
                            .collect(),
                    }),
                };
                ranged_commands.push(command);
            }
        }
    }

    let mut commands = ranged_commands;
    for chunk in indexed_entries.chunks(255) {
        let command = match encoding {
            CharEncoding::TwoByTwo => Command::UpdateCharsU16Encoded(UpdateCharsU16Encoded {
                chars: chunk
                    .iter()
                    .map(|(char, data)| UpdateChar {
                        char: *char,
                        data: *data,
                    })
                    .collect(),
            }),
            CharEncoding::OneByTwo => Command::UpdateChars1x2Encoded(UpdateChars1x2Encoded {
                chars: chunk
                    .iter()
                    .map(|(char, data)| UpdateChar1x2 {
                        char: *char,
                        data: *data,
                    })
                    .collect(),
            }),
            CharEncoding::OneByOne => Command::UpdateChars1x1Encoded(UpdateChars1x1Encoded {
                chars: chunk
                    .iter()
                    .map(|(char, data)| UpdateChar1x1 {
                        char: *char,
                        data: *data,
                    })
                    .collect(),
            }),
        };
        commands.push(command);
    }

    let changed_slots = changed.iter().map(|(slot, _)| *slot).collect::<Vec<_>>();
    debug_assert_eq!(
        best_cost,
        charset_delta_cost_for_changed_slots_with_encoding(&changed_slots, encoding)
    );
    debug_assert_eq!(byte_size(&commands), best_cost);
    (commands, best_cost)
}

/// Minimum encoded size for changing the given sorted charset slots, using the
/// same indexed/ranged packing rules as [`choose_best_charset_delta`].
#[cfg(test)]
pub(crate) fn charset_delta_cost_for_changed_slots(changed_slots: &[usize]) -> usize {
    charset_delta_cost_for_changed_slots_with_encoding(changed_slots, CharEncoding::TwoByTwo)
}

pub(crate) fn charset_delta_cost_for_changed_slots_with_encoding(
    changed_slots: &[usize],
    encoding: CharEncoding,
) -> usize {
    if changed_slots.is_empty() {
        return 0;
    }

    let indexed_entry_size = match encoding {
        CharEncoding::TwoByTwo => 3,
        CharEncoding::OneByTwo => 5,
        CharEncoding::OneByOne => 9,
    };
    let ranged_entry_size = match encoding {
        CharEncoding::TwoByTwo => 2,
        CharEncoding::OneByTwo => 4,
        CharEncoding::OneByOne => 8,
    };

    const INF: isize = isize::MAX / 4;
    let mut cost_without_indexed = 0_isize;
    let mut cost_with_indexed = INF;
    let mut best_all_without = INF;
    let mut best_all_with = INF;
    let mut best_positive_without = INF;
    let mut best_positive_with = INF;

    for &position in changed_slots {
        let offset = ranged_entry_size as isize * position as isize;
        // Make the DP state after the previous slots available as the start of
        // a ranged span ending at this or a later changed slot.
        if cost_without_indexed < INF {
            let candidate = cost_without_indexed - offset;
            best_all_without = best_all_without.min(candidate);
            if position > 0 {
                best_positive_without = best_positive_without.min(candidate);
            }
        }
        if cost_with_indexed < INF {
            let candidate = cost_with_indexed - offset;
            best_all_with = best_all_with.min(candidate);
            if position > 0 {
                best_positive_with = best_positive_with.min(candidate);
            }
        }

        // A range spans at most 255 slots. With 256 charset slots the only
        // span that can exceed that is slot 0 through slot 255.
        let excluded_zero = position == 255 && changed_slots[0] == 0;
        let best_without = if excluded_zero {
            best_positive_without
        } else {
            best_all_without
        };
        let best_with = if excluded_zero {
            best_positive_with
        } else {
            best_all_with
        };
        let range_cost = (3 + ranged_entry_size) as isize + ranged_entry_size as isize * position as isize;
        let next_without = best_without.saturating_add(range_cost).min(INF);
        let next_with = best_with
            .saturating_add(range_cost)
            .min(cost_without_indexed.saturating_add(indexed_entry_size as isize))
            .min(cost_with_indexed.saturating_add(indexed_entry_size as isize))
            .min(INF);

        cost_without_indexed = next_without;
        cost_with_indexed = next_with;
    }

    (cost_with_indexed + 2).min(cost_without_indexed) as usize
}

fn byte_size(commands: &[Command]) -> usize {
    commands.iter().map(|command| command.byte_size()).sum::<usize>()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply_charset_commands(from: &[u64], commands: &[Command]) -> Vec<u64> {
        let mut charset = from.to_vec();
        for command in commands {
            match command {
                Command::UpdateCharsU16Encoded(update) => {
                    assert!(update.chars.len() <= 255);
                    for entry in &update.chars {
                        charset[entry.char as usize] = entry.data;
                    }
                }
                Command::UpdateCharsRangedU16Encoded(update) => {
                    assert!(update.chars.len() <= 255);
                    for (index, entry) in update.chars.iter().enumerate() {
                        charset[update.offset as usize + index] = entry.data;
                    }
                }
                Command::UpdateChars1x2Encoded(update) => {
                    assert!(update.chars.len() <= 255);
                    for entry in &update.chars {
                        charset[entry.char as usize] = crate::charmap::encoding::decode_char_1x2(
                            crate::charmap::encoding::encode_char_1x2(entry.data),
                        );
                    }
                }
                Command::UpdateCharsRanged1x2Encoded(update) => {
                    assert!(update.chars.len() <= 255);
                    for (index, entry) in update.chars.iter().enumerate() {
                        charset[update.offset as usize + index] = crate::charmap::encoding::decode_char_1x2(
                            crate::charmap::encoding::encode_char_1x2(entry.data),
                        );
                    }
                }
                other => panic!("unexpected charset command: {other:?}"),
            }
        }
        charset
    }

    fn filled_charset() -> Vec<u64> {
        (0..256)
            .map(|slot| 0x0101_0101_0101_0101_u64.wrapping_add((slot as u64).wrapping_mul(0x0102_0304_0506_0708)))
            .collect()
    }

    #[test]
    fn charset_delta_uses_hybrid_indexed_and_ranged_packing() {
        let from = filled_charset();
        let mut to = from.clone();
        // A dense cluster at 10..=20 plus one isolated changed slot at 250.
        for (offset, slot) in (10..=20).enumerate() {
            to[slot] = 0xFEDC_BA98_7654_3210 + offset as u64;
        }
        to[250] = 0x1122_3344_5566_7788;

        let (commands, cost) = choose_best_charset_delta(&from, &to, CharEncoding::TwoByTwo);
        let indexed = commands
            .iter()
            .filter(|command| matches!(command, Command::UpdateCharsU16Encoded(_)))
            .count();
        let ranged = commands
            .iter()
            .filter(|command| matches!(command, Command::UpdateCharsRangedU16Encoded(_)))
            .count();
        // Pure indexed would cost 2 + 3 * 12 = 38, pure ranged 3 + 2 * 241 = 485.
        // Hybrid: range 10..=20 (25) + indexed slot 250 (5) = 30.
        assert_eq!((indexed, ranged), (1, 1));
        assert_eq!(cost, 30);
        assert_eq!(byte_size(&commands), cost);
        assert_eq!(
            charset_delta_cost_for_changed_slots(&(10..=20).chain([250]).collect::<Vec<_>>()),
            cost
        );

        let applied = apply_charset_commands(&from, &commands);
        assert_eq!(applied, to);
        for slot in (0..256).filter(|slot| !(10..=20).contains(slot) && *slot != 250) {
            assert_eq!(applied[slot], from[slot], "unchanged slot {slot} was modified");
        }
    }

    #[test]
    fn charset_delta_handles_boundaries_and_splits_at_255_glyphs() {
        let from = filled_charset();

        // Both endpoints change: a single 256-slot range is illegal, and two
        // indexed entries (8 B) beat two one-slot ranged commands (10 B).
        let mut endpoints = from.clone();
        endpoints[0] ^= 0xFFFF_FFFF_FFFF_FFFF;
        endpoints[255] ^= 0xAAAA_AAAA_AAAA_AAAA;
        let (commands, cost) = choose_best_charset_delta(&from, &endpoints, CharEncoding::TwoByTwo);
        assert_eq!(cost, 8);
        assert_eq!(byte_size(&commands), cost);
        assert_eq!(apply_charset_commands(&from, &commands), endpoints);

        // 255 changed slots fit one ranged command.
        let mut first_run = from.clone();
        for slot in 0..255 {
            first_run[slot] ^= 0x1111_2222_3333_4444;
        }
        let (commands, cost) = choose_best_charset_delta(&from, &first_run, CharEncoding::TwoByTwo);
        assert_eq!(cost, 3 + 2 * 255);
        assert_eq!(commands.len(), 1);
        assert_eq!(apply_charset_commands(&from, &commands), first_run);

        // All 256 slots require two commands, each carrying at most 255 glyphs.
        let all_changed = from
            .iter()
            .map(|value| value ^ 0x0F0F_0F0F_0F0F_0F0F)
            .collect::<Vec<_>>();
        let (commands, cost) = choose_best_charset_delta(&from, &all_changed, CharEncoding::TwoByTwo);
        assert_eq!(cost, 2 * 3 + 2 * 256);
        assert!(commands.len() >= 2);
        for command in &commands {
            match command {
                Command::UpdateCharsU16Encoded(update) => assert!(update.chars.len() <= 255),
                Command::UpdateCharsRangedU16Encoded(update) => assert!(update.chars.len() <= 255),
                other => panic!("unexpected charset command: {other:?}"),
            }
        }
        assert_eq!(block_count(&commands), 256);
        assert_eq!(byte_size(&commands), cost);
        assert_eq!(apply_charset_commands(&from, &commands), all_changed);
    }

    #[test]
    fn charset_delta_uses_1x2_command_sizes_and_round_trips_multicolor_rows() {
        let from = filled_charset();
        let duplicate_rows = |rows: [u8; 4]| -> u64 {
            rows.into_iter().fold(0_u64, |glyph, row| {
                (glyph << 16) | (u64::from(row) << 8) | u64::from(row)
            })
        };
        let mut to = from.clone();
        for slot in 10..=20 {
            let seed = (slot as u32).wrapping_mul(0x9E37_79B9);
            to[slot] = duplicate_rows(seed.to_le_bytes());
        }
        to[250] = duplicate_rows([0x12, 0x34, 0x56, 0x78]);

        let (commands, cost) = choose_best_charset_delta(&from, &to, CharEncoding::OneByTwo);
        assert_eq!(byte_size(&commands), cost);
        // Hybrid: range 10..=20 costs 3 + 4 * 11 = 47, indexed slot 250 costs
        // 5; indexed command header costs 2.
        assert_eq!(cost, 47 + 5 + 2);
        assert!(commands
            .iter()
            .any(|command| matches!(command, Command::UpdateCharsRanged1x2Encoded(_))));
        assert!(commands
            .iter()
            .any(|command| matches!(command, Command::UpdateChars1x2Encoded(_))));
        assert_eq!(apply_charset_commands(&from, &commands), to);
        assert_eq!(
            charset_delta_cost_for_changed_slots_with_encoding(
                &(10..=20).chain([250]).collect::<Vec<_>>(),
                CharEncoding::OneByTwo
            ),
            cost
        );
    }

    #[test]
    fn bridge_uses_1x2_commands_for_multicolor_resources() {
        let from = FrameState {
            charset: [0; 256],
            screen: [0; SCREEN_CHARS],
            palette: None,
            border: None,
        };
        let mut to = from.clone();
        to.charset[3] = 0x1122_3344_5566_7788;
        to.screen[0] = 3;

        let bridge = build_bridge_with_encoding(&from, &to, CharEncoding::OneByTwo).unwrap();
        assert!(bridge.commands.iter().any(|command| matches!(
            command,
            Command::UpdateChars1x2Encoded(_) | Command::UpdateCharsRanged1x2Encoded(_)
        )));
        assert!(!bridge.commands.iter().any(|command| matches!(
            command,
            Command::UpdateCharsU16Encoded(_) | Command::UpdateCharsRangedU16Encoded(_)
        )));
    }

    #[test]
    fn absolute_entry_uses_1x2_commands_for_multicolor_resources() {
        let target = FrameState {
            charset: [0; 256],
            screen: [0; SCREEN_CHARS],
            palette: None,
            border: None,
        };
        let commands = build_absolute_entry_with_encoding(&target, CharEncoding::OneByTwo);
        assert!(commands
            .iter()
            .any(|command| matches!(command, Command::UpdateCharsRanged1x2Encoded(_))));
        assert!(!commands.iter().any(|command| matches!(
            command,
            Command::UpdateCharsU16Encoded(_) | Command::UpdateCharsRangedU16Encoded(_)
        )));
    }

    fn block_count(commands: &[Command]) -> usize {
        commands
            .iter()
            .map(|command| match command {
                Command::UpdateCharsU16Encoded(update) => update.chars.len(),
                Command::UpdateCharsRangedU16Encoded(update) => update.chars.len(),
                other => panic!("unexpected charset command: {other:?}"),
            })
            .sum()
    }

    #[test]
    fn charset_delta_fast_cost_matches_exact_dp() {
        let from = filled_charset();
        let mut state = 0x1234_5678_9ABC_DEF0_u64;
        let mut next_random = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state >> 32
        };

        let mut cases = Vec::<Vec<usize>>::new();
        cases.push(Vec::new());
        cases.push((0..256).collect());
        cases.push((0..255).collect());
        cases.push((1..=255).collect());
        cases.push(vec![0, 255]);
        cases.push(vec![0, 254, 255]);
        for slot in 0..256 {
            cases.push(vec![slot]);
        }
        for _ in 0..300 {
            let mut slots = (0..256).filter(|_| next_random() & 1 == 0).collect::<Vec<_>>();
            slots.sort_unstable();
            cases.push(slots);
        }

        for changed_slots in cases {
            let mut to = from.clone();
            for &slot in &changed_slots {
                to[slot] ^= 0x8000_0000_0000_0001 + slot as u64;
            }
            let (commands, cost) = choose_best_charset_delta(&from, &to, CharEncoding::TwoByTwo);
            assert_eq!(byte_size(&commands), cost, "changed slots {changed_slots:?}");
            assert_eq!(
                charset_delta_cost_for_changed_slots(&changed_slots),
                cost,
                "changed slots {changed_slots:?}"
            );
            assert_eq!(apply_charset_commands(&from, &commands), to);
        }
    }

    #[test]
    fn charset_update_keeps_full_initial_upload_but_skips_unchanged_partial_delta() {
        let charset = filled_charset();
        let (full, full_size) = choose_best_charset_update(&charset, &charset, false, false);
        assert_eq!(full_size, 3 + 2 * 255 + 3 + 2);
        assert_eq!(byte_size(&full), full_size);
        assert_eq!(block_count(&full), 256);

        let (partial, partial_size) = choose_best_charset_update(&charset, &charset, true, false);
        assert!(partial.is_empty());
        assert_eq!(partial_size, 0);
    }
}
