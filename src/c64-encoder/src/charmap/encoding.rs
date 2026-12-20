use std::ops::BitAnd;

const BITMASKS_U16: [u16; 16] = [
    0b0000000010000000,
    0b0000000001000000,
    0b0000000000100000,
    0b0000000000010000,
    0b0000000000001000,
    0b0000000000000100,
    0b0000000000000010,
    0b0000000000000001,
    0b1000000000000000,
    0b0100000000000000,
    0b0010000000000000,
    0b0001000000000000,
    0b0000100000000000,
    0b0000010000000000,
    0b0000001000000000,
    0b0000000100000000,
];
const BITMASKS_U64: [u64; 16] = [
    0b1100000011000000000000000000000000000000000000000000000000000000_u64,
    0b0011000000110000000000000000000000000000000000000000000000000000,
    0b0000110000001100000000000000000000000000000000000000000000000000,
    0b0000001100000011000000000000000000000000000000000000000000000000,
    0b0000000000000000110000001100000000000000000000000000000000000000,
    0b0000000000000000001100000011000000000000000000000000000000000000,
    0b0000000000000000000011000000110000000000000000000000000000000000,
    0b0000000000000000000000110000001100000000000000000000000000000000,
    0b0000000000000000000000000000000011000000110000000000000000000000,
    0b0000000000000000000000000000000000110000001100000000000000000000,
    0b0000000000000000000000000000000000001100000011000000000000000000,
    0b0000000000000000000000000000000000000011000000110000000000000000,
    0b0000000000000000000000000000000000000000000000001100000011000000,
    0b0000000000000000000000000000000000000000000000000011000000110000,
    0b0000000000000000000000000000000000000000000000000000110000001100,
    0b0000000000000000000000000000000000000000000000000000001100000011,
];

/// How a 64-bit character glyph is compressed for the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CharEncoding {
    /// Existing 2x2-block encoding: one bit per 2x2 pixel block, stored in a
    /// 16-bit glyph (`UPDATE_CHARS_U16` / `UPDATE_CHARS_RANGED_U16`).
    #[default]
    TwoByTwo,
    /// 1x2-row encoding: four unique row bytes, each expanded vertically to two
    /// identical rows (`UPDATE_CHARS_1X2` / `UPDATE_CHARS_RANGED_1X2`). This
    /// preserves the four colour levels of multicolour text glyphs.
    OneByTwo,
}

/// Encode a char to a 16 bit representation. One 1 out of 4 pixels are stored.
pub fn encode_char(char_bits: u64) -> u16 {
    let mut result = 0;
    for (mask_u64, mask_u16) in BITMASKS_U64.iter().zip(BITMASKS_U16) {
        if char_bits.bitand(mask_u64) != 0 {
            result |= mask_u16
        }
    }

    result
}

pub fn decode_char(encoded: u16) -> u64 {
    let mut result = 0;

    for (mask_u64, mask_u16) in BITMASKS_U64.iter().zip(BITMASKS_U16) {
        if encoded.bitand(mask_u16) != 0 {
            result |= mask_u64
        }
    }

    result
}

/// Encode a 1x2 multicolour glyph: keep rows 0, 2, 4 and 6, packed into the
/// four bytes of the returned `u32` (row 0 in the lowest byte).
pub fn encode_char_1x2(char_bits: u64) -> u32 {
    let row = |row_index: u32| ((char_bits >> (56 - row_index * 8)) & 0xFF) as u32;
    row(0) | (row(2) << 8) | (row(4) << 16) | (row(6) << 24)
}

/// Decode a 1x2 multicolour glyph: expand each stored row to two identical
/// character rows.
pub fn decode_char_1x2(encoded: u32) -> u64 {
    let row = |row_index: u32| ((encoded >> (row_index * 8)) & 0xFF) as u64;
    let (row0, row1, row2, row3) = (row(0), row(1), row(2), row(3));
    (row0 << 56) | (row0 << 48) | (row1 << 40) | (row1 << 32) | (row2 << 24) | (row2 << 16) | (row3 << 8) | row3
}

#[cfg(test)]
mod tests {
    use super::*;

    fn multicolor_glyph(rows: [u8; 4]) -> u64 {
        let mut glyph = 0_u64;
        for row in rows {
            glyph = (glyph << 16) | (u64::from(row) << 8) | u64::from(row);
        }
        glyph
    }

    #[test]
    fn one_by_two_round_trips_vertically_duplicated_glyphs() {
        for rows in [
            [0x00, 0x00, 0x00, 0x00],
            [0xE4, 0x1B, 0xFF, 0x5A],
            [0x01, 0x23, 0x45, 0x67],
        ] {
            let glyph = multicolor_glyph(rows);
            let encoded = encode_char_1x2(glyph);
            assert_eq!(encoded, u32::from_le_bytes(rows));
            assert_eq!(decode_char_1x2(encoded), glyph);
        }
    }

    #[test]
    fn one_by_two_uses_even_rows_and_expands_them() {
        let glyph = 0x11AA_22BB_33CC_44DD_u64;
        let encoded = encode_char_1x2(glyph);
        assert_eq!(encoded, u32::from_le_bytes([0x11, 0x22, 0x33, 0x44]));
        assert_eq!(decode_char_1x2(encoded), 0x1111_2222_3333_4444_u64);
    }
}
