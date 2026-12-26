use std::fmt;

use c64_colors::colors::Color;
use state::{ActivePalette, State};

use crate::{
    charmap::encoding::{decode_char, decode_char_1x1, decode_char_1x2},
    command::{
        goto::GotoFrame,
        update_screen_blocks::{try_decode_block_payload, BlockKind},
        update_screen_chars_rle::{
            RLE_MASK_AUTO_INCREMENT, RLE_MASK_BITS, RLE_MASK_SKIP_VALUES, RLE_MASK_UPDATE_VALUES,
            RLE_MASK_UPDATE_WITH_SINGLE_VALUE,
        },
        CLEAR_SCREEN_CHAR, GOTO, PARTIAL_UPDATE_TEXT_MODE_SCREEN, SET_BORDER_COLOR, SET_PALETTE4, UPDATE_CHARS_1X1,
        UPDATE_CHARS_1X2, UPDATE_CHARS_RANGED_1X1, UPDATE_CHARS_RANGED_1X2, UPDATE_CHARS_RANGED_U16, UPDATE_CHARS_U16,
        UPDATE_SCREEN_CHARS_RLE, UPDATE_TEXT_MODE_SCREEN,
    },
};

pub mod state;

/// Reason the evaluator rejected a stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvalError {
    /// A command or record needed more bytes than the input had.
    Truncated { needed: usize, available: usize },
    /// The opcode is not a known decoder command.
    UnsupportedCommand(u8),
    /// A record ended before its `command_count` commands were decoded.
    TooManyCommands,
    /// Data remained after the expected number of records.
    TrailingBytes(usize),
    /// The input did not contain the expected number of records.
    RecordCountMismatch { expected: u16 },
    /// `GOTO` is only valid in generated entry records, never in native frames.
    GotoInNativeFrame,
    /// An RLE packet had an unknown mask.
    InvalidRleMask(u8),
    /// A command wrote outside the 1000-byte text screen.
    ScreenOverflow { offset: usize, length: usize },
    /// A block-update payload ended early or addressed a cell outside the screen.
    InvalidBlockPayload,
}

impl fmt::Display for EvalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EvalError::Truncated { needed, available } => {
                write!(f, "truncated stream: needed {needed} bytes, {available} available")
            }
            EvalError::UnsupportedCommand(opcode) => write!(f, "unsupported command opcode {opcode}"),
            EvalError::TooManyCommands => write!(f, "record ended before all commands were decoded"),
            EvalError::TrailingBytes(count) => write!(f, "{count} trailing bytes after the last record"),
            EvalError::RecordCountMismatch { expected } => {
                write!(f, "stream ended before {expected} records were decoded")
            }
            EvalError::GotoInNativeFrame => {
                write!(f, "GOTO is not allowed in a native frame record")
            }
            EvalError::InvalidRleMask(mask) => write!(f, "invalid RLE packet mask {mask:#04x}"),
            EvalError::ScreenOverflow { offset, length } => {
                write!(
                    f,
                    "screen write at offset {offset} with length {length} exceeds 1000 cells"
                )
            }
            EvalError::InvalidBlockPayload => write!(f, "invalid block-update payload"),
        }
    }
}

impl std::error::Error for EvalError {}

/// Controls evaluator side effects. The build path uses `log = false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EvalOptions {
    pub log: bool,
}

/// Evaluates a demo byte stream that starts with a `u16` frame count.
///
/// This is the historical entry point. It keeps the old panic-on-error
/// behaviour for callers that only want the decoded frames.
pub fn evaluate(demo_bytes: &[u8]) -> Vec<State> {
    evaluate_with_options(demo_bytes, EvalOptions::default())
        .unwrap_or_else(|error| panic!("failed to evaluate demo: {error}"))
}

/// Fallible demo-stream evaluation. A demo stream is `u16 frame_count` followed
/// by `frame_count` records.
pub fn evaluate_with_options(demo_bytes: &[u8], options: EvalOptions) -> Result<Vec<State>, EvalError> {
    let mut current_ptr = 0;
    let num_frames = read_u16(demo_bytes, &mut current_ptr)?;

    let mut state = State::default();
    let mut frame_states = vec![state.clone()];

    for _ in 0..num_frames {
        decode_record(demo_bytes, &mut current_ptr, &mut state, options)?;
        frame_states.push(state.clone());
    }

    Ok(frame_states)
}

