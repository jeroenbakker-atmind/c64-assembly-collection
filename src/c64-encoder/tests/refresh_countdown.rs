use c64_assembler::{
    builder::{ApplicationBuilder, InstructionBuilder, ModuleBuilder},
    generator::{DasmGenerator, Generator, ProgramGenerator},
    validator::{AssemblerResult, Validator},
    Instructions,
};
use c64_encoder::command::modules::{EngineBuilder, Refresh, RefreshBuilder};
use mos6502::{
    cpu::CPU,
    instruction::Nmos6502,
    memory::{Bus, Memory},
};

const PROGRAM_ADDRESS: u16 = 0x0800;
const LOADER_STEP_CALLS: u16 = 0x3E40;

fn build_refresh_program(stub: Instructions, debug: bool) -> AssemblerResult<Vec<u8>> {
    // The wait routine offers slack to the cooperative loader. The machine
    // stubs make that call observable without pulling in a real backend.
    let machine_stubs = ModuleBuilder::default()
        .instructions(
            InstructionBuilder::default()
                .label("engine__loader__step")
                .inc_addr("LOADER_STEP_CALLS")
                .rts()
                .label("engine__irq__handler")
                .rts()
                .build(),
        )
        .build();
    let application = ApplicationBuilder::default()
        .add_refresh_addresses()
        .define_address("LOADER_STEP_CALLS", LOADER_STEP_CALLS)
        .define_address("CIA2_TIMER_A_CONTROL", 0xDD0E)
        .define_address("CIA2_TIMER_B_CONTROL", 0xDD0F)
        .include_vic2_defines()
        .module(ModuleBuilder::default().instructions(stub).build())
        .module(Refresh::module_with_debug(debug))
        .module(machine_stubs)
        .build()?;
    application.validate()?;
    ProgramGenerator::default().generate(application)
}

fn run_refresh_stub(stub: Instructions, debug: bool, remaining_address: u16, initial: u8) -> AssemblerResult<u8> {
    let program = build_refresh_program(stub, debug)?;
    let mut cpu = CPU::new(Memory::new(), Nmos6502);
    cpu.memory.set_bytes(PROGRAM_ADDRESS, &program[2..]);
    cpu.memory.set_byte(remaining_address, initial);
    cpu.registers.program_counter = PROGRAM_ADDRESS;
    cpu.run();
    Ok(cpu.memory.get_byte(remaining_address))
}

fn run_refresh_calls(initial: u8, calls: usize) -> AssemblerResult<u8> {
    let mut stub = InstructionBuilder::default();
    for _ in 0..calls {
        stub.jsr_addr("engine__refresh__on_refresh");
    }
    let stub_size = 3 * calls as u16;
    stub.raw(&[0xFF]);
    let remaining_address = PROGRAM_ADDRESS + stub_size + 1;
    run_refresh_stub(stub.build(), false, remaining_address, initial)
}

#[test]
fn refresh_countdown_saturates_at_zero() -> AssemblerResult<()> {
    // One refresh per IRQ; four refreshes implement the authored 50/4 framerate.
    assert_eq!(3, run_refresh_calls(4, 1)?);
    assert_eq!(1, run_refresh_calls(4, 3)?);
    assert_eq!(0, run_refresh_calls(4, 4)?);

    // Extra refreshes during a long decode must not wrap the byte to 255.
    assert_eq!(0, run_refresh_calls(0, 6)?);
    assert_eq!(0, run_refresh_calls(2, 5)?);
    Ok(())
}

#[test]
fn wait_reloads_four_refreshes_at_zero() -> AssemblerResult<()> {
    let stub = InstructionBuilder::default()
        .jsr_addr("engine__refresh__wait")
        .raw(&[0xFF])
        .build();
    let remaining_address = PROGRAM_ADDRESS + 3 + 1;
    assert_eq!(4, run_refresh_stub(stub, false, remaining_address, 0)?);
    Ok(())
}

