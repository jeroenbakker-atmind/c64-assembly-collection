use c64_assembler::{builder::FunctionBuilder, builder::InstructionBuilder, builder::ModuleBuilder, Module};

use super::loader_regular::{IEC_TIMER_LATCH_LO, LOADER_IEC_STATE_RECV, TIMER_B_REARM_DELAY};
use super::LOADER_STATUS_BUSY;
use crate::command::DecoderModule;

/// Border colors used as a runtime trace of interrupt ownership.
///
/// The colors are deliberately sticky: each state leaves the last color on the
/// border until another state overwrites it, so a long loader phase is visible
/// as a band instead of disappearing between NMIs.
pub const TRACE_COLOR_DECODE: u8 = 0; // black
pub const TRACE_COLOR_RASTER: u8 = 7; // yellow
pub const TRACE_COLOR_RASTER_OTHER: u8 = 14; // light blue
pub const TRACE_COLOR_STOLEN_RASTER: u8 = 10; // light red
pub const TRACE_COLOR_NMI_ENTRY: u8 = 4; // purple
pub const TRACE_COLOR_LOADER_PHASE: u8 = 2; // red
pub const TRACE_COLOR_TIMER_B: u8 = 8; // orange
pub const TRACE_COLOR_NESTED_NMI: u8 = 9; // brown
pub const TRACE_COLOR_NMI_IDLE: u8 = 12; // medium grey
pub const TRACE_COLOR_BUDGET_SKIP: u8 = 5; // green

/// Owns the two engine interrupt hooks.
///
/// Raster refresh pacing uses the maskable IRQ vector at `$0314`; the KERNAL
/// IRQ entry saves A/X/Y before calling `engine__irq__handler`, and
/// `engine__irq__epilogue` restores them. The KERNAL NMI entry at `$FE43` is
/// only `SEI; JMP ($0318)`: it does not save registers and does not acknowledge
/// CIA flags. `engine__irq__nmi_handler` therefore saves A/X/Y itself, reads
/// CIA2 ICR to acknowledge the timer flag, and returns with `RTI`.
///
/// Both handlers write a border color at each decision point. This is a
/// diagnostic trace: raster work is yellow, raster work stolen by a loader NMI
/// is light red, a loader phase is red, a refused loader phase is green, the
/// Timer B restart is orange, a nested NMI is brown, and decode resets the
/// border to black.
pub struct Irq {}

