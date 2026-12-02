use c64_assembler::{
    builder::{ApplicationBuilder, FunctionBuilder, InstructionBuilder, ModuleBuilder},
    Module,
};

use super::loader_regular::IEC_TIMER_LATCH_LO;
use crate::command::DecoderModule;

/// Number of vertical refreshes per encoded frame: the authored 50/4 = 12.5 fps.
pub const REFRESHES_PER_FRAME: u8 = 4;

/// Maximum sector bytes that may be received between two raster refreshes.
///
/// Only `LOADER_IEC_STATE_RECV` is counted. Each receive is a complete IEC byte
/// handshake, so stopping between bytes is safe: the bus state lives in
/// `LOADER_IEC_*` and the drive waits for the host. When the budget is spent the
/// loader pauses its timers and yields the rest of the refresh interval to frame
/// decoding and future music IRQ work. The raster IRQ resets the budget and
/// resumes the loader at the next refresh boundary.
///
/// Command and send phases are deliberately not budgeted. They are short, but
/// their wait loops count NMI phases, so throttling them would turn a 255-phase
/// timeout into seconds instead of milliseconds.
///
/// This is deliberately a small number: the point is to cap the loader's share
/// of the CPU, not to maximise transfer speed. A larger value shortens a load
/// but increases the chance of a visible stutter. Four receives can consume the
/// whole refresh interval once the drive's bit clock is included, so two is the
/// first value that leaves measurable decode time; the pass-boundary loop hides
/// the slower background transfer by replaying the previous act.
pub const LOADER_PHASES_PER_REFRESH: u8 = 2;

pub trait RefreshBuilder {
    fn add_refresh_addresses(&mut self) -> &mut Self;
}

impl RefreshBuilder for ApplicationBuilder {
    fn add_refresh_addresses(&mut self) -> &mut Self {
        self.define_address("C64_IRQ_VECTOR", 0x0314)
            .define_address("C64_NMI_VECTOR", 0x0318)
            .define_address("C64_IRQ_EPLOGUE", 0xEA81)
            .define_address("CIA1_IRQ_CONTROL", 0xDC0D)
            .define_address("CIA2_IRQ_CONTROL", 0xDD0D)
            .define_address("CIA2_TIMER_A_LO", 0xDD04)
            .define_address("CIA2_TIMER_A_HI", 0xDD05)
            .define_address("ENGINE_NMI_ACTIVE", 0x3E31)
            .define_address("ENGINE_NMI_TIMER_B_PENDING", 0x3E34)
            .define_address("REFRESH_WAIT_COUNT", 0x3E2F)
            .define_address("REFRESH_LATE_FRAMES", 0x3E39)
            .define_address("REFRESH_STOLEN_REFRESHES", 0x3E3A)
            .define_address("LOADER_PHASES_LEFT", 0x3E3C)
            .define_address("LOADER_PHASE_SKIPS", 0x3E3D)
            .define_address("LOADER_PAUSED", 0x3E3E)
    }
}

pub struct Refresh {}

