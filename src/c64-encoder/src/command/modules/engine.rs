use super::{
    Bank, BankBuilder, BlockScratchBuilder, CommandsLeft, Condition, ConditionBuilder, CurrentPTR, CurrentPtrMacros,
    Decode1x1Char, Decode1x2Char, DecodeU16Char, FramesLeft, Irq, Loader, LoaderBackend, LoaderBuilder,
    LoaderRegularBuilder, Refresh, RefreshBuilder, RefreshWaitN, RegularLoaderBackend, Resource, ResourceBuilder,
    ScreenCharPTR, UpdateScreenBlocksDecoder,
};
use crate::command::{all_decoder_modules, DecoderModule};
use c64_assembler::{
    builder::{ApplicationBuilder, FunctionBuilder, InstructionBuilder, ModuleBuilder},
    Instructions, Module,
};

pub trait EngineBuilder {
    /// Install the release engine: no border trace writes and no debug counters.
    fn add_engine(&mut self) -> &mut Self;

    /// Install the engine with the border trace enabled at build time.
    fn add_engine_debug(&mut self) -> &mut Self;

    /// Install the engine with an explicitly selected loader backend.
    fn add_engine_with_loader<B: LoaderBackend>(&mut self) -> &mut Self;

    /// Install a traced engine with an explicitly selected loader backend.
    fn add_engine_with_loader_debug<B: LoaderBackend>(&mut self) -> &mut Self;

    /// Install the release engine with the regular loader tuned for `interleave`.
    fn add_engine_with_interleave(&mut self, interleave: u8) -> &mut Self;

    /// Install the traced engine with the regular loader tuned for `interleave`.
    fn add_engine_with_interleave_debug(&mut self, interleave: u8) -> &mut Self;
}

pub trait FramePlayBuilder {
    fn add_frame_play_addresses(&mut self) -> &mut Self;
}

impl FramePlayBuilder for ApplicationBuilder {
    fn add_frame_play_addresses(&mut self) -> &mut Self {
        self.define_address("FRAME_PLAY_COUNT", 0x8A)
            .define_address("SEQUENCE_REMAINING_LO", 0x3E37)
            .define_address("SEQUENCE_REMAINING_HI", 0x3E38)
            .define_address("SEQUENCE_LOAD_DONE", 0x3E3B)
    }
}

impl EngineBuilder for ApplicationBuilder {
    /// Install the regular host-side IEC/U1 DOS-sector backend.
    ///
    /// CPU tests that need a deterministic transfer select
    /// `add_engine_with_loader::<StubLoaderBackend>()` explicitly.
    fn add_engine(&mut self) -> &mut Self {
        self.add_engine_with_loader::<RegularLoaderBackend>()
    }

    fn add_engine_debug(&mut self) -> &mut Self {
        self.add_engine_with_loader_debug::<RegularLoaderBackend>()
    }

    fn add_engine_with_loader<B: LoaderBackend>(&mut self) -> &mut Self {
        install_engine::<B>(self, false, crate::DEFAULT_INTERLEAVE)
    }

    fn add_engine_with_loader_debug<B: LoaderBackend>(&mut self) -> &mut Self {
        install_engine::<B>(self, true, crate::DEFAULT_INTERLEAVE)
    }

    fn add_engine_with_interleave(&mut self, interleave: u8) -> &mut Self {
        install_engine::<RegularLoaderBackend>(self, false, interleave)
    }

    fn add_engine_with_interleave_debug(&mut self, interleave: u8) -> &mut Self {
        install_engine::<RegularLoaderBackend>(self, true, interleave)
    }
}

