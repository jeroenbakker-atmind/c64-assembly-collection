use c64_assembler::{
    builder::{FunctionBuilder, InstructionBuilder, ModuleBuilder},
    Module,
};

use crate::command::DecoderModule;

pub struct Decode1x2Char {}

impl DecoderModule for Decode1x2Char {
    fn module() -> Module {
        ModuleBuilder::default()
            .name("Decode 1x2 encoded char")
            .function(
                FunctionBuilder::default()
                    .name("char__decode_1x2")
                    .doc(&[
                        "Decodes a 1x2 encoded character referenced by 'CHAR_DECODE_SRC_PTR'",
                        "and writes the decoded character in the memory address referenced by",
                        "'CHAR_DECODE_DST_PTR'.",
                        "",
                        "The source contains four unique row bytes. Each byte is written twice so",
                        "every stored row becomes two identical character rows.",
                        "",
                        "Uses Accumulator, Y indexer and the stack.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .ldy_imm(3)
                            .comment("Read the four source rows in reverse order onto the stack.")
                            .lda_ind_y("CHAR_DECODE_SRC_PTR")
                            .pha()
                            .dey()
                            .lda_ind_y("CHAR_DECODE_SRC_PTR")
                            .pha()
                            .dey()
                            .lda_ind_y("CHAR_DECODE_SRC_PTR")
                            .pha()
                            .dey()
                            .lda_ind_y("CHAR_DECODE_SRC_PTR")
                            .pha()
                            .ldy_imm(0)
                            .comment("Pop each row and write it to two consecutive character rows.")
                            .pla()
                            .sta_ind_y("CHAR_DECODE_DST_PTR")
                            .iny()
                            .sta_ind_y("CHAR_DECODE_DST_PTR")
                            .iny()
                            .pla()
                            .sta_ind_y("CHAR_DECODE_DST_PTR")
                            .iny()
                            .sta_ind_y("CHAR_DECODE_DST_PTR")
                            .iny()
                            .pla()
                            .sta_ind_y("CHAR_DECODE_DST_PTR")
                            .iny()
                            .sta_ind_y("CHAR_DECODE_DST_PTR")
                            .iny()
                            .pla()
                            .sta_ind_y("CHAR_DECODE_DST_PTR")
                            .iny()
                            .sta_ind_y("CHAR_DECODE_DST_PTR")
                            .rts()
                            .build(),
                    )
                    .build(),
            )
            .build()
    }
}
