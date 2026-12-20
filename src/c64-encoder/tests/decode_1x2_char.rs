use c64_assembler::{
    builder::{ApplicationBuilder, InstructionBuilder, ModuleBuilder},
    generator::{Generator, ProgramGenerator},
    validator::{AssemblerResult, Validator},
};
use c64_encoder::{
    charmap::encoding::{decode_char_1x2, encode_char_1x2},
    command::{
        modules::{CurrentPTR, Decode1x2Char},
        update_chars_1x2::{UpdateChar1x2, UpdateChars1x2Encoded},
        update_chars_ranged_1x2::{UpdateCharRanged1x2, UpdateCharsRanged1x2Encoded},
        DecoderModule,
    },
    encoder::Encoder,
};
use mos6502::{
    cpu::CPU,
    instruction::Nmos6502,
    memory::{Bus, Memory},
};

const STREAM_ADDRESS: u16 = 0x0400;
const PROGRAM_ADDRESS: u16 = 0x0800;
const CHARSET_BASE: u16 = 0x0500;

fn run_command(command: &[u8], entry_point: &str, decoder: c64_assembler::Module) -> CPU<Memory, Nmos6502> {
    let application = ApplicationBuilder::default()
        .define_address("CHAR_DECODE_SRC_PTR", 0xFE)
        .define_address("CHAR_DECODE_DST_PTR", 0xFC)
        .define_address("CURRENT_PTR", 0xFE)
        .define_address("CHARSET_PTR_PAGE0", CHARSET_BASE)
        .module(
            ModuleBuilder::default()
                .instructions(InstructionBuilder::default().jsr_addr(entry_point).raw(&[0xFF]).build())
                .build(),
        )
        .module(CurrentPTR::module())
        .module(Decode1x2Char::module())
        .module(decoder)
        .build()
        .unwrap();
    application.validate().unwrap();
    let bytes = ProgramGenerator::default().generate(application).unwrap();

    let mut cpu = CPU::new(Memory::new(), Nmos6502);
    cpu.memory
        .set_bytes(0x00FE, &[STREAM_ADDRESS as u8, (STREAM_ADDRESS >> 8) as u8]);
    cpu.memory.set_bytes(PROGRAM_ADDRESS, &bytes[2..]);
    cpu.memory.set_bytes(STREAM_ADDRESS, command);
    cpu.registers.program_counter = PROGRAM_ADDRESS;
    cpu.run();
    cpu
}

#[test]
fn decode_1x2_char_duplicates_each_source_row() -> AssemblerResult<()> {
    let application = ApplicationBuilder::default()
        .define_address("CHAR_DECODE_SRC_PTR", 0xFC)
        .define_address("CHAR_DECODE_DST_PTR", 0xFE)
        .module(
            ModuleBuilder::default()
                .instructions(
                    InstructionBuilder::default()
                        .jsr_addr("char__decode_1x2")
                        .raw(&[0xFF])
                        .build(),
                )
                .build(),
        )
        .module(Decode1x2Char::module())
        .build()?;
    let bytes = ProgramGenerator::default().generate(application)?;

    let mut cpu = CPU::new(Memory::new(), Nmos6502);
    cpu.memory.set_bytes(0x00FC, &[0x00, 0x04, 0x00, 0x05]);
    cpu.memory.set_bytes(0x0800, &bytes[2..]);
    cpu.memory.set_bytes(0x0400, &[0xE4, 0x1B, 0xFF, 0x5A]);
    cpu.registers.program_counter = 0x0800;
    cpu.run();

    for (offset, expected) in [0xE4, 0xE4, 0x1B, 0x1B, 0xFF, 0xFF, 0x5A, 0x5A].into_iter().enumerate() {
        assert_eq!(
            expected,
            cpu.memory.get_byte(0x0500 + offset as u16),
            "decoded row {offset}"
        );
    }
    Ok(())
}

#[test]
fn decode_update_chars_1x2_writes_indexed_glyphs_and_advances_pointer() -> AssemblerResult<()> {
    let glyphs = [
        (0u8, [0x12, 0x34, 0x56, 0x78]),
        // Characters 16..31 have bit 4 set; the destination page calculation
        // must not inherit the carry from the LSRs.
        (16u8, [0xE4, 0x1B, 0x00, 0xFF]),
        (33u8, [0xAA, 0x55, 0xAA, 0x55]),
    ];
    let update_chars = UpdateChars1x2Encoded {
        chars: glyphs
            .iter()
            .map(|(char, rows)| UpdateChar1x2 {
                char: *char,
                data: decode_char_1x2(u32::from_le_bytes(*rows)),
            })
            .collect(),
    };
    let mut command = vec![0; update_chars.byte_size() + 1];
    update_chars.encode(&mut command[1..]);

    let mut cpu = run_command(&command, "update_chars_1x2__process", UpdateChars1x2Encoded::module());

    for (char, rows) in glyphs {
        let base = CHARSET_BASE + u16::from(char) * 8;
        for (row, expected) in rows.into_iter().enumerate() {
            let address = base + (row * 2) as u16;
            assert_eq!(expected, cpu.memory.get_byte(address), "char {char} row {row}");
            assert_eq!(
                expected,
                cpu.memory.get_byte(address + 1),
                "char {char} duplicated row {row}"
            );
        }
    }

    let end = STREAM_ADDRESS + command.len() as u16;
    assert_eq!(end as u8, cpu.memory.get_byte(0x00FE));
    assert_eq!((end >> 8) as u8, cpu.memory.get_byte(0x00FF));
    Ok(())
}

#[test]
fn decode_update_chars_ranged_1x2_crosses_page_and_advances_pointer() -> AssemblerResult<()> {
    let glyphs = [[0x01, 0x23, 0x45, 0x67], [0x89, 0xAB, 0xCD, 0xEF]];
    let update_chars = UpdateCharsRanged1x2Encoded {
        offset: 16,
        chars: glyphs
            .iter()
            .map(|rows| UpdateCharRanged1x2 {
                data: decode_char_1x2(u32::from_le_bytes(*rows)),
            })
            .collect(),
    };
    let mut command = vec![0; update_chars.byte_size() + 1];
    update_chars.encode(&mut command[1..]);

    let mut cpu = run_command(
        &command,
        "update_chars_ranged_1x2__process",
        UpdateCharsRanged1x2Encoded::module(),
    );

    for (index, rows) in glyphs.iter().enumerate() {
        let char = 16 + index as u16;
        let base = CHARSET_BASE + char * 8;
        for (row, expected) in rows.iter().enumerate() {
            let address = base + (row * 2) as u16;
            assert_eq!(*expected, cpu.memory.get_byte(address), "char {char} row {row}");
            assert_eq!(
                *expected,
                cpu.memory.get_byte(address + 1),
                "char {char} duplicated row {row}"
            );
        }
    }

    let end = STREAM_ADDRESS + command.len() as u16;
    assert_eq!(end as u8, cpu.memory.get_byte(0x00FE));
    assert_eq!((end >> 8) as u8, cpu.memory.get_byte(0x00FF));
    Ok(())
}

#[test]
fn encode_char_1x2_matches_decoder_layout() {
    for rows in [
        [0x00, 0x00, 0x00, 0x00],
        [0xE4, 0x1B, 0xFF, 0x5A],
        [0x01, 0x23, 0x45, 0x67],
    ] {
        let encoded = u32::from_le_bytes(rows);
        let decoded = decode_char_1x2(encoded);
        assert_eq!(encoded, encode_char_1x2(decoded));
    }
}
