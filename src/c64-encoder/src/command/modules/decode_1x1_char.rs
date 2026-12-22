use c64_assembler::{
    builder::{FunctionBuilder, InstructionBuilder, ModuleBuilder},
    Module,
};

use crate::command::DecoderModule;

pub struct Decode1x1Char {}

impl DecoderModule for Decode1x1Char {
    fn module() -> Module {
        ModuleBuilder::default()
            .name("Decode 1x1 encoded char")
            .function(
                FunctionBuilder::default()
                    .name("char__decode_1x1")
                    .doc(&[
                        "Decodes a 1x1 encoded character referenced by 'CHAR_DECODE_SRC_PTR'",
                        "and writes the decoded character in the memory address referenced by",
                        "'CHAR_DECODE_DST_PTR'.",
                        "",
                        "The source holds the eight character rows verbatim; each byte is copied",
                        "straight to one character row with no expansion, so per-pixel detail",
                        "survives to the charset.",
                        "",
                        "Uses Accumulator, Y indexer.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .ldy_imm(0)
                            .comment("Copy the eight source rows straight to the destination.")
                            .lda_ind_y("CHAR_DECODE_SRC_PTR")
                            .sta_ind_y("CHAR_DECODE_DST_PTR")
                            .iny()
                            .lda_ind_y("CHAR_DECODE_SRC_PTR")
                            .sta_ind_y("CHAR_DECODE_DST_PTR")
                            .iny()
                            .lda_ind_y("CHAR_DECODE_SRC_PTR")
                            .sta_ind_y("CHAR_DECODE_DST_PTR")
                            .iny()
                            .lda_ind_y("CHAR_DECODE_SRC_PTR")
                            .sta_ind_y("CHAR_DECODE_DST_PTR")
                            .iny()
                            .lda_ind_y("CHAR_DECODE_SRC_PTR")
                            .sta_ind_y("CHAR_DECODE_DST_PTR")
                            .iny()
                            .lda_ind_y("CHAR_DECODE_SRC_PTR")
                            .sta_ind_y("CHAR_DECODE_DST_PTR")
                            .iny()
                            .lda_ind_y("CHAR_DECODE_SRC_PTR")
                            .sta_ind_y("CHAR_DECODE_DST_PTR")
                            .iny()
                            .lda_ind_y("CHAR_DECODE_SRC_PTR")
                            .sta_ind_y("CHAR_DECODE_DST_PTR")
                            .rts()
                            .build(),
                    )
                    .build(),
            )
            .build()
    }
}