#[test]
fn wait_without_slack_does_not_step_the_loader() -> AssemblerResult<()> {
    let stub = InstructionBuilder::default()
        .jsr_addr("engine__refresh__wait")
        .raw(&[0xFF])
        .build();
    let program = build_refresh_program(stub, false)?;
    let mut cpu = CPU::new(Memory::new(), Nmos6502);
    cpu.memory.set_bytes(PROGRAM_ADDRESS, &program[2..]);
    let remaining_address = PROGRAM_ADDRESS + 3 + 1;
    cpu.memory.set_byte(remaining_address, 0);
    cpu.registers.program_counter = PROGRAM_ADDRESS;
    cpu.run();

    assert_eq!(cpu.memory.get_byte(remaining_address), 4);
    assert_eq!(
        cpu.memory.get_byte(LOADER_STEP_CALLS),
        0,
        "a frame with no refresh slack must never yield loader time"
    );
    Ok(())
}

#[test]
fn wait_records_late_frame_when_budget_is_exhausted() -> AssemblerResult<()> {
    let stub = InstructionBuilder::default()
        .jsr_addr("engine__refresh__wait")
        .raw(&[0xFF])
        .build();
    let program = build_refresh_program(stub, true)?;
    let mut cpu = CPU::new(Memory::new(), Nmos6502);
    cpu.memory.set_bytes(PROGRAM_ADDRESS, &program[2..]);
    let base = PROGRAM_ADDRESS + 3 + 1;
    cpu.memory.set_byte(base, 0);
    cpu.memory.set_byte(0x3E39, 0);
    cpu.registers.program_counter = PROGRAM_ADDRESS;
    cpu.run();

    assert_eq!(4, cpu.memory.get_byte(base));
    assert_eq!(1, cpu.memory.get_byte(0x3E39));
    Ok(())
}

#[test]
fn busy_loader_steps_fit_spare_slack_without_late_frames() -> AssemblerResult<()> {
    // The loader step consumes one refresh per call here, simulating the worst
    // case where a receive phase overruns. The wait must offer steps only while
    // more than the reserve remains, so playback still gets its full refresh.
    let main = InstructionBuilder::default()
        .lda_imm(4)
        .sta_addr("engine__refresh__remaining")
        .lda_imm(0)
        .sta_addr("REFRESH_LATE_FRAMES")
        .jsr_addr("engine__refresh__wait")
        .raw(&[0xFF])
        .build();
    let stubs = ModuleBuilder::default()
        .instructions(
            InstructionBuilder::default()
                .label("engine__loader__step")
                .inc_addr("LOADER_STEP_CALLS")
                .dec_addr("engine__refresh__remaining")
                .dec_addr("engine__refresh__remaining")
                .rts()
                .label("engine__irq__handler")
                .rts()
                .build(),
        )
        .build();
    let application = ApplicationBuilder::default()
        .add_refresh_addresses()
        .define_address("CIA2_TIMER_A_CONTROL", 0xDD0E)
        .define_address("CIA2_TIMER_B_CONTROL", 0xDD0F)
        .define_address("LOADER_STEP_CALLS", LOADER_STEP_CALLS)
        .include_vic2_defines()
        .module(ModuleBuilder::default().instructions(main).build())
        .module(Refresh::module_with_debug(true))
        .module(stubs)
        .build()?;
    application.validate()?;
    let remaining = application.lookup_address(&"engine__refresh__remaining".to_string())?;
    let program = ProgramGenerator::default().generate(application)?;
    let mut cpu = CPU::new(Memory::new(), Nmos6502);
    cpu.memory.set_bytes(PROGRAM_ADDRESS, &program[2..]);
    cpu.registers.program_counter = PROGRAM_ADDRESS;
    cpu.run();

    assert_eq!(
        cpu.memory.get_byte(LOADER_STEP_CALLS),
        2,
        "the loader should run only in the two spare refreshes"
    );
    assert_eq!(
        cpu.memory.get_byte(0x3E39),
        0,
        "loader work inside the slack must not make a frame late"
    );
    assert_eq!(
        cpu.memory.get_byte(remaining),
        4,
        "the wait must reload all four refreshes after the frame"
    );
    Ok(())
}

