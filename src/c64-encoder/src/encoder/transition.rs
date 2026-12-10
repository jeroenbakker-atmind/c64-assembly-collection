//! Build-time screen/charset delta helpers and single-frame bridge generation.
//!
//! These choosers used to live in the cube encoder. They now live in the lower
//! crate so both the cube encoder and the intro transition planner share one
//! implementation.

use std::collections::{BTreeSet, HashMap};

use crate::{
    command::{
        clear_screen_chars::ClearScreenChars,
        partial_update_text_mode::PartialUpdateTextModeScreen,
        set_border_color::SetBorderColor,
        set_palette4::SetPalette4,
        update_chars::{UpdateChar, UpdateCharsU16Encoded},
        update_chars_ranged::{UpdateCharRanged, UpdateCharsRangedU16Encoded},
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

/// Strategy A replays the native target frame. That is only safe when its own
/// charset delta does not touch a slot visible in the input state.
pub fn native_frame_is_safe(from: &FrameState, to: &FrameState) -> bool {
    changed_slots(&from.charset, &to.charset).is_disjoint(&used_slots(&from.screen))
}

/// State-independent entry used when no bridge is safe.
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
            .map(|slot| UpdateCharRanged {
                data: target.charset[slot],
            })
            .collect(),
    }));
    commands.push(Command::UpdateCharsRangedU16Encoded(UpdateCharsRangedU16Encoded {
        offset: 255,
        chars: vec![UpdateCharRanged {
            data: target.charset[255],
        }],
    }));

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
                    .map(|(slot, data)| UpdateChar {
                        char: *slot,
                        data: *data,
                    })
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
        while index + 1 < changed.len() && changed[index + 1].0 as usize == changed[index].0 as usize + 1 {
            index += 1;
        }
        let mut run = &changed[start..=index];
        while !run.is_empty() {
            let take = run.len().min(255);
            let (head, tail) = run.split_at(take);
            ranged.push(Command::UpdateCharsRangedU16Encoded(UpdateCharsRangedU16Encoded {
                offset: head[0].0,
                chars: head.iter().map(|(_, data)| UpdateCharRanged { data: *data }).collect(),
            }));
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
    _allow_clear_and_update: bool,
) -> (Vec<Command>, usize) {
    let mut best_commands = vec![];
    let mut best_byte_size = usize::MAX;

    // Early exit when no update is needed.
    if allow_partial_updates && from_charset == to_charset {
        return (vec![], 0);
    }

    // Full range update, chunked so no command carries more than 255 glyphs.
    {
        let update_chars_ranged: Vec<Command> = to_charset
            .chunks(255)
            .enumerate()
            .map(|(chunk_index, chunk)| {
                Command::UpdateCharsRangedU16Encoded(UpdateCharsRangedU16Encoded {
                    offset: (chunk_index * 255) as u8,
                    chars: chunk
                        .iter()
                        .map(|char| UpdateCharRanged { data: *char })
                        .collect::<Vec<UpdateCharRanged>>(),
                })
            })
            .collect();
        let update_chars_ranged_byte_size = byte_size(&update_chars_ranged);

        if update_chars_ranged_byte_size < best_byte_size {
            best_commands = update_chars_ranged;
            best_byte_size = update_chars_ranged_byte_size;
        }
    }

    if allow_partial_updates {
        let changed = to_charset
            .iter()
            .enumerate()
            .filter(|(index, to_screen_char)| from_charset[*index] != **to_screen_char)
            .collect::<Vec<_>>();
        let update_chars = changed
            .chunks(255)
            .map(|chunk| {
                Command::UpdateCharsU16Encoded(UpdateCharsU16Encoded {
                    chars: chunk
                        .iter()
                        .map(|(screen_char, char)| UpdateChar {
                            char: *screen_char as u8,
                            data: **char,
                        })
                        .collect::<Vec<UpdateChar>>(),
                })
            })
            .collect::<Vec<_>>();
        let update_chars_byte_size = byte_size(&update_chars);
        if update_chars_byte_size < best_byte_size {
            best_commands = update_chars;
            best_byte_size = update_chars_byte_size;
        }
    }

    (best_commands, best_byte_size)
}

fn byte_size(commands: &[Command]) -> usize {
    commands.iter().map(|command| command.byte_size()).sum::<usize>()
}