/// Decode a resource payload that has no leading frame count. `records` are
/// complete records (`u16 command_count` + commands).
///
/// Returns `records.len() + 1` states: `states[0]` is the boot state and
/// `states[i]` is the state after `records[i - 1]`.
pub fn evaluate_records(records: &[Vec<u8>]) -> Result<Vec<State>, EvalError> {
    let mut states = vec![State::default()];
    states.extend(evaluate_records_from(State::default(), records)?);
    Ok(states)
}

/// Decode records starting from an explicit visual state.
///
/// The returned vector has the same length as `records`; `result[i]` is the
/// state after `records[i]`.
pub fn evaluate_records_from(initial: State, records: &[Vec<u8>]) -> Result<Vec<State>, EvalError> {
    let mut state = initial;
    let mut states = Vec::with_capacity(records.len());
    for record in records {
        let mut current_ptr = 0;
        decode_record(record, &mut current_ptr, &mut state, EvalOptions::default())?;
        if current_ptr != record.len() {
            return Err(EvalError::TrailingBytes(record.len() - current_ptr));
        }
        states.push(state.clone());
    }
    Ok(states)
}

/// Split a concatenated resource payload into complete records.
///
/// Requires exactly `expected` records and no trailing bytes.
pub fn split_frame_records(bytes: &[u8], expected: u16) -> Result<Vec<Vec<u8>>, EvalError> {
    let mut current_ptr = 0;
    let mut state = State::default();
    let mut records = Vec::with_capacity(expected as usize);
    for _ in 0..expected {
        let start = current_ptr;
        decode_record(bytes, &mut current_ptr, &mut state, EvalOptions::default())?;
        records.push(bytes[start..current_ptr].to_vec());
    }
    if current_ptr != bytes.len() {
        return Err(EvalError::TrailingBytes(bytes.len() - current_ptr));
    }
    Ok(records)
}

fn decode_record(
    bytes: &[u8],
    current_ptr: &mut usize,
    state: &mut State,
    options: EvalOptions,
) -> Result<(), EvalError> {
    decode_record_inner(bytes, current_ptr, state, options, false).map(|_| ())
}

/// Decode one record during scripted playback, returning a final `GOTO` target
/// when the record is a generated entry record.
///
/// Native records still reject `GOTO`; entry records are allowed to end with
/// one. The caller follows the target resource and byte offset after the
/// returned state has been displayed.
pub fn decode_playback_record(
    bytes: &[u8],
    current_ptr: &mut usize,
    state: &mut State,
) -> Result<Option<GotoFrame>, EvalError> {
    decode_record_inner(bytes, current_ptr, state, EvalOptions::default(), true)
}

fn decode_record_inner(
    bytes: &[u8],
    current_ptr: &mut usize,
    state: &mut State,
    options: EvalOptions,
    allow_goto: bool,
) -> Result<Option<GotoFrame>, EvalError> {
    let num_commands = read_u16(bytes, current_ptr)?;
    state.reset();
    let mut goto = None;
    for command_index in 0..num_commands {
        let at_last_command = command_index + 1 == num_commands;
        decode_command(
            bytes,
            current_ptr,
            state,
            options,
            allow_goto && at_last_command,
            &mut goto,
        )?;
    }
    state.mark_used();
    Ok(goto)
}