#[test]
fn engine_uses_irq_countdown_instead_of_vblank_polling() -> AssemblerResult<()> {
    let application = ApplicationBuilder::default()
        .include_vic2_defines()
        .module(
            ModuleBuilder::default()
                .name("engine_data")
                .instructions(
                    InstructionBuilder::default()
                        .label("engine_data")
                        .raw(&[0x01, 0x00])
                        .build(),
                )
                .build(),
        )
        .module(
            ModuleBuilder::default()
                .name("resource_data")
                .instructions(
                    InstructionBuilder::default()
                        .label("resource_table")
                        .raw(&[0; 7])
                        .build(),
                )
                .build(),
        )
        .add_engine()
        .build()?;
    application.validate()?;
    let source = DasmGenerator::default().generate(application)?;

    // Music is serviced before any bookkeeping or playback work.
    assert!(source.contains("  jsr engine__music__tick\n  lda VIC2_IRQ_STATUS"));
    assert!(source.contains("  lda #$01\n  sta VIC2_IRQ_ENABLE"));
    assert!(source.contains("  lda VIC2_IRQ_STATUS\n  and #$01\n  beq engine__irq__handler__other_source"));
    // CIA2 timers stay stopped and masked: the loader owns no interrupt.
    assert!(source.contains("  lda #$00\n  sta CIA2_TIMER_A_CONTROL\n  sta CIA2_TIMER_B_CONTROL"));
    assert!(!source.contains("engine__irq__nmi_handler"));
    assert!(!source.contains("LOADER_PHASES_LEFT"));
    assert!(!source.contains("LOADER_PAUSED"));
    assert!(!source.contains("ENGINE_NMI_ACTIVE"));
    assert!(!source.contains("REFRESH_STOLEN_REFRESHES"));
    // Release builds contain no border trace and no debug counter updates.
    // Decoder commands may still set the real border from streamed data.
    assert!(!source.contains("lda #$00\n  sta VIC2_BORDER_COLOR"));
    assert!(!source.contains("lda #$07\n  sta VIC2_BORDER_COLOR"));
    assert!(!source.contains("lda #$0E\n  sta VIC2_BORDER_COLOR"));
    assert!(!source.contains("inc REFRESH_LATE_FRAMES"));
    assert!(!source.contains("sta REFRESH_LATE_FRAMES"));
    // Loader time comes only from the frame wait, after the decoded frame is
    // done and only while a full refresh is still reserved.
    assert!(source.contains("  cmp #$02"));
    assert!(source.contains("  bcc engine__refresh__wait__spin"));
    assert!(source.contains("  jsr engine__loader__step"));
    assert!(source.contains("engine__loader__step:"));
    assert!(source.contains("lda #<engine__irq__handler"));
    assert!(source.contains("lda #>engine__irq__handler"));
    assert_eq!(source.matches("  jsr engine__refresh__wait").count(), 2);
    assert!(source.contains("engine__refresh__wait_n:"));
    assert!(!source.contains("engine__vblank__wait"));
    Ok(())
}

#[test]
fn debug_build_emits_border_trace_and_late_frame_counter() -> AssemblerResult<()> {
    let application = ApplicationBuilder::default()
        .include_vic2_defines()
        .module(
            ModuleBuilder::default()
                .name("engine_data")
                .instructions(
                    InstructionBuilder::default()
                        .label("engine_data")
                        .raw(&[0x01, 0x00])
                        .build(),
                )
                .build(),
        )
        .module(
            ModuleBuilder::default()
                .name("resource_data")
                .instructions(
                    InstructionBuilder::default()
                        .label("resource_table")
                        .raw(&[0; 7])
                        .build(),
                )
                .build(),
        )
        .add_engine_debug()
        .build()?;
    application.validate()?;
    let source = DasmGenerator::default().generate(application)?;

    assert!(source.contains("  lda #$07\n  sta VIC2_BORDER_COLOR\n  jsr engine__refresh__on_refresh"));
    assert!(source.contains("  lda #$0E\n  sta VIC2_BORDER_COLOR"));
    assert!(source.contains("Reset the border before decoding"));
    assert!(source.contains("  inc REFRESH_LATE_FRAMES"));
    assert!(source.contains("  lda #$00\n  sta REFRESH_LATE_FRAMES\n  sta VIC2_RASTER"));
    Ok(())
}