impl DecoderModule for Refresh {
    fn module() -> Module {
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
                    .label("engine__refresh__nmi_vector_save")
                    .comment("Original KERNAL NMI vector, restored on deinit.")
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
                        "without IRQ support in the 6502 emulator. It also opens a new loader",
                        "budget at every refresh boundary and resumes a loader that paused",
                        "when the previous budget was spent.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .lda_imm(LOADER_PHASES_PER_REFRESH)
                            .sta_addr("LOADER_PHASES_LEFT")
                            .lda_addr("LOADER_PAUSED")
                            .beq_addr("engine__refresh__on_refresh__resume_done")
                            .comment("Resume only from the maskable raster IRQ, never re-entrantly from an NMI.")
                            .lda_addr("ENGINE_NMI_ACTIVE")
                            .bne_addr("engine__refresh__on_refresh__resume_done")
                            .lda_imm(0)
                            .sta_addr("LOADER_PAUSED")
                            .sta_addr("ENGINE_NMI_TIMER_B_PENDING")
                            .sta_addr("CIA2_TIMER_B_CONTROL")
                            .lda_imm(IEC_TIMER_LATCH_LO)
                            .sta_addr("CIA2_TIMER_A_LO")
                            .lda_imm(0)
                            .sta_addr("CIA2_TIMER_A_HI")
                            .comment("Acknowledge stale timer flags, then start Timer A for the next phase.")
                            .lda_addr("CIA2_IRQ_CONTROL")
                            .lda_imm(0b1000_0001)
                            .sta_addr("CIA2_IRQ_CONTROL")
                            .lda_imm(0b0000_0001)
                            .sta_addr("CIA2_TIMER_A_CONTROL")
                            .label("engine__refresh__on_refresh__resume_done")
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
                    .name("engine__refresh__irq")
                    .doc(&[
                        "VIC raster IRQ handler, installed in $0314/$0315.",
                        "",
                        "Fires once per frame at raster line 0 on both PAL and NTSC.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .jsr_addr("engine__refresh__on_refresh")
                            .comment("Acknowledge all VIC IRQ latches, including sprites and raster.")
                            .lda_imm(0b1111_1111)
                            .sta_addr("VIC2_IRQ_STATUS")
                            .comment("KERNAL: restore A/X/Y and RTI.")
                            .jmp_addr("C64_IRQ_EPLOGUE")
                            .build(),
                    )
                    .build(),
            )
            .function(
                FunctionBuilder::default()
                    .name("engine__refresh__init")
                    .doc(&[
                        "Install the raster IRQ/NMI hooks and arm the refresh countdown.",
                        "",
                        "Call after VIC bank/memory setup and before engine__play. The NMI guard",
                        "and Timer B handoff flag are reset here so a warm start cannot inherit",
                        "a stale one-shot schedule.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .sei()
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
                            .comment("Stop CIA2 timers and mask their IRQ sources before installing the NMI hook.")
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
                            .comment("Reset the NMI re-entrancy guard, Timer B handoff, and refresh counters.")
                            .lda_imm(0)
                            .sta_addr("ENGINE_NMI_ACTIVE")
                            .sta_addr("ENGINE_NMI_TIMER_B_PENDING")
                            .sta_addr("REFRESH_LATE_FRAMES")
                            .sta_addr("REFRESH_STOLEN_REFRESHES")
                            .sta_addr("LOADER_PHASE_SKIPS")
                            .sta_addr("LOADER_PAUSED")
                            .lda_imm(LOADER_PHASES_PER_REFRESH)
                            .sta_addr("LOADER_PHASES_LEFT")
                            .comment("CIA2 Timer A is an NMI source; install its vector separately.")
                            .lda_addr("C64_NMI_VECTOR")
                            .sta_addr("engine__refresh__nmi_vector_save")
                            .lda_addr_offs("C64_NMI_VECTOR", 1)
                            .sta_addr_offs("engine__refresh__nmi_vector_save", 1)
                            .lda_imm_low("engine__irq__nmi_handler")
                            .sta_addr("C64_NMI_VECTOR")
                            .lda_imm_high("engine__irq__nmi_handler")
                            .sta_addr_offs("C64_NMI_VECTOR", 1)
                            .lda_imm(0)
                            .sta_addr("VIC2_RASTER")
                            .comment("Enable raster IRQ source (bit 0); bits 1-3 are other VIC sources.")
                            .lda_imm(0b0000_0001)
                            .sta_addr("VIC2_IRQ_ENABLE")
                            .comment("Four refreshes per frame implement the authored 50/4 framerate.")
                            .lda_imm(REFRESHES_PER_FRAME)
                            .sta_addr("engine__refresh__remaining")
                            .cli()
                            .rts()
                            .build(),
                    )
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
                            .lda_addr("engine__refresh__nmi_vector_save")
                            .sta_addr("C64_NMI_VECTOR")
                            .lda_addr_offs("engine__refresh__nmi_vector_save", 1)
                            .sta_addr_offs("C64_NMI_VECTOR", 1)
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
                        "Polls the live countdown byte, so refreshes that arrive while decoding are",
                        "already accounted for. When it reaches 0, the countdown is increased by 4",
                        "and the next frame can start immediately. Entering with 0 is recorded in",
                        "REFRESH_LATE_FRAMES so loader/NMI overhead is observable.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .lda_addr("engine__refresh__remaining")
                            .bne_addr("engine__refresh__wait__poll")
                            .inc_addr("REFRESH_LATE_FRAMES")
                            .label("engine__refresh__wait__poll")
                            .lda_addr("engine__refresh__remaining")
                            .bne_addr("engine__refresh__wait__poll")
                            .lda_imm(REFRESHES_PER_FRAME)
                            .sta_addr("engine__refresh__remaining")
                            .rts()
                            .build(),
                    )
                    .build(),
            )
            .build()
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
