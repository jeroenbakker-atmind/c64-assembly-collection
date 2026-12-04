use c64_assembler::{builder::FunctionBuilder, builder::InstructionBuilder, builder::ModuleBuilder, Module};

use crate::command::DecoderModule;

/// Border colors used as an optional build-time trace of interrupt ownership.
///
/// The colors are deliberately sticky: each state leaves the last color on the
/// border until another state overwrites it, so a long decode or loader phase
/// is visible as a band instead of disappearing between interrupts. Release
/// builds use `Irq::module_with_debug(false)` and contain no border writes.
pub const TRACE_COLOR_DECODE: u8 = 0; // black
pub const TRACE_COLOR_RASTER: u8 = 7; // yellow
pub const TRACE_COLOR_RASTER_OTHER: u8 = 14; // light blue

/// The raster refresh IRQ.
///
/// Raster refresh pacing uses the maskable IRQ vector at `$0314`; the KERNAL
/// IRQ entry saves A/X/Y before calling `engine__irq__handler`, and
/// `engine__irq__epilogue` restores them.
///
/// The real-time path owns the interrupt: the music tick runs first, then the
/// frame countdown. Disk loading is not part of this handler; it is a polled
/// main-loop step that only runs when the frame work has already finished and
/// there is refresh slack left. NMI is not used for loading, so the loader can
/// never preempt the raster/music path.
pub struct Irq {}

impl Irq {
    /// Build the raster handler. `debug` adds the border trace writes.
    pub fn module_with_debug(debug: bool) -> Module {
        let mut handler = InstructionBuilder::default();
        handler
            .jsr_addr("engine__music__tick")
            .lda_addr("VIC2_IRQ_STATUS")
            .and_imm(0b0000_0001)
            .beq_addr("engine__irq__handler__other_source");
        if debug {
            handler.lda_imm(TRACE_COLOR_RASTER).sta_addr("VIC2_BORDER_COLOR");
        }
        handler
            .jsr_addr("engine__refresh__on_refresh")
            .jmp_addr("engine__irq__handler__clear_latches")
            .label("engine__irq__handler__other_source");
        if debug {
            handler.lda_imm(TRACE_COLOR_RASTER_OTHER).sta_addr("VIC2_BORDER_COLOR");
        }
        handler
            .label("engine__irq__handler__clear_latches")
            .lda_imm(0b1111_1111)
            .sta_addr("VIC2_IRQ_STATUS")
            .jmp_addr("engine__irq__epilogue");

        ModuleBuilder::default()
            .name("engine__irq")
            .function(
                FunctionBuilder::default()
                    .name("engine__irq__epilogue")
                    .doc(&["Restore the registers saved by the KERNAL IRQ entry point and return."])
                    .instructions(
                        InstructionBuilder::default()
                            .pla()
                            .tay()
                            .pla()
                            .tax()
                            .pla()
                            .rti()
                            .build(),
                    )
                    .build(),
            )
            .function(
                FunctionBuilder::default()
                    .name("engine__irq__handler")
                    .doc(&[
                        "Service the real-time path from the VIC raster IRQ.",
                        "",
                        "The music tick runs before the refresh countdown so an audio driver",
                        "sees the most stable cadence the machine can provide. The VIC raster",
                        "latch is bit 0; bit 7 is only the global IRQ flag and stays set while",
                        "any enabled VIC source is pending. Acknowledge every VIC source on",
                        "every entry, but decrement the refresh countdown only when the raster",
                        "latch was set. Leaving another latch set can hold the IRQ line and",
                        "starve frame playback.",
                        "",
                        "Disk loading deliberately has no place here. The regular backend is",
                        "polled from the frame wait and from `engine__loader__wait_loaded`,",
                        "so a slow transfer delays only itself and never preempts music or",
                        "raster pacing.",
                    ])
                    .instructions(handler.build())
                    .build(),
            )
            .build()
    }
}

impl DecoderModule for Irq {
    fn module() -> Module {
        Self::module_with_debug(false)
    }
}
