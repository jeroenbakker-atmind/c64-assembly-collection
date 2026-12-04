use c64_assembler::{
    builder::{ApplicationBuilder, FunctionBuilder, InstructionBuilder, ModuleBuilder},
    Module,
};

use crate::command::DecoderModule;

/// Number of vertical refreshes per encoded frame: the authored 50/4 = 12.5 fps.
pub const REFRESHES_PER_FRAME: u8 = 4;

/// Leave at least this many refreshes on the countdown before offering slack to
/// the cooperative loader.
///
/// A boundary is 20 ms on PAL. Keeping one refresh in reserve means a single
/// loader step can never cross the next frame deadline, even when a receive
/// byte takes a couple of milliseconds. If decode already consumed the frame,
/// the countdown is at 1 or 0 and the loader is not stepped at all.
pub const LOADER_SLACK_RESERVE_REFRESHES: u8 = 1;

pub trait RefreshBuilder {
    fn add_refresh_addresses(&mut self) -> &mut Self;
}

impl RefreshBuilder for ApplicationBuilder {
    fn add_refresh_addresses(&mut self) -> &mut Self {
        self.define_address("C64_IRQ_VECTOR", 0x0314)
            .define_address("C64_IRQ_EPLOGUE", 0xEA81)
            .define_address("CIA1_IRQ_CONTROL", 0xDC0D)
            .define_address("CIA2_IRQ_CONTROL", 0xDD0D)
            .define_address("CIA2_TIMER_A_LO", 0xDD04)
            .define_address("CIA2_TIMER_A_HI", 0xDD05)
            .define_address("REFRESH_WAIT_COUNT", 0x3E2F)
            .define_address("REFRESH_LATE_FRAMES", 0x3E39)
    }
}

pub struct Refresh {}