impl DecoderModule for Irq {
    fn module() -> Module {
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
                    .name("engine__irq__nmi_handler")
                    .doc(&[
                        "CIA2 Timer A NMI handler, installed in $0318.",
                        "",
                        "The KERNAL NMI entry only executes SEI and JMP ($0318), so this handler",
                        "owns the register frame. A is pushed before the re-entrancy guard is",
                        "incremented; X/Y are pushed only for the owner that runs a loader phase.",
                        "Reading CIA2 ICR acknowledges the timer flag. The owner records the Timer",
                        "B handoff in ENGINE_NMI_TIMER_B_PENDING so the next entry can distinguish",
                        "the one-shot restart from a Timer A phase.",
                        "",
                        "Both timers are stopped at entry. The owner runs one loader phase while",
                        "the per-refresh budget allows it, then arms one-shot Timer B instead of",
                        "restarting Timer A before its own return. Timer B's NMI arrives after the",
                        "owner has returned and restarts Timer A for the next phase.",
                        "",
                        "The budget gates only the sector-receive state, where one NMI polls a",
                        "complete drive byte and can hold the CPU for milliseconds. Command and",
                        "send phases run unbudgeted: they are short, and their waiting loops count",
                        "NMIs, so pausing them would stretch a single timeout to seconds.",
                        "",
                        "When the budget is spent, the loader timers stay stopped and the handler",
                        "returns without arming Timer B. The next raster refresh opens a new budget",
                        "and resumes Timer A, so the loader can never monopolise the CPU for a",
                        "whole refresh interval.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .pha()
                            .inc_addr("ENGINE_NMI_ACTIVE")
                            .lda_imm(TRACE_COLOR_NMI_ENTRY)
                            .sta_addr("VIC2_BORDER_COLOR")
                            .lda_imm(0)
                            .sta_addr("CIA2_TIMER_A_CONTROL")
                            .sta_addr("CIA2_TIMER_B_CONTROL")
                            .lda_addr("CIA2_IRQ_CONTROL")
                            .comment("Loader NMIs fire far more often than the raster IRQ.")
                            .comment("Service a pending raster latch here so frame pacing continues")
                            .comment("while a load postpones the lower-priority IRQ. The raster")
                            .comment("handler skips the decrement once this path acknowledges it.")
                            .lda_addr("VIC2_IRQ_STATUS")
                            .and_imm(0b0000_0001)
                            .beq_addr("engine__irq__nmi_handler__no_raster")
                            .inc_addr("REFRESH_STOLEN_REFRESHES")
                            .lda_imm(TRACE_COLOR_STOLEN_RASTER)
                            .sta_addr("VIC2_BORDER_COLOR")
                            .jsr_addr("engine__refresh__on_refresh")
                            .lda_imm(0b1111_1111)
                            .sta_addr("VIC2_IRQ_STATUS")
                            .label("engine__irq__nmi_handler__no_raster")
                            .lda_addr("ENGINE_NMI_ACTIVE")
                            .cmp_imm(1)
                            .bne_addr("engine__irq__nmi_handler__nested")
                            .lda_addr("ENGINE_NMI_TIMER_B_PENDING")
                            .bne_addr("engine__irq__nmi_handler__timer_b")
                            .lda_addr("LOADER_IEC_STATE")
                            .cmp_imm(LOADER_IEC_STATE_RECV)
                            .bne_addr("engine__irq__nmi_handler__run_phase")
                            .comment("A blocking wait_loaded has no playback to protect.")
                            .lda_addr("LOADER_UNTHROTTLED")
                            .bne_addr("engine__irq__nmi_handler__run_phase")
                            .lda_addr("LOADER_PHASES_LEFT")
                            .beq_addr("engine__irq__nmi_handler__budget_exhausted")
                            .dec_addr("LOADER_PHASES_LEFT")
                            .comment("Only the sector-receive state is budgeted: command/send phases")
                            .comment("are short, and their waits count NMI phases, so throttling")
                            .comment("them would stretch a single timeout from ms to seconds.")
                            .label("engine__irq__nmi_handler__run_phase")
                            .txa()
                            .pha()
                            .tya()
                            .pha()
                            .lda_imm(TRACE_COLOR_LOADER_PHASE)
                            .sta_addr("VIC2_BORDER_COLOR")
                            .jsr_addr("engine__loader__on_irq")
                            .jmp_addr("engine__irq__nmi_handler__owner_done")
                            .label("engine__irq__nmi_handler__budget_exhausted")
                            .inc_addr("LOADER_PHASE_SKIPS")
                            .lda_imm(TRACE_COLOR_BUDGET_SKIP)
                            .sta_addr("VIC2_BORDER_COLOR")
                            .comment("Pause the loader until the next raster refresh opens a new budget.")
                            .lda_addr("LOADER_STATUS")
                            .and_imm(LOADER_STATUS_BUSY)
                            .beq_addr("engine__irq__nmi_handler__budget_done")
                            .lda_imm(1)
                            .sta_addr("LOADER_PAUSED")
                            .label("engine__irq__nmi_handler__budget_done")
                            .lda_imm(0)
                            .sta_addr("ENGINE_NMI_ACTIVE")
                            .sta_addr("ENGINE_NMI_TIMER_B_PENDING")
                            .sta_addr("CIA2_TIMER_A_CONTROL")
                            .sta_addr("CIA2_TIMER_B_CONTROL")
                            .comment("Only A was pushed on this path, so do not use the X/Y epilogue.")
                            .pla()
                            .rti()
                            .label("engine__irq__nmi_handler__nested")
                            .lda_imm(TRACE_COLOR_NESTED_NMI)
                            .sta_addr("VIC2_BORDER_COLOR")
                            .dec_addr("ENGINE_NMI_ACTIVE")
                            .pla()
                            .rti()
                            .label("engine__irq__nmi_handler__timer_b")
                            .lda_imm(TRACE_COLOR_TIMER_B)
                            .sta_addr("VIC2_BORDER_COLOR")
                            .lda_imm(0)
                            .sta_addr("ENGINE_NMI_TIMER_B_PENDING")
                            .lda_imm(0b0000_0010)
                            .sta_addr("CIA2_IRQ_CONTROL")
                            .lda_imm(0)
                            .sta_addr("CIA2_TIMER_B_CONTROL")
                            .lda_imm(IEC_TIMER_LATCH_LO)
                            .sta_addr("CIA2_TIMER_A_LO")
                            .lda_imm(0)
                            .sta_addr("CIA2_TIMER_A_HI")
                            .lda_imm(0b1000_0001)
                            .sta_addr("CIA2_IRQ_CONTROL")
                            .lda_imm(0b0000_0001)
                            .sta_addr("CIA2_TIMER_A_CONTROL")
                            .dec_addr("ENGINE_NMI_ACTIVE")
                            .pla()
                            .rti()
                            .label("engine__irq__nmi_handler__owner_done")
                            .lda_addr("LOADER_STATUS")
                            .and_imm(LOADER_STATUS_BUSY)
                            .beq_addr("engine__irq__nmi_handler__idle")
                            .lda_imm(0)
                            .sta_addr("CIA2_TIMER_A_CONTROL")
                            .lda_imm(TIMER_B_REARM_DELAY)
                            .sta_addr("CIA2_TIMER_B_LO")
                            .lda_imm(0)
                            .sta_addr("CIA2_TIMER_B_HI")
                            .lda_imm(0b0000_0010)
                            .sta_addr("CIA2_IRQ_CONTROL")
                            .lda_imm(0b1000_0010)
                            .sta_addr("CIA2_IRQ_CONTROL")
                            .lda_imm(1)
                            .sta_addr("ENGINE_NMI_TIMER_B_PENDING")
                            .lda_imm(0b0000_1001)
                            .sta_addr("CIA2_TIMER_B_CONTROL")
                            .jmp_addr("engine__irq__nmi_handler__clear_guard")
                            .label("engine__irq__nmi_handler__idle")
                            .lda_imm(TRACE_COLOR_NMI_IDLE)
                            .sta_addr("VIC2_BORDER_COLOR")
                            .label("engine__irq__nmi_handler__clear_guard")
                            .lda_imm(0)
                            .sta_addr("ENGINE_NMI_ACTIVE")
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
                        "Service raster refresh pacing from the VIC raster IRQ.",
                        "",
                        "The VIC raster latch is bit 0; bit 7 is only the global IRQ flag and",
                        "stays set while any enabled VIC source is pending. Acknowledge every",
                        "VIC source on every entry, but decrement the refresh countdown only when",
                        "the raster latch was set. Leaving another latch set can hold the IRQ line",
                        "and starve frame playback. CIA2 Timer A is an NMI source and is",
                        "serviced by `engine__irq__nmi_handler`.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .lda_addr("VIC2_IRQ_STATUS")
                            .and_imm(0b0000_0001)
                            .beq_addr("engine__irq__handler__other_source")
                            .lda_imm(TRACE_COLOR_RASTER)
                            .sta_addr("VIC2_BORDER_COLOR")
                            .jsr_addr("engine__refresh__on_refresh")
                            .jmp_addr("engine__irq__handler__clear_latches")
                            .label("engine__irq__handler__other_source")
                            .lda_imm(TRACE_COLOR_RASTER_OTHER)
                            .sta_addr("VIC2_BORDER_COLOR")
                            .label("engine__irq__handler__clear_latches")
                            .lda_imm(0b1111_1111)
                            .sta_addr("VIC2_IRQ_STATUS")
                            .jmp_addr("engine__irq__epilogue")
                            .build(),
                    )
                    .build(),
            )
            .build()
    }
}
