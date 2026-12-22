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
    /// 1x1 pixel encoding: the raw 64-bit glyph stored as eight bytes. The
    /// fallback for glyphs that neither block compression represents
    /// losslessly, so per-pixel detail survives to the charset.
    OneByOne,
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

/// Encode a glyph as the raw 64-bit value: the 1x1 pixel encoding is the
/// identity, eight bytes stored unchanged.
pub fn encode_char_1x1(char_bits: u64) -> u64 {
    char_bits
}

/// Decode a raw 64-bit glyph: the identity.
pub fn decode_char_1x1(encoded: u64) -> u64 {
    encoded
}

/// True when every 2x2 pixel block of the glyph is uniform, so the 2x2 block
/// encoding (which ORs each block down to one bit) loses nothing.
pub fn fits_2x2(char_bits: u64) -> bool {
    BITMASKS_U64
        .iter()
        .all(|mask| char_bits & mask == 0 || char_bits & mask == *mask)
}

/// True when every pair of character rows is identical, so the 1x2 row
/// encoding (which keeps rows 0, 2, 4 and 6 and duplicates them) loses nothing.
pub fn fits_1x2(char_bits: u64) -> bool {
    let row = |row_index: u32| ((char_bits >> (56 - row_index * 8)) & 0xFF) as u8;
    row(0) == row(1) && row(2) == row(3) && row(4) == row(5) && row(6) == row(7)
}

/// Pick the most compressed encoding that represents every glyph losslessly:
/// try 2x2, then 1x2, then fall back to the raw 1x1 encoding.
pub fn best_encoding(glyphs: impl IntoIterator<Item = u64>) -> CharEncoding {
    let glyphs = glyphs.into_iter().collect::<Vec<_>>();
    if glyphs.iter().all(|glyph| fits_2x2(*glyph)) {
        CharEncoding::TwoByTwo
    } else if glyphs.iter().all(|glyph| fits_1x2(*glyph)) {
        CharEncoding::OneByTwo
    } else {
        CharEncoding::OneByOne
    }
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

    #[test]
    fn one_by_one_is_the_identity() {
        for glyph in [0_u64, 0x8000_0000_0000_0000, 0x11AA_22BB_33CC_44DD, u64::MAX] {
            assert_eq!(encode_char_1x1(glyph), glyph);
            assert_eq!(decode_char_1x1(encode_char_1x1(glyph)), glyph);
        }
    }

    #[test]
    fn fits_2x2_accepts_uniform_blocks_and_rejects_mixed_ones() {
        // Solid and empty glyphs have only uniform 2x2 blocks.
        assert!(fits_2x2(u64::MAX));
        assert!(fits_2x2(0));
        // A lone set pixel makes its 2x2 block mixed.
        assert!(!fits_2x2(0x8000_0000_0000_0000));
    }

    #[test]
    fn fits_1x2_accepts_duplicated_rows_and_rejects_distinct_ones() {
        // Rows duplicated pairwise.
        assert!(fits_1x2(0x1111_2222_3333_4444));
        assert!(fits_1x2(u64::MAX));
        assert!(fits_1x2(0));
        // Distinct adjacent rows.
        assert!(!fits_1x2(0x11AA_22BB_33CC_44DD));
    }

    #[test]
    fn best_encoding_tries_2x2_then_1x2_then_1x1() {
        // Everything 2x2-compatible picks the smallest encoding.
        assert_eq!(best_encoding([u64::MAX, 0]), CharEncoding::TwoByTwo);
        // A 1x2-only glyph (duplicated rows, mixed horizontal blocks) rules out
        // 2x2 but still fits 1x2.
        let one_by_two_only = 0x8080_0000_0000_0000_u64;
        assert!(fits_1x2(one_by_two_only) && !fits_2x2(one_by_two_only));
        assert_eq!(best_encoding([u64::MAX, one_by_two_only]), CharEncoding::OneByTwo);
        // A glyph with distinct rows rules out both compressions.
        assert_eq!(
            best_encoding([0x11AA_22BB_33CC_44DD_u64]),
            CharEncoding::OneByOne
        );
    }
}