fn decode_command(
    bytes: &[u8],
    current_ptr: &mut usize,
    state: &mut State,
    _options: EvalOptions,
    allow_goto: bool,
    goto: &mut Option<GotoFrame>,
) -> Result<(), EvalError> {
    let command_type = read_u8(bytes, current_ptr)?;
    match command_type {
        UPDATE_CHARS_U16 => {
            let num_chars = read_u8(bytes, current_ptr)?;
            for _ in 0..count_from_u8(num_chars) {
                let char = read_u8(bytes, current_ptr)?;
                let encoded_char = read_u16(bytes, current_ptr)?;
                state.charset.update_char(char, decode_char(encoded_char));
            }
        }
        UPDATE_CHARS_RANGED_U16 => {
            let num_chars = read_u8(bytes, current_ptr)?;
            let offset = read_u8(bytes, current_ptr)?;
            for char_index in 0..count_from_u8(num_chars) {
                let encoded_char = read_u16(bytes, current_ptr)?;
                state
                    .charset
                    .update_char(offset.wrapping_add(char_index as u8), decode_char(encoded_char));
            }
        }
        UPDATE_CHARS_1X2 => {
            let num_chars = read_u8(bytes, current_ptr)?;
            for _ in 0..count_from_u8(num_chars) {
                let char = read_u8(bytes, current_ptr)?;
                let encoded_char = read_u32(bytes, current_ptr)?;
                state.charset.update_char(char, decode_char_1x2(encoded_char));
            }
        }
        UPDATE_CHARS_RANGED_1X2 => {
            let num_chars = read_u8(bytes, current_ptr)?;
            let offset = read_u8(bytes, current_ptr)?;
            for char_index in 0..count_from_u8(num_chars) {
                let encoded_char = read_u32(bytes, current_ptr)?;
                state
                    .charset
                    .update_char(offset.wrapping_add(char_index as u8), decode_char_1x2(encoded_char));
            }
        }
        UPDATE_CHARS_1X1 => {
            let num_chars = read_u8(bytes, current_ptr)?;
            for _ in 0..count_from_u8(num_chars) {
                let char = read_u8(bytes, current_ptr)?;
                let encoded_char = read_u64(bytes, current_ptr)?;
                state.charset.update_char(char, decode_char_1x1(encoded_char));
            }
        }
        UPDATE_CHARS_RANGED_1X1 => {
            let num_chars = read_u8(bytes, current_ptr)?;
            let offset = read_u8(bytes, current_ptr)?;
            for char_index in 0..count_from_u8(num_chars) {
                let encoded_char = read_u64(bytes, current_ptr)?;
                state
                    .charset
                    .update_char(offset.wrapping_add(char_index as u8), decode_char_1x1(encoded_char));
            }
        }
        UPDATE_TEXT_MODE_SCREEN => {
            for cell in state.text_screen.screen_chars.iter_mut() {
                *cell = read_u8(bytes, current_ptr)?;
            }
        }
        PARTIAL_UPDATE_TEXT_MODE_SCREEN => {
            let num_changes = read_u16(bytes, current_ptr)?;
            for _ in 0..num_changes {
                let offset = read_u16(bytes, current_ptr)? as usize;
                let char = read_u8(bytes, current_ptr)?;
                write_screen(state, offset, &[char])?;
            }
        }
        UPDATE_SCREEN_CHARS_RLE => {
            let num_packets = read_u8(bytes, current_ptr)?;
            let mut offset = 0usize;
            for _ in 0..num_packets {
                let header = read_u8(bytes, current_ptr)?;
                let command_mask = header & RLE_MASK_BITS;
                let num_screen_chars = (header - command_mask) as usize;
                match command_mask {
                    RLE_MASK_UPDATE_WITH_SINGLE_VALUE => {
                        let screen_char = read_u8(bytes, current_ptr)?;
                        let values = vec![screen_char; num_screen_chars];
                        write_screen(state, offset, &values)?;
                        offset += num_screen_chars;
                    }
                    RLE_MASK_UPDATE_VALUES => {
                        let mut values = Vec::with_capacity(num_screen_chars);
                        for _ in 0..num_screen_chars {
                            values.push(read_u8(bytes, current_ptr)?);
                        }
                        write_screen(state, offset, &values)?;
                        offset += num_screen_chars;
                    }
                    RLE_MASK_SKIP_VALUES => {
                        offset += num_screen_chars;
                    }
                    RLE_MASK_AUTO_INCREMENT => {
                        let mut screen_char = read_u8(bytes, current_ptr)?;
                        let mut values = Vec::with_capacity(num_screen_chars);
                        for _ in 0..num_screen_chars {
                            values.push(screen_char);
                            screen_char = screen_char.wrapping_add(1);
                        }
                        write_screen(state, offset, &values)?;
                        offset += num_screen_chars;
                    }
                    mask => return Err(EvalError::InvalidRleMask(mask)),
                }
            }
        }
        CLEAR_SCREEN_CHAR => {
            let char = read_u8(bytes, current_ptr)?;
            state.text_screen.screen_chars = [char; 1000];
        }
        SET_PALETTE4 => {
            let color13 = read_u8(bytes, current_ptr)?;
            let color24 = read_u8(bytes, current_ptr)?;
            let palette = [
                Color::from(color13 & 0x0F),
                Color::from((color13 & 0xF0) >> 4),
                Color::from(color24 & 0x0F),
                Color::from((color24 & 0xF0) >> 4),
            ];
            state.palette = Some(palette);
            // The runtime writes palette[0] to both background and border and
            // copies palette[1] to colour RAM; this legacy command never set
            // the VIC-II multicolour bit.
            state.border = Some(palette[0]);
            state.active_palette = ActivePalette::Single {
                background: palette[0],
                foreground: palette[1],
            };
        }
        SET_BORDER_COLOR => {
            state.border = Some(Color::from(read_u8(bytes, current_ptr)?));
        }
        GOTO => {
            if !allow_goto {
                return Err(EvalError::GotoInNativeFrame);
            }
            let resource = read_u8(bytes, current_ptr)?;
            let offset = read_u16(bytes, current_ptr)?;
            *goto = Some(GotoFrame { resource, offset });
        }
        opcode => {
            if let Some(kind) = BlockKind::from_opcode(opcode) {
                try_decode_block_payload(kind, bytes, current_ptr, &mut state.text_screen.screen_chars)
                    .ok_or(EvalError::InvalidBlockPayload)?;
            } else {
                return Err(EvalError::UnsupportedCommand(opcode));
            }
        }
    }
    Ok(())
}

