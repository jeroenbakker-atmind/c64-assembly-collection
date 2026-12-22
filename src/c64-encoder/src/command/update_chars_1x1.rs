use c64_assembler::{
    builder::{FunctionBuilder, InstructionBuilder, ModuleBuilder},
    Module,
};

use crate::{
    charmap::encoding::encode_char_1x1,
    encoder::{writer::Writer, Encoder},
};

use super::{modules::CurrentPtrMacros, DecoderModule};

#[derive(Default, Debug, Clone)]
pub struct UpdateChars1x1Encoded {
    pub chars: Vec<UpdateChar1x1>,
}
#[derive(Default, Debug, Copy, Clone)]
pub struct UpdateChar1x1 {
    pub char: u8,
    pub data: u64,
}

impl Encoder for UpdateChar1x1 {
    fn byte_size(&self) -> usize {
        1 + 8
    }

    fn encode<'a>(&self, encoded_data: &'a mut [u8]) -> &'a mut [u8] {
        let mut encoded_data = encoded_data;
        let encoded_char = encode_char_1x1(self.data);
        encoded_data = encoded_data.add(&self.char).add(&encoded_char);

        encoded_data
    }
}

impl Encoder for UpdateChars1x1Encoded {
    fn byte_size(&self) -> usize {
        1 + self.chars.len() * UpdateChar1x1::default().byte_size()
    }

    fn encode<'a>(&self, encoded_data: &'a mut [u8]) -> &'a mut [u8] {
        let mut encoded_data = encoded_data;
        let num_chars = self.chars.len() as u8;
        encoded_data = encoded_data.add(&num_chars);
        for char in &self.chars {
            encoded_data = char.encode(encoded_data)
        }

        encoded_data
    }
}

impl DecoderModule for UpdateChars1x1Encoded {
    fn module() -> Module {
        ModuleBuilder::default()
            .name("update_chars_1x1")
            .function(
                FunctionBuilder::default()
                    .name("update_chars_1x1__process")
                    .instructions(
                        InstructionBuilder::default()
                            .lda_current_ptr_offs(1, "Load the number of characters to update.")
                            .pha()
                            .inc_current_ptr(2)
                            .label("update_chars_1x1__decode_next")
                            .lda_current_ptr_offs(0, "Load the character index to update.")
                            .comment("Calculate the destination address: CHARSET_PTR_PAGE0 + character * 8.")
                            .pha()
                            .asl_acc()
                            .asl_acc()
                            .asl_acc()
                            .sta_addr("CHAR_DECODE_DST_PTR")
                            .pla()
                            .comment("Shift 5 times to calculate the page of the character.")
                            .lsr_acc()
                            .lsr_acc()
                            .lsr_acc()
                            .lsr_acc()
                            .lsr_acc()
                            .clc()
                            .adc_imm_high("CHARSET_PTR_PAGE0")
                            .sta_addr_offs("CHAR_DECODE_DST_PTR", 1)
                            .inc_current_ptr(1)
                            .jsr_addr("char__decode_1x1")
                            .inc_current_ptr(8)
                            .pla()
                            .tax()
                            .dex()
                            .beq_addr("update_chars_1x1__exit")
                            .txa()
                            .pha()
                            .jmp_addr("update_chars_1x1__decode_next")
                            .label("update_chars_1x1__exit")
                            .rts()
                            .build(),
                    )
                    .build(),
            )
            .build()
    }
}