impl Refresh {
    /// Build the refresh module. `debug` keeps the late-frame counter; release
    /// builds omit debug-only bookkeeping entirely.
    pub fn module_with_debug(debug: bool) -> Module {
        let mut wait = InstructionBuilder::default();
        wait.lda_addr("engine__refresh__remaining")
            .bne_addr("engine__refresh__wait__poll");
        if debug {
            wait.inc_addr("REFRESH_LATE_FRAMES");
        }
        wait.label("engine__refresh__wait__poll")
            .lda_addr("engine__refresh__remaining")
            .beq_addr("engine__refresh__wait__done")
            .cmp_imm(LOADER_SLACK_RESERVE_REFRESHES + 1)
            .bcc_addr("engine__refresh__wait__spin")
            .comment("The frame is decoded and a full refresh is still reserved:")
            .comment("offer one bounded loader step to the leftover slack.")
            .jsr_addr("engine__loader__step")
            .jmp_addr("engine__refresh__wait__poll")
            .label("engine__refresh__wait__spin")
            .lda_addr("engine__refresh__remaining")
            .bne_addr("engine__refresh__wait__spin")
            .label("engine__refresh__wait__done")
            .lda_imm(REFRESHES_PER_FRAME)
            .sta_addr("engine__refresh__remaining")
            .rts();

        let mut init = InstructionBuilder::default();
        init.sei()
            .comment("Save the KERNAL IRQ vector for deinit.")
            .lda_addr("C64_IRQ_VECTOR")
            .sta_addr("engine__refresh__irq_vector_save")
            .lda_addr_offs("C64_IRQ_VECTOR", 1)
            .sta_addr_offs("engine__refresh__irq_vector_save", 1)
            .comment("Disable CIA-1 IRQ sources and acknowledge pending CIA IRQs.")
            .lda_imm(0b0111_1111)
            .sta_addr("CIA1_IRQ_CONTROL")
            .lda_addr("CIA1_IRQ_CONTROL")
            .lda_addr("CIA2_IRQ_CONTROL")
            .comment("Stop CIA2 timers and mask their IRQ sources: loading is polled.")
            .lda_imm(0)
            .sta_addr("CIA2_TIMER_A_CONTROL")
            .sta_addr("CIA2_TIMER_B_CONTROL")
            .lda_imm(0b0000_0011)
            .sta_addr("CIA2_IRQ_CONTROL")
            .lda_addr("CIA2_IRQ_CONTROL")
            .comment("Keep raster bit 8 of $D011 clear.")
            .lda_addr("VIC2_CONTROL_1")
            .and_imm(0b0111_1111)
            .sta_addr("VIC2_CONTROL_1")
            .comment("Clear all VIC IRQ latches before enabling the raster source.")
            .lda_imm(0b1111_1111)
            .sta_addr("VIC2_IRQ_STATUS")
            .comment("Install the handler and compare against raster line 0.")
            .lda_imm_low("engine__irq__handler")
            .sta_addr("C64_IRQ_VECTOR")
            .lda_imm_high("engine__irq__handler")
            .sta_addr_offs("C64_IRQ_VECTOR", 1)
            .lda_imm(0);
        if debug {
            init.sta_addr("REFRESH_LATE_FRAMES");
        }
        init.sta_addr("VIC2_RASTER")
            .comment("Enable raster IRQ source (bit 0); bits 1-3 are other VIC sources.")
            .lda_imm(0b0000_0001)
            .sta_addr("VIC2_IRQ_ENABLE")
            .comment("Four refreshes per frame implement the authored 50/4 framerate.")
            .lda_imm(REFRESHES_PER_FRAME)
            .sta_addr("engine__refresh__remaining")
            .cli()
            .rts();

        ModuleBuilder::default()
            .name("engine__refresh")
            .instructions(
                InstructionBuilder::default()
                    .label("engine__refresh__remaining")
                    .comment("Refreshes still owed to the current frame; 0 means the interval completed.")
                    .raw(&[REFRESHES_PER_FRAME])
                    .label("engine__refresh__irq_vector_save")
                    .comment("Original KERNAL IRQ vector, restored on deinit.")
                    .raw(&[0x00; 2])
                    .build(),
            )
            .function(
                FunctionBuilder::default()
                    .name("engine__refresh__on_refresh")
                    .doc(&[
                        "Subtract one refresh from the countdown, saturating at zero.",
                        "",
                        "The ISR calls this as a subroutine so the countdown can be tested",
                        "without IRQ support in the 6502 emulator. It deliberately does no",
                        "loader work: disk timing must never run from the real-time path.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .lda_addr("engine__refresh__remaining")
                            .beq_addr("engine__refresh__on_refresh__done")
                            .comment("Never wrap 0 to 255: that would stall for 255 refreshes.")
                            .dec_addr("engine__refresh__remaining")
                            .label("engine__refresh__on_refresh__done")
                            .rts()
                            .build(),
                    )
                    .build(),
            )
            .function(
                FunctionBuilder::default()
                    .name("engine__refresh__init")
                    .doc(&[
                        "Install the raster IRQ hook and arm the refresh countdown.",
                        "",
                        "Call after VIC bank/memory setup and before engine__play. CIA2 timers",
                        "are stopped and masked so no loader NMI can exist. The loader is",
                        "polled from the frame wait instead of owning an interrupt.",
                    ])
                    .instructions(init.build())
                    .build(),
            )
            .function(
                FunctionBuilder::default()
                    .name("engine__refresh__deinit")
                    .doc(&["Disable the raster IRQ and restore the original KERNAL IRQ vector."])
                    .instructions(
                        InstructionBuilder::default()
                            .sei()
                            .lda_imm(0)
                            .sta_addr("VIC2_IRQ_ENABLE")
                            .lda_imm(0b1111_1111)
                            .sta_addr("VIC2_IRQ_STATUS")
                            .lda_addr("engine__refresh__irq_vector_save")
                            .sta_addr("C64_IRQ_VECTOR")
                            .lda_addr_offs("engine__refresh__irq_vector_save", 1)
                            .sta_addr_offs("C64_IRQ_VECTOR", 1)
                            .cli()
                            .rts()
                            .build(),
                    )
                    .build(),
            )
            .function(
                FunctionBuilder::default()
                    .name("engine__refresh__wait")
                    .doc(&[
                        "Wait for the refreshes still owed to the current frame.",
                        "",
                        "The frame has already been decoded, so the remaining countdown is",
                        "free time. While at least one refresh is still reserved, run one",
                        "bounded loader step per loop and re-check. When only the reserve",
                        "remains, spin until the boundary. This makes disk progress purely",
                        "best-effort: a frame that needs all four refreshes never yields any",
                        "loader time, and a loader step can never push the next frame late.",
                        "",
                        "Entering with 0 is recorded in REFRESH_LATE_FRAMES in debug builds.",
                    ])
                    .instructions(wait.build())
                    .build(),
            )
            .build()
    }
}

impl DecoderModule for Refresh {
    fn module() -> Module {
        Self::module_with_debug(false)
    }
}

/// Standalone `wait_n` primitive so CPU tests can stub `engine__refresh__wait`.
pub struct RefreshWaitN {}

impl DecoderModule for RefreshWaitN {
    fn module() -> Module {
        ModuleBuilder::default()
            .name("engine__refresh__wait_n")
            .function(
                FunctionBuilder::default()
                    .name("engine__refresh__wait_n")
                    .doc(&[
                        "Wait A refresh intervals by calling `engine__refresh__wait` A times.",
                        "",
                        "Each call waits for the refreshes still owed by the current frame,",
                        "so sequential calls impose n * REFRESHES_PER_FRAME raster refreshes.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .sta_addr("REFRESH_WAIT_COUNT")
                            .label("engine__refresh__wait_n__next")
                            .lda_addr("REFRESH_WAIT_COUNT")
                            .beq_addr("engine__refresh__wait_n__done")
                            .jsr_addr("engine__refresh__wait")
                            .dec_addr("REFRESH_WAIT_COUNT")
                            .jmp_addr("engine__refresh__wait_n__next")
                            .label("engine__refresh__wait_n__done")
                            .rts()
                            .build(),
                    )
                    .build(),
            )
            .build()
    }
}