/// The runtime decoders treat a count byte of `0` as 255 after `dex`.
fn count_from_u8(count: u8) -> usize {
    if count == 0 {
        255
    } else {
        count as usize
    }
}

fn write_screen(state: &mut State, offset: usize, values: &[u8]) -> Result<(), EvalError> {
    if offset + values.len() > state.text_screen.screen_chars.len() {
        return Err(EvalError::ScreenOverflow {
            offset,
            length: values.len(),
        });
    }
    state.text_screen.screen_chars[offset..offset + values.len()].copy_from_slice(values);
    Ok(())
}

fn read_u8(demo_bytes: &[u8], current_ptr: &mut usize) -> Result<u8, EvalError> {
    let result = *demo_bytes.get(*current_ptr).ok_or(EvalError::Truncated {
        needed: *current_ptr + 1,
        available: demo_bytes.len(),
    })?;
    *current_ptr += 1;
    Ok(result)
}

fn read_u16(demo_bytes: &[u8], current_ptr: &mut usize) -> Result<u16, EvalError> {
    Ok(read_u8(demo_bytes, current_ptr)? as u16 | (read_u8(demo_bytes, current_ptr)? as u16) * 256)
}

fn read_u32(demo_bytes: &[u8], current_ptr: &mut usize) -> Result<u32, EvalError> {
    let mut value = 0_u32;
    for shift in [0, 8, 16, 24] {
        value |= u32::from(read_u8(demo_bytes, current_ptr)?) << shift;
    }
    Ok(value)
}

// NOTE: big-endian, matching `Encoder for u64`. A glyph raster travels top row
// (most significant byte) first, unlike the little-endian integer readers above.
fn read_u64(demo_bytes: &[u8], current_ptr: &mut usize) -> Result<u64, EvalError> {
    let mut value = 0_u64;
    for shift in (0..8).rev() {
        value |= u64::from(read_u8(demo_bytes, current_ptr)?) << (shift * 8);
    }
    Ok(value)
}