fn install_engine<'a, B: LoaderBackend>(
    builder: &'a mut ApplicationBuilder,
    debug: bool,
    interleave: u8,
) -> &'a mut ApplicationBuilder {
    builder
        .define_address("CURRENT_PTR", 0xFE)
        .define_address("SCREEN_CHAR_PTR", 0xFC)
        .define_address("CHAR_DECODE_SRC_PTR", 0xFE)
        .define_address("CHAR_DECODE_DST_PTR", 0x10)
        .define_address("SCREEN_CHARS_PAGE0", 0x3000)
        .define_address("SCREEN_CHARS_PAGE1", 0x3100)
        .define_address("SCREEN_CHARS_PAGE2", 0x3200)
        .define_address("SCREEN_CHARS_PAGE3", 0x3300)
        .define_address("SCREEN_CHARS_END", 0x33E8)
        .define_address("SCREEN_COLORS_PAGE0", 0xD800)
        .define_address("SCREEN_COLORS_PAGE1", 0xD900)
        .define_address("SCREEN_COLORS_PAGE2", 0xDA00)
        .define_address("SCREEN_COLORS_PAGE3", 0xDB00)
        .define_address("CHARSET_PTR_PAGE0", 0x2800)
        .define_address("CHARSET_PTR_PAGE1", 0x2900)
        .define_address("CHARSET_PTR_PAGE2", 0x2A00)
        .define_address("CHARSET_PTR_PAGE3", 0x2B00)
        .define_address("SCRATCH_SPACE_00", 0xFB)
        .define_address("PALETTE_FOREGROUND", 0x8F)
        .add_block_scratch_addresses()
        .add_refresh_addresses()
        .add_frame_play_addresses()
        .add_resource_addresses()
        .add_loader_addresses()
        .add_loader_regular_addresses_with_interleave(interleave)
        .add_bank_addresses()
        .add_condition_addresses()
        .module(Engine::module_with_debug(debug))
        .module(FramePlay::module())
        .module(Irq::module_with_debug(debug))
        .module(Resource::module())
        .module(Loader::module())
        .module(B::module())
        .module(Bank::module())
        .module(Condition::module())
        .module(CurrentPTR::module())
        .module(ScreenCharPTR::module())
        .module(CommandsLeft::module())
        .module(FramesLeft::module())
        .module(Refresh::module_with_debug(debug))
        .module(RefreshWaitN::module())
        .module(DecodeU16Char::module())
        .module(Decode1x2Char::module())
        .module(Decode1x1Char::module())
        .module(UpdateScreenBlocksDecoder::module());
    for (_, module) in all_decoder_modules() {
        builder.module(module);
    }
    builder
}

pub struct Engine {}

