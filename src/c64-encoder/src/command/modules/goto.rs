use c64_assembler::{
    builder::{FunctionBuilder, InstructionBuilder, ModuleBuilder},
    Module,
};

use crate::command::{modules::CurrentPtrMacros, DecoderModule};

pub struct Goto {}

impl DecoderModule for Goto {
    fn module() -> Module {
        ModuleBuilder::default()
            .name("goto")
            .function(
                FunctionBuilder::default()
                    .name("goto__process")
                    .doc(&[
                        "Point CURRENT_PTR at another resource offset.",
                        "",
                        "Payload: resource id, offset low, offset high. The handler does not",
                        "advance CURRENT_PTR; it replaces it via engine__resource__use.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .lda_current_ptr_offs(1, "Target resource id.")
                            .sta_addr("RESOURCE_SCRATCH_ID")
                            .lda_current_ptr_offs(2, "Target offset low byte.")
                            .tax()
                            .lda_current_ptr_offs(3, "Target offset high byte.")
                            .tay()
                            .lda_addr("RESOURCE_SCRATCH_ID")
                            .jmp_addr("engine__resource__use")
                            .build(),
                    )
                    .build(),
            )
            .build()
    }
}