impl Engine {
    /// Build the engine. `debug` adds the decode border reset used by the
    /// border trace; release builds contain no VIC border writes.
    pub fn module_with_debug(debug: bool) -> Module {
        let mut frame_process = InstructionBuilder::default();
        if debug {
            frame_process
                .lda_imm(super::TRACE_COLOR_DECODE)
                .comment("Reset the border before decoding so interrupt colors appear as bands.")
                .sta_addr("VIC2_BORDER_COLOR");
        }
        frame_process
            .jsr_addr("engine__commands_left__init")
            .lda_imm(2)
            .jsr_addr("engine__current_ptr__advance")
            .label("engine__frame_commands__next")
            .jsr_addr("engine__commands_left__is_zero")
            .bne_addr("engine__frame_command__process")
            .label("engine__frame__exit")
            .comment("All commands in frame have been processed.")
            .comment("Wait only for the refreshes still owed; the IRQ decremented the countdown")
            .comment("while the frame was being decoded. Remaining slack is offered to the")
            .comment("cooperative loader before the next frame boundary.")
            .jsr_addr("engine__refresh__wait")
            .rts()
            .label("engine__frame_command__process")
            .jsr_addr("engine__frame_command__switch")
            .jsr_addr("engine__commands_left__decrease")
            .jmp_addr("engine__frame_commands__next");

        ModuleBuilder::default()
            .name("engine")
            .function(
                FunctionBuilder::default()
                    .name("engine__init")
                    .doc(&[
                        "Initialize the VIC setup, ROM bank-out, and shared IRQ dispatcher.",
                        "",
                        "The emitted scripted sequence is responsible for loading resources and",
                        "pointing CURRENT_PTR at them. Legacy applications additionally call",
                        "`engine__stream__init`.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .lda_imm(0b1100_1010)
                            .comment("D018: screen $3000 and charset $2800 in VIC bank 0.")
                            .sta_addr("VIC2_MEMORY_SETUP")
                            .comment("VIC bank stays at the KERNAL default; CIA2 is owned by the IEC loader.")
                            .comment("Make RAM visible at $A000..$BFFF before any music load.")
                            .jsr_addr("engine__bank__init")
                            .comment("Install the shared IRQ dispatcher after the VIC is configured.")
                            .jsr_addr("engine__refresh__init")
                            .rts()
                            .build(),
                    )
                    .build(),
            )
            .function(
                FunctionBuilder::default()
                    .name("engine__stream__init")
                    .doc(&[
                        "Legacy: point CURRENT_PTR at the monolithic engine_data stream.",
                        "",
                        "Reads the frame count from the start of the stream before advancing",
                        "CURRENT_PTR to the first frame record.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .lda_imm_low("engine_data")
                            .sta_addr("CURRENT_PTR")
                            .lda_imm_high("engine_data")
                            .sta_addr_offs("CURRENT_PTR", 1)
                            .jsr_addr("engine__frames_left__init")
                            .comment("Read the number of frames before advancing the pointer.")
                            .inc_current_ptr(2)
                            .rts()
                            .build(),
                    )
                    .build(),
            )
            .function(
                FunctionBuilder::default()
                    .name("engine__deinit")
                    .instructions(
                        InstructionBuilder::default()
                            .jsr_addr("engine__refresh__deinit")
                            .jsr_addr("engine__bank__restore")
                            .lda_imm(0b0010101)
                            .comment("D018: restore BASIC's screen $0400 and charset $1000.")
                            .sta_addr("VIC2_MEMORY_SETUP")
                            .rts()
                            .build(),
                    )
                    .build(),
            )
            .function(
                FunctionBuilder::default()
                    .name("engine__set_palette_single")
                    .doc(&[
                        "Apply a single-colour text-mode palette directly from the script.",
                        "",
                        "A = background (also border), X = foreground written to all colour RAM",
                        "with bit 3 clear so characters stay single-colour.",
                        "Clears the VIC-II multicolour bit in $D016 while preserving other bits.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .sta_addr("VIC2_BACKGROUND_COLOR")
                            .sta_addr("VIC2_BORDER_COLOR")
                            .lda_addr("VIC2_CONTROL_2")
                            .and_imm(0xEF)
                            .sta_addr("VIC2_CONTROL_2")
                            .txa()
                            .and_imm(0xF7)
                            .ldy_imm(0x00)
                            .label("engine__set_palette_single__loop")
                            .sta_addr_y("SCREEN_COLORS_PAGE0")
                            .sta_addr_y("SCREEN_COLORS_PAGE1")
                            .sta_addr_y("SCREEN_COLORS_PAGE2")
                            .sta_addr_y("SCREEN_COLORS_PAGE3")
                            .iny()
                            .bne_addr("engine__set_palette_single__loop")
                            .rts()
                            .build(),
                    )
                    .build(),
            )
            .function(
                FunctionBuilder::default()
                    .name("engine__set_palette_multicolor")
                    .doc(&[
                        "Apply a four-colour multicolour text palette directly from the script.",
                        "",
                        "A = background (also border), X = colour 1, Y = colour 2.",
                        "PALETTE_FOREGROUND holds the foreground colour (0..=7).",
                        "Sets the VIC-II multicolour bit in $D016 while preserving other bits and",
                        "fills all colour RAM with bit 3 set plus the foreground colour.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .sta_addr("VIC2_BACKGROUND_COLOR")
                            .sta_addr("VIC2_BORDER_COLOR")
                            .stx_addr("VIC2_BACKGROUND_COLOR_1")
                            .sty_addr("VIC2_BACKGROUND_COLOR_2")
                            .lda_addr("VIC2_CONTROL_2")
                            .ora_imm(0x10)
                            .sta_addr("VIC2_CONTROL_2")
                            .lda_addr("PALETTE_FOREGROUND")
                            .and_imm(0x07)
                            .ora_imm(0x08)
                            .ldy_imm(0x00)
                            .label("engine__set_palette_multicolor__loop")
                            .sta_addr_y("SCREEN_COLORS_PAGE0")
                            .sta_addr_y("SCREEN_COLORS_PAGE1")
                            .sta_addr_y("SCREEN_COLORS_PAGE2")
                            .sta_addr_y("SCREEN_COLORS_PAGE3")
                            .iny()
                            .bne_addr("engine__set_palette_multicolor__loop")
                            .rts()
                            .build(),
                    )
                    .build(),
            )
            .function(
                FunctionBuilder::default()
                    .name("engine__frame__process")
                    .doc(&[
                        "Decode every command in the current frame, then wait for the frame boundary.",
                        "",
                        "The refresh wait offers leftover slack to the cooperative loader. No disk",
                        "work runs during decode, and no NMI can preempt the raster/music path.",
                    ])
                    .instructions(frame_process.build())
                    .build(),
            )
            .function(
                FunctionBuilder::default()
                    .name("engine__music__tick")
                    .doc(&[
                        "Real-time music hook called first by the raster IRQ.",
                        "",
                        "There is no music driver yet, so the default hook returns immediately.",
                        "A future driver replaces this function or jumps through its own vector.",
                    ])
                    .instructions(InstructionBuilder::default().rts().build())
                    .build(),
            )
            .function(
                FunctionBuilder::default()
                    .name("engine__play")
                    .doc(&[
                        "Play all frames from engine_data, one frame every four vertical refreshes.",
                        "",
                        "Frames that take longer to decode start the next one as soon as the",
                        "remaining refreshes have passed; decode time is counted by the IRQ.",
                        "When all frames have been played the final frame is kept on screen",
                        "by looping forever instead of returning to the caller.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .label("engine__play__next")
                            .jsr_addr("engine__frames_left__is_zero")
                            .beq_addr("engine__play__done")
                            .jsr_addr("engine__frame__process")
                            .jsr_addr("engine__frames_left__decrease")
                            .jmp_addr("engine__play__next")
                            .label("engine__play__done")
                            .jmp_addr("engine__play__done")
                            .build(),
                    )
                    .build(),
            )
            .function(
                FunctionBuilder::default()
                    .name("engine__play_stream")
                    .doc(&["Legacy alias for `engine__play`."])
                    .instructions(InstructionBuilder::default().jmp_addr("engine__play").build())
                    .build(),
            )
            .function(
                FunctionBuilder::default()
                    .name("engine__frame_command__switch")
                    .instructions(command_dispatcher())
                    .build(),
            )
            .build()
    }
}

impl DecoderModule for Engine {
    fn module() -> Module {
        Self::module_with_debug(false)
    }
}

/// Standalone frame-count primitive so CPU tests can stub `engine__frame__process`.
pub struct FramePlay {}

impl DecoderModule for FramePlay {
    fn module() -> Module {
        ModuleBuilder::default()
            .name("engine__frame__play_n")
            .function(
                FunctionBuilder::default()
                    .name("engine__frame__play_n")
                    .doc(&[
                        "Decode A/X frame records from CURRENT_PTR.",
                        "",
                        "A = count low byte, X = count high byte. The counter lives in zero",
                        "page because the frame decoder clobbers all registers.",
                    ])
                    .instructions(
                        InstructionBuilder::default()
                            .sta_addr("FRAME_PLAY_COUNT")
                            .stx_addr_offs("FRAME_PLAY_COUNT", 1)
                            .label("engine__frame__play_n__next")
                            .lda_addr("FRAME_PLAY_COUNT")
                            .bne_addr("engine__frame__play_n__frame")
                            .lda_addr_offs("FRAME_PLAY_COUNT", 1)
                            .beq_addr("engine__frame__play_n__done")
                            .label("engine__frame__play_n__frame")
                            .jsr_addr("engine__frame__process")
                            .lda_addr("FRAME_PLAY_COUNT")
                            .sec()
                            .sbc_imm(1)
                            .sta_addr("FRAME_PLAY_COUNT")
                            .lda_addr_offs("FRAME_PLAY_COUNT", 1)
                            .sbc_imm(0)
                            .sta_addr_offs("FRAME_PLAY_COUNT", 1)
                            .jmp_addr("engine__frame__play_n__next")
                            .label("engine__frame__play_n__done")
                            .rts()
                            .build(),
                    )
                    .build(),
            )
            .build()
    }
}

fn command_dispatcher() -> Instructions {
    let mut command_switch_builder = InstructionBuilder::default();
    command_switch_builder.lda_current_ptr_offs(0, "Load the current command type in the accumulator");

    let commands = all_decoder_modules();
    for (command_id, command, next_command) in commands.iter().enumerate().map(|(index, module_def)| {
        (
            module_def.0,
            module_def.1.name.as_str(),
            commands
                .get(index + 1)
                .map_or("exit", |next_item| next_item.1.name.as_str()),
        )
    }) {
        command_switch_builder
            .label(format!("engine__frame_command__{command}").as_str())
            .cmp_imm(command_id)
            .bne_addr(format!("engine__frame_command__{next_command}").as_str())
            .jmp_addr(format!("{command}__process").as_str());
    }
    command_switch_builder.label("engine__frame_command__exit").rts();
    command_switch_builder.build()
}
