use std::collections::HashSet;

use c64_assembler::{instruction::operation::Operation, memory::address_mode::AddressMode, Instructions};
use c64_colors::colors::Color;
use c64_colors::palette::Palette4;

use crate::{
    builder::{frame::FrameBuilder, frames::EncodedFrames},
    charmap::encoding::{decode_char_1x2, CharEncoding},
    command::{
        update_chars::{UpdateChar, UpdateCharsU16Encoded},
        update_chars_ranged_1x2::{UpdateCharRanged1x2, UpdateCharsRanged1x2Encoded},
        Command, GOTO, UPDATE_CHARS_1X2, UPDATE_CHARS_RANGED_1X2, UPDATE_CHARS_RANGED_U16, UPDATE_CHARS_U16,
    },
    sequence::{BridgeStrategy, EntryKey, EntryMode, PlanError, Predecessor, SequenceStep, TransitionStrategy},
};

use super::{
    model::{Condition, Sequence},
    plan::{MasterPlanner, MasterPlannerConfig, ResourcePlan},
    report::{ResourceReport, TimingStatus},
    SequenceEmitter,
};

fn example_plan() -> ResourcePlan {
    let mut planner = MasterPlanner::with_defaults().unwrap();
    planner
        .add_frame_resource("act1_p0", 1, 1, 40, vec![0xAA; 4096])
        .unwrap();
    planner
        .add_frame_resource("act1_p1", 1, 41, 80, vec![0xBB; 2048])
        .unwrap();
    planner.add_blob("music0", vec![0xCC; 6144]).unwrap();
    planner.build().unwrap()
}

fn jsr_targets(instructions: &Instructions) -> Vec<String> {
    instructions
        .instructions
        .iter()
        .filter_map(
            |instruction| match (&instruction.operation, &instruction.address_mode) {
                (Operation::JSR, AddressMode::Absolute(reference)) => Some(reference.name.clone()),
                _ => None,
            },
        )
        .collect()
}

#[test]
fn sector_counts_and_destinations_are_derived_from_encoded_sizes() {
    let plan = example_plan();

    assert_eq!(plan.ranges.len(), 3);
    assert_eq!(plan.ranges[0].sector_count, 16);
    assert_eq!(plan.ranges[1].sector_count, 8);
    assert_eq!(plan.ranges[2].sector_count, 24);
    assert_eq!(plan.ranges[0].payload_bytes, 4096);
    assert_eq!(plan.ranges[0].dest, 0x4000);
    assert_eq!(plan.ranges[1].dest, 0x5000);
    assert_eq!(plan.ranges[2].dest, 0xA000);
    assert_eq!(plan.constants.get("FRAMES_ACT1_P0"), Some(40));
    assert_eq!(plan.constants.get("SECTORS_MUSIC0"), Some(24));
}

#[test]
fn resource_table_has_seven_bytes_per_resource() {
    let plan = example_plan();
    let table = plan.encode_resource_table();

    assert_eq!(table.len(), 21);
    assert_eq!(&table[0..7], &[1, 1, 16, 0x00, 0x40, 0x00, 0x10]);
    assert_eq!(&table[7..14], &[1, 17, 8, 0x00, 0x50, 0x00, 0x08]);
    assert_eq!(&table[14..21], &[2, 5, 24, 0x00, 0xA0, 0x00, 0x18]);
}

#[test]
fn geometry_skips_track_18_and_sector_zero() {
    let plan = example_plan();
    for location in plan.ranges.iter().map(|range| range.start) {
        assert_ne!(location.track, 18);
        assert_ne!(location.sector, 0);
    }
}

#[test]
fn sector_cursor_visits_every_usable_sector_exactly_once() {
    let mut planner = MasterPlanner::with_defaults().unwrap();
    for index in 0..40 {
        let bytes = if index < 39 { 4096 } else { 1536 };
        planner
            .add_frame_resource(
                format!("chunk{index}"),
                1,
                index as u16 * 10 + 1,
                index as u16 * 10 + 10,
                vec![index as u8; bytes],
            )
            .unwrap();
    }
    let plan = planner.build().unwrap();
    let locations = plan.all_locations().unwrap();
    let unique: HashSet<_> = locations.iter().collect();

    assert_eq!(locations.len(), 630);
    assert_eq!(unique.len(), locations.len());
    assert!(locations.iter().all(|location| location.track != 18));
    assert!(locations.iter().all(|location| location.sector != 0));
}

#[test]
fn mastered_ranges_match_the_planned_sector_cursor() {
    let plan = example_plan();
    let expected_locations: Vec<_> = plan
        .all_locations()
        .unwrap()
        .iter()
        .map(|location| (location.track, location.sector))
        .collect();
    let ranges = plan.mastered_ranges();
    let locations: Vec<_> = ranges
        .iter()
        .flat_map(|range| range.locations.iter().copied())
        .collect();

    assert_eq!(locations, expected_locations);

    let mut offset = 0usize;
    for range in &ranges {
        assert_eq!(range.sectors.len(), range.locations.len());
        for sector in &range.sectors {
            assert_eq!(&sector[..], &plan.sector_image[offset][..]);
            offset += 1;
        }
    }
    assert_eq!(offset, plan.sector_image.len());
}

#[test]
fn bank_out_requirement_is_derived_from_the_music_region() {
    let plan = example_plan();
    assert_eq!(plan.constants.get("BANK_OUT_REQUIRED"), Some(1));
    assert_eq!(plan.constants.get("CONDITION_STATUS_BASE"), Some(0x3E00));
    assert_eq!(plan.ranges[2].dest, 0xA000);
    assert_eq!(
        plan.resources[2].dest as u32 + plan.resources[2].encoded_bytes.len() as u32,
        0xB800
    );
}

#[test]
fn sequence_names_stay_stable_when_sizes_change() {
    let small = example_plan();
    let mut planner = MasterPlanner::with_defaults().unwrap();
    planner
        .add_frame_resource("act1_p0", 1, 1, 40, vec![0xAA; 2048])
        .unwrap();
    planner
        .add_frame_resource("act1_p1", 1, 41, 80, vec![0xBB; 2048])
        .unwrap();
    planner.add_blob("music0", vec![0xCC; 6144]).unwrap();
    let large = planner.build().unwrap();

    assert_eq!(small.id("act1_p0"), large.id("act1_p0"));
    assert_eq!(small.constants.get("R_ACT1_P0"), large.constants.get("R_ACT1_P0"));
    assert_ne!(
        small.constants.get("SECTORS_ACT1_P0"),
        large.constants.get("SECTORS_ACT1_P0")
    );
}

#[test]
fn validation_accepts_balanced_sequence() {
    let plan = example_plan();
    let sequence = Sequence::new("intro")
        .init()
        .load(plan.id("music0"))
        .wait_loaded()
        .load(plan.id("act1_p0"))
        .wait_loaded()
        .play(plan.id("act1_p0"), 0, plan.frames("act1_p0"))
        .end();

    assert!(SequenceEmitter::new(&plan).emit(&sequence).is_ok());
}

#[test]
fn validation_rejects_unbalanced_loads() {
    let double_load = Sequence::new("bad").init().load(0).load(1).wait_loaded().end();
    assert!(SequenceEmitter::validate(&double_load).is_err());

    let wait_without_load = Sequence::new("bad").init().wait_loaded().end();
    assert!(SequenceEmitter::validate(&wait_without_load).is_err());

    let pending_at_end = Sequence::new("bad").init().load(0).end();
    assert!(SequenceEmitter::validate(&pending_at_end).is_err());

    let play_active_load = Sequence::new("bad").init().load(0).play(0, 0, 1).wait_loaded().end();
    assert!(SequenceEmitter::validate(&play_active_load).is_err());

    let leaking_loop = Sequence::new("bad").init().repeat_count(2, |body| body.load(0)).end();
    assert!(SequenceEmitter::validate(&leaking_loop).is_err());
}

#[test]
fn validation_rejects_loading_inside_a_repeat() {
    let nested_load = Sequence::new("bad").init().repeat_count(2, |body| body.load(0)).end();
    assert!(SequenceEmitter::validate(&nested_load).is_err());

    let nested_wait = Sequence::new("bad")
        .init()
        .load(0)
        .repeat_until(Condition::LoadComplete, |body| body.wait_loaded().play(1, 0, 1))
        .end();
    assert!(SequenceEmitter::validate(&nested_wait).is_err());

    let nested_init = Sequence::new("bad")
        .init()
        .repeat_count(2, |body| body.init().wait_refreshes(1))
        .end();
    assert!(SequenceEmitter::validate(&nested_init).is_err());
}

#[test]
fn validation_rejects_palette_inside_a_repeat() {
    let counted = Sequence::new("bad")
        .init()
        .repeat_count(2, |body| body.palette(Color::Black, Color::White))
        .end();
    assert!(SequenceEmitter::validate(&counted).is_err());

    let until = Sequence::new("bad")
        .init()
        .repeat_until(Condition::DiskTurned, |body| {
            body.palette_multicolor(Palette4 {
                colors: [Color::Black, Color::DarkGrey, Color::LightGrey, Color::White],
            })
        })
        .end();
    assert!(SequenceEmitter::validate(&until).is_err());
}

#[test]
fn palette_step_emits_expected_runtime_call() {
    let plan = example_plan();
    let sequence = Sequence::new("palette")
        .init()
        .palette(Color::Black, Color::White)
        .play(plan.id("act1_p0"), 0, 10)
        .end();

    let text = SequenceEmitter::new(&plan).emit_asm_text(&sequence).unwrap();
    assert!(text.contains("    lda #$00\n    ldx #$01\n    jsr engine__set_palette_single"));

    let instructions = SequenceEmitter::new(&plan).emit(&sequence).unwrap();
    assert!(jsr_targets(&instructions).contains(&"engine__set_palette_single".to_string()));
}

#[test]
fn multicolor_palette_step_emits_expected_runtime_call_and_validates_foreground() {
    let plan = example_plan();
    let sequence = Sequence::new("palette")
        .init()
        .palette_multicolor(Palette4 {
            colors: [Color::Black, Color::DarkGrey, Color::LightGrey, Color::White],
        })
        .play(plan.id("act1_p0"), 0, 10)
        .end();

    let text = SequenceEmitter::new(&plan).emit_asm_text(&sequence).unwrap();
    assert!(text.contains(
        "    lda #$01\n    sta PALETTE_FOREGROUND\n    lda #$00\n    ldx #$0B\n    ldy #$0F\n    jsr engine__set_palette_multicolor"
    ));
    let instructions = SequenceEmitter::new(&plan).emit(&sequence).unwrap();
    assert!(jsr_targets(&instructions).contains(&"engine__set_palette_multicolor".to_string()));

    let invalid = Sequence::new("bad")
        .init()
        .palette_multicolor(Palette4 {
            colors: [Color::Black, Color::DarkGrey, Color::LightGrey, Color::Grey],
        })
        .end();
    assert!(SequenceEmitter::validate(&invalid).is_err());
}

#[test]
fn validation_rejects_nested_repeats() {
    let nested_count = Sequence::new("bad")
        .init()
        .repeat_count(2, |body| body.repeat_count(2, |inner| inner.wait_refreshes(1)))
        .end();
    assert!(SequenceEmitter::validate(&nested_count).is_err());

    let nested_until = Sequence::new("bad")
        .init()
        .repeat_count(2, |body| {
            body.repeat_until(Condition::DiskTurned, |inner| inner.wait_refreshes(1))
        })
        .end();
    assert!(SequenceEmitter::validate(&nested_until).is_err());
}

#[test]
fn validation_allows_replaying_a_loaded_part_while_another_load_is_pending() {
    let plan = example_plan();
    let sequence = Sequence::new("intro")
        .init()
        .load(plan.id("act1_p1"))
        .repeat_until(Condition::LoadComplete, |body| body.play(plan.id("act1_p0"), 0, 10))
        .end();
    assert!(SequenceEmitter::new(&plan).emit(&sequence).is_ok());

    let completing_load_in_loop = Sequence::new("bad")
        .init()
        .load(plan.id("act1_p1"))
        .repeat_until(Condition::LoadComplete, |body| body.wait_loaded())
        .end();
    assert!(SequenceEmitter::validate(&completing_load_in_loop).is_err());

    let busy_wait_only = Sequence::new("bad")
        .init()
        .load(plan.id("act1_p1"))
        .repeat_until(Condition::LoadComplete, |body| body)
        .wait_loaded()
        .end();
    assert!(SequenceEmitter::validate(&busy_wait_only).is_err());
}

#[test]
fn load_complete_loop_plays_one_full_pass_and_owns_the_wait() {
    let plan = example_plan();
    let sequence = Sequence::new("intro")
        .init()
        .load(plan.id("act1_p1"))
        .repeat_until(Condition::LoadComplete, |body| body.play(plan.id("act1_p0"), 0, 10))
        .end();

    let text = SequenceEmitter::new(&plan).emit_asm_text(&sequence).unwrap();
    let loop_index = text.find("seq_until_0:").unwrap();
    let play_index = text.find("    jsr engine__frame__play_n").unwrap();
    let condition_index = text.find("    jsr engine__condition__load_complete").unwrap();
    let done_index = text.find("seq_until_0_done:").unwrap();
    let wait_index = text.find("    jsr engine__loader__wait_loaded").unwrap();

    assert!(loop_index < play_index);
    assert!(play_index < condition_index);
    assert!(condition_index < done_index);
    assert!(done_index < wait_index);
    assert_eq!(text.matches("    jsr engine__loader__wait_loaded").count(), 1);
    assert!(text.contains("    bcc seq_wait_ok_"));
    assert!(text.contains("    jmp seq_error_abort"));
}

#[test]
fn stream_part_emits_load_replay_loop_and_wait() {
    let plan = example_plan();
    let sequence = Sequence::new("intro")
        .init()
        .stream_part(plan.id("act1_p1"), plan.id("act1_p0"), 12)
        .end();

    let text = SequenceEmitter::new(&plan).emit_asm_text(&sequence).unwrap();
    assert!(text.contains("    jsr engine__loader__start"));
    assert!(text.contains("seq_stream_0:"));
    assert!(text.contains("    jsr engine__condition__load_complete"));
    assert!(text.contains("    bne seq_stream_0_not_complete"));
    assert!(text.contains("    bne seq_stream_0_done"));

    // One use before the loop advances CURRENT_PTR; the second is the rewind
    // when the authored replay budget runs out before the load completes.
    let resource_uses: Vec<usize> = text
        .match_indices("    jsr engine__resource__use")
        .map(|(index, _)| index)
        .collect();
    assert_eq!(resource_uses.len(), 2);
    let loop_index = text.find("seq_stream_0:").unwrap();
    let condition_index = text.find("    jsr engine__condition__load_complete").unwrap();
    let exhausted_index = text.find("    bne seq_stream_0_play").unwrap();
    let play_index = text.find("seq_stream_0_play:").unwrap();
    assert!(resource_uses[0] < loop_index);
    assert!(resource_uses[0] < condition_index);
    assert!(resource_uses[1] > exhausted_index);
    assert!(resource_uses[1] < play_index);

    let latch_writes: Vec<usize> = text
        .match_indices("    sta SEQUENCE_LOAD_DONE")
        .map(|(index, _)| index)
        .collect();
    assert_eq!(latch_writes.len(), 2);
    assert!(latch_writes[0] < loop_index);
    assert!(latch_writes[1] > loop_index);
    assert!(latch_writes[1] < exhausted_index);
    let pass_boundary_index = text
        .find("    lda SEQUENCE_LOAD_DONE\n    bne seq_stream_0_done")
        .unwrap();
    assert!(pass_boundary_index > latch_writes[1]);
    assert!(pass_boundary_index < resource_uses[1]);

    assert_eq!(text.matches("    sta SEQUENCE_REMAINING_LO").count(), 2);
    assert_eq!(text.matches("    sta SEQUENCE_REMAINING_HI").count(), 2);
    assert!(text.contains(
        "    jsr engine__frame__play_n\n    lda SEQUENCE_REMAINING_LO\n    bne seq_stream_0_borrow\n    dec SEQUENCE_REMAINING_HI\nseq_stream_0_borrow:\n    dec SEQUENCE_REMAINING_LO\n    jmp seq_stream_0"
    ));
    assert!(text.contains("seq_stream_0_done:"));
    assert!(text.contains("    jsr engine__loader__wait_loaded"));
    assert!(text.contains("    bcc seq_wait_ok_"));
    assert!(text.contains("    jmp seq_error_abort"));

    let instructions = SequenceEmitter::new(&plan).emit(&sequence).unwrap();
    assert_eq!(
        jsr_targets(&instructions),
        vec![
            "engine__init",
            "engine__loader__init",
            "engine__condition__init",
            "engine__loader__start",
            "engine__resource__use",
            "engine__condition__load_complete",
            "engine__resource__use",
            "engine__frame__play_n",
            "engine__loader__wait_loaded",
            "engine__loader__deinit",
            "engine__deinit",
        ]
    );
}

#[test]
fn stream_part_rejects_invalid_sources_and_pending_loads() {
    let self_stream = Sequence::new("bad").init().stream_part(0, 0, 1).end();
    assert!(SequenceEmitter::validate(&self_stream).is_err());

    let zero_frames = Sequence::new("bad").init().stream_part(1, 0, 0).end();
    assert!(SequenceEmitter::validate(&zero_frames).is_err());

    let pending_load = Sequence::new("bad").init().load(0).stream_part(1, 0, 1).end();
    assert!(SequenceEmitter::validate(&pending_load).is_err());

    let plan = example_plan();
    let unknown = Sequence::new("bad").init().stream_part(99, plan.id("act1_p0"), 1).end();
    assert!(SequenceEmitter::new(&plan).emit(&unknown).is_err());
}

#[test]
fn emitter_emits_expected_runtime_primitives() {
    let plan = example_plan();
    let sequence = Sequence::new("intro_main")
        .init()
        .load(plan.id("music0"))
        .wait_loaded()
        .load(plan.id("act1_p0"))
        .play(plan.id("act1_p1"), 0, plan.frames("act1_p1"))
        .wait_loaded()
        .wait_refreshes(5)
        .end();

    let instructions = SequenceEmitter::new(&plan).emit(&sequence).unwrap();
    let targets = jsr_targets(&instructions);
    assert_eq!(
        targets,
        vec![
            "engine__init",
            "engine__loader__init",
            "engine__condition__init",
            "engine__loader__start",
            "engine__loader__wait_loaded",
            "engine__loader__start",
            "engine__resource__use",
            "engine__frame__play_n",
            "engine__loader__wait_loaded",
            "engine__refresh__wait_n",
            "engine__loader__deinit",
            "engine__deinit",
        ]
    );
    assert!(!targets.iter().any(|target| target.contains("interpreter")));
}

#[test]
fn counted_loops_emit_labels_and_branches() {
    let plan = example_plan();
    let sequence = Sequence::new("title")
        .init()
        .repeat_count(3, |body| body.play(plan.id("act1_p0"), 0, 10))
        .end();

    let text = SequenceEmitter::new(&plan).emit_asm_text(&sequence).unwrap();
    assert!(text.contains("ldx #3"));
    assert!(text.contains("seq_repeat_0:"));
    assert!(text.contains("    txa"));
    assert!(text.contains("    pha"));
    assert!(text.contains("    pla"));
    assert!(text.contains("    tax"));
    assert!(text.contains("bne seq_repeat_0"));
}

#[test]
fn condition_loops_emit_labels_condition_jsrs_and_back_edges() {
    let plan = example_plan();
    let disk_sequence = Sequence::new("wait_disk")
        .init()
        .repeat_until(Condition::DiskTurned, |body| body.play(plan.id("act1_p0"), 0, 10))
        .end();

    let disk_text = SequenceEmitter::new(&plan).emit_asm_text(&disk_sequence).unwrap();
    assert!(disk_text.contains("seq_until_0:"));
    assert!(disk_text.contains("    jsr engine__condition__disk_turned"));
    assert!(disk_text.contains("    beq seq_until_0_done"));
    assert!(disk_text.contains("    jmp seq_until_0"));
    assert!(disk_text.contains("seq_until_0_done:"));

    let disk_instructions = SequenceEmitter::new(&plan).emit(&disk_sequence).unwrap();
    let targets = jsr_targets(&disk_instructions);
    assert!(targets.contains(&"engine__condition__disk_turned".to_string()));
    assert!(targets.contains(&"engine__resource__use".to_string()));
    assert!(targets.contains(&"engine__frame__play_n".to_string()));

    let music_sequence = Sequence::new("wait_music")
        .init()
        .repeat_until(Condition::MusicBefore(7), |body| body.play(plan.id("act1_p0"), 0, 10))
        .end();

    let music_text = SequenceEmitter::new(&plan).emit_asm_text(&music_sequence).unwrap();
    assert!(music_text.contains("seq_until_0:"));
    assert!(music_text.contains("    lda #7"));
    assert!(music_text.contains("    jsr engine__condition__music_before"));
    assert!(music_text.contains("    beq seq_until_0_done"));
    assert!(music_text.contains("    jmp seq_until_0"));
    assert!(music_text.contains("seq_until_0_done:"));

    let load_sequence = Sequence::new("wait_load")
        .init()
        .repeat_until(Condition::LoadComplete, |body| body.play(plan.id("act1_p0"), 0, 10))
        .end();
    let load_text = SequenceEmitter::new(&plan).emit_asm_text(&load_sequence).unwrap();
    assert!(load_text.contains("    jsr engine__condition__load_complete"));
    assert!(load_text.contains("    beq seq_until_0_done"));
}

#[test]
fn reports_get_lead_frames_from_the_sequence() {
    let mut plan = example_plan();
    let sequence = Sequence::new("intro")
        .init()
        .load(plan.id("music0"))
        .play(plan.id("act1_p1"), 0, 31)
        .wait_loaded()
        .load(plan.id("act1_p0"))
        .play(plan.id("act1_p1"), 0, 20)
        .play(plan.id("act1_p1"), 0, 11)
        .wait_loaded()
        .end();

    plan.annotate_timing(&sequence);
    assert_eq!(plan.reports[0].lead_frames, Some(31));
    assert!(plan.reports[0].margin_ms.is_some());
    assert!(ResourceReport::markdown_table(&plan.reports).contains("music0"));
}

#[test]
fn cold_start_wait_is_reported_as_boot() {
    let mut plan = example_plan();
    let sequence = Sequence::new("intro")
        .init()
        .load(plan.id("act1_p0"))
        .wait_loaded()
        .play(plan.id("act1_p0"), 0, plan.frames("act1_p0"))
        .end();

    plan.annotate_timing(&sequence);
    assert_eq!(plan.reports[0].lead_frames, Some(0));
    assert_eq!(plan.reports[0].margin_ms, None);
    assert_eq!(plan.reports[0].status, TimingStatus::Boot);
}

#[test]
fn stream_part_reports_lead_frames_for_the_next_resource() {
    let mut plan = example_plan();
    let sequence = Sequence::new("intro")
        .init()
        .stream_part(plan.id("music0"), plan.id("act1_p0"), 12)
        .end();

    plan.annotate_timing(&sequence);
    assert_eq!(plan.reports[2].lead_frames, Some(12));
    assert!(plan.reports[2].margin_ms.is_some());
}

#[test]
fn demo_is_one_resource_spanning_as_many_slots_as_needed() {
    let mut config = MasterPlannerConfig::default();
    config.slot_size = 32;
    let mut planner = MasterPlanner::new(config).unwrap();
    let mut demo = EncodedFrames::default();
    for _ in 0..12 {
        demo.frame(FrameBuilder::default().clear_screen_chars(0).build());
    }

    let id = planner.add_encoded_frames(1, "act1", &demo).unwrap();
    let plan = planner.build().unwrap();

    assert_eq!(plan.resources.len(), 1);
    assert_eq!(plan.ranges.len(), 1);
    assert_eq!(id, plan.resources[0].id);
    assert_eq!(plan.resources[0].name, "act1");
    assert_eq!(plan.resources[0].frame.unwrap().first, 1);
    assert_eq!(plan.resources[0].frame.unwrap().last, 12);
    assert!(plan.resources[0].slot_count > 1);
    assert!(plan.resources[0].slot.is_some());
}

#[test]
fn plan_hash_is_deterministic_and_changes_with_payload() {
    let first = example_plan();
    let second = example_plan();
    let mut planner = MasterPlanner::with_defaults().unwrap();
    planner
        .add_frame_resource("act1_p0", 1, 1, 40, vec![0xAA; 4096])
        .unwrap();
    planner
        .add_frame_resource("act1_p1", 1, 41, 80, vec![0xBB; 2048])
        .unwrap();
    planner.add_blob("music0", vec![0xCC; 3072]).unwrap();
    let changed = planner.build().unwrap();

    assert_eq!(first.plan_hash(), second.plan_hash());
    assert_ne!(first.plan_hash(), changed.plan_hash());
}

fn slot_plan(chunks: usize) -> ResourcePlan {
    let mut planner = MasterPlanner::with_defaults().unwrap();
    for index in 0..chunks {
        planner
            .add_frame_resource(
                format!("chunk{index}"),
                1,
                index as u16 * 10 + 1,
                index as u16 * 10 + 10,
                vec![index as u8; 64],
            )
            .unwrap();
    }
    planner.build().unwrap()
}

#[test]
fn slot_allocator_reuses_only_after_recycle() {
    let mut plan = slot_plan(7);
    let mut sequence = Sequence::new("intro").init();
    for index in 0..7 {
        let id = plan.id(&format!("chunk{index}"));
        if index == 0 {
            sequence = sequence.load(id).wait_loaded();
        } else {
            sequence = sequence
                .stream_part(id, plan.id(&format!("chunk{}", index - 1)), 10)
                .recycle(plan.id(&format!("chunk{}", index - 1)));
        }
        sequence = sequence.play(id, 0, 10);
    }
    sequence = sequence.end();

    plan.allocate_slots(&sequence).unwrap();
    let slots = (0..7)
        .map(|index| plan.resources[index].slot.unwrap())
        .collect::<Vec<_>>();
    assert_eq!(slots[0], 0);
    assert_eq!(slots[1], 1);
    assert_eq!(slots[6], slots[0]);
    assert_eq!(plan.ranges[6].dest, plan.ranges[0].dest);
    assert_eq!(plan.constants.get("DEST_CHUNK6"), Some(plan.ranges[0].dest));
}

#[test]
fn slot_allocator_reserves_consecutive_slots_for_one_resource() {
    let mut planner = MasterPlanner::with_defaults().unwrap();
    planner.add_frame_resource("big", 1, 1, 40, vec![0xAA; 9000]).unwrap();
    planner.add_frame_resource("small", 2, 41, 50, vec![0xBB; 100]).unwrap();
    let mut plan = planner.build().unwrap();

    let sequence = Sequence::new("intro")
        .init()
        .load(plan.id("big"))
        .wait_loaded()
        .load(plan.id("small"))
        .wait_loaded()
        .play(plan.id("big"), 0, 40)
        .play(plan.id("small"), 0, 10)
        .end();
    plan.allocate_slots(&sequence).unwrap();

    assert_eq!(plan.resources[0].slot, Some(0));
    assert_eq!(plan.resources[0].slot_count, 3);
    assert_eq!(plan.resources[0].dest, 0x4000);
    assert_eq!(plan.resources[1].slot, Some(3));
    assert_eq!(plan.ranges[0].payload_bytes, 9000);
    assert_eq!(plan.ranges[1].dest, 0x7000);
}

#[test]
fn slot_allocator_rejects_slot_exhaustion_without_recycle() {
    let mut plan = slot_plan(7);
    let mut sequence = Sequence::new("bad").init().load(plan.id("chunk0")).wait_loaded();
    for index in 1..7 {
        sequence = sequence
            .stream_part(plan.id(&format!("chunk{index}")), plan.id("chunk0"), 10)
            .play(plan.id(&format!("chunk{index}")), 0, 10);
    }
    sequence = sequence.end();

    assert!(plan.allocate_slots(&sequence).is_err());
}

#[test]
fn slot_allocator_rejects_use_after_recycle_and_double_recycle() {
    let use_after = {
        let mut plan = slot_plan(1);
        let id = plan.id("chunk0");
        let sequence = Sequence::new("bad")
            .init()
            .load(id)
            .wait_loaded()
            .play(id, 0, 10)
            .recycle(id)
            .play(id, 0, 10)
            .end();
        plan.allocate_slots(&sequence)
    };
    assert!(use_after.is_err());

    let double_recycle = {
        let mut plan = slot_plan(1);
        let id = plan.id("chunk0");
        let sequence = Sequence::new("bad")
            .init()
            .load(id)
            .wait_loaded()
            .play(id, 0, 10)
            .recycle(id)
            .recycle(id)
            .end();
        plan.allocate_slots(&sequence)
    };
    assert!(double_recycle.is_err());
}

#[test]
fn slot_allocator_rejects_lifetime_changes_inside_loops() {
    let mut plan = slot_plan(2);
    let sequence = Sequence::new("bad")
        .init()
        .repeat_count(2, |body| body.load(plan.id("chunk0")).wait_loaded())
        .end();
    assert!(plan.allocate_slots(&sequence).is_err());

    let mut plan = slot_plan(2);
    let sequence = Sequence::new("bad")
        .init()
        .load(plan.id("chunk0"))
        .wait_loaded()
        .repeat_count(2, |body| body.recycle(plan.id("chunk0")))
        .end();
    assert!(plan.allocate_slots(&sequence).is_err());
}

fn demo_with_screen_fills(fills: &[u8]) -> EncodedFrames {
    let mut demo = EncodedFrames::default();
    for fill in fills {
        let mut frame = FrameBuilder::default();
        frame.update_text_mode_screen(crate::command::update_text_mode_screen::UpdateTextModeScreen::filled(
            *fill,
        ));
        demo.frame(frame.build());
    }
    demo
}

/// Drop the final four-byte `GOTO` so the remaining bridge can be evaluated as
/// a plain frame record.
fn strip_goto(mut bytes: Vec<u8>) -> Vec<u8> {
    let count = u16::from_le_bytes([bytes[0], bytes[1]]);
    bytes[0..2].copy_from_slice(&(count - 1).to_le_bytes());
    bytes.truncate(bytes.len() - 4);
    bytes
}

#[test]
fn non_sequential_play_generates_an_entry_record() {
    let mut planner = MasterPlanner::with_defaults().unwrap();
    let id = planner
        .add_encoded_frames(1, "act", &demo_with_screen_fills(&[0x20, 0x21, 0x22]))
        .unwrap();
    let mut sequence = Sequence::new("intro")
        .init()
        .load(id)
        .wait_loaded()
        .play(id, 0, 3)
        .play(id, 0, 1)
        .end();

    planner.finalize_resources(&mut sequence).unwrap();
    let plan = planner.build().unwrap();

    assert_eq!(plan.entries.len(), 1);
    let entry = &plan.entries[0];
    assert_eq!(entry.target, id);
    assert_eq!(entry.target_offset, 0);
    assert_eq!(
        entry.from,
        super::resources::Predecessor::Frame { resource: id, frame: 3 }
    );

    let resource = &plan.resources[id as usize];
    let layout = resource.layout().unwrap();
    // The entry is appended after the native payload.
    assert_eq!(
        entry.offset as usize,
        layout.frame_offsets[layout.frame_count as usize] as usize
    );
    assert_eq!(
        plan.entry_offset(&super::resources::EntryKey {
            target: id,
            offset: 0,
            from: entry.from,
        })
        .unwrap(),
        entry.offset
    );

    // Decode the bridge (without the GOTO) from the predecessor state and
    // verify it lands exactly on frame 1's output.
    let record = resource.frame_source.as_ref().unwrap().entries.values().next().unwrap();
    let bridge = strip_goto(record.bytes.clone());
    let source = crate::evaluator::state::State::from_frame_state(&layout.states[3]);
    let states = crate::evaluator::evaluate_records_from(source, &[bridge]).unwrap();
    assert_eq!(
        crate::evaluator::state::FrameState::from_state(&states[0]),
        layout.states[1]
    );
}

/// A cheap demo whose frames differ only in border colour. Each record is
/// exactly `u16 command_count + opcode + colour` = 3 bytes, which keeps
/// resolver tests fast while still giving every frame a distinct state.
fn demo_with_border_colors(count: usize) -> EncodedFrames {
    let colors = Color::all();
    let mut demo = EncodedFrames::default();
    for index in 0..count {
        let mut frame = FrameBuilder::default();
        frame.set_border_color(colors[index % colors.len()]);
        demo.frame(frame.build());
    }
    demo
}

fn demo_with_slot_zero_glyph(glyph: u64) -> EncodedFrames {
    let mut demo = EncodedFrames::default();
    let mut frame = FrameBuilder::default();
    frame.update_charmap_u16(UpdateCharsU16Encoded {
        chars: vec![UpdateChar { char: 0, data: glyph }],
    });
    demo.frame(frame.build());
    demo
}

#[test]
fn planning_and_resolution_ignore_palette_steps() {
    let mut planner = MasterPlanner::with_defaults().unwrap();
    let id = planner.add_encoded_frames(1, "a", &demo_with_border_colors(3)).unwrap();
    let mut sequence = Sequence::new("intro")
        .init()
        .palette(Color::Black, Color::White)
        .load(id)
        .wait_loaded()
        .play(id, 0, 3)
        .palette_multicolor(Palette4 {
            colors: [Color::LightBlue, Color::Blue, Color::DarkGrey, Color::Yellow],
        })
        .play(id, 0, 1)
        .end();

    planner.finalize_resources(&mut sequence).unwrap();
    let plan = planner.build().unwrap();

    assert_eq!(plan.entries.len(), 1);
    assert_eq!(plan.entries[0].target, id);
    assert_eq!(plan.entries[0].target_offset, 0);
    assert_eq!(plan.entries[0].from, Predecessor::Frame { resource: id, frame: 3 });
}

#[test]
fn resolver_assigns_entries_for_the_motivating_script() {
    let mut planner = MasterPlanner::with_defaults().unwrap();
    let id = planner
        .add_encoded_frames(1, "a", &demo_with_border_colors(100))
        .unwrap();

    let mut sequence = Sequence::new("intro")
        .init()
        .load(id)
        .wait_loaded()
        .play(id, 0, 10)
        .play(id, 10, 65)
        .repeat_until(Condition::LoadComplete, |body| body.play(id, 10, 65))
        .play(id, 75, 25)
        .end();

    planner.finalize_resources(&mut sequence).unwrap();
    let plan = planner.build().unwrap();

    let key = EntryKey {
        target: id,
        offset: 10,
        from: Predecessor::Frame {
            resource: id,
            frame: 75,
        },
    };
    assert!(matches!(
        sequence.steps[3],
        SequenceStep::PlayFrames {
            offset: 0,
            count: 10,
            entry: EntryMode::Sequential,
            ..
        }
    ));
    assert!(matches!(
        sequence.steps[4],
        SequenceStep::PlayFrames {
            offset: 10,
            count: 65,
            entry: EntryMode::Sequential,
            ..
        }
    ));
    match &sequence.steps[5] {
        SequenceStep::RepeatUntil { prelude, body, .. } => {
            let expected = vec![SequenceStep::PlayFrames {
                resource: id,
                offset: 10,
                count: 65,
                entry: EntryMode::Entry(key),
            }];
            assert_eq!(prelude, &expected);
            assert_eq!(body, &expected);
        }
        other => panic!("expected RepeatUntil, got {other:?}"),
    }
    assert!(matches!(
        sequence.steps[6],
        SequenceStep::PlayFrames {
            offset: 75,
            count: 25,
            entry: EntryMode::Sequential,
            ..
        }
    ));

    assert_eq!(plan.entries.len(), 1);
    assert_eq!(plan.entries[0].target_offset, 10);
    // The first play starts at frame 0, the loop back edge at the entry record,
    // and the final play at frame 75.
    assert_eq!(plan.frame_offset(id, 10).unwrap(), 40);
    assert_eq!(plan.frame_offset(id, 75).unwrap(), 300);
}

#[test]
fn resolver_peels_counted_loops() {
    let mut planner = MasterPlanner::with_defaults().unwrap();
    let id = planner.add_encoded_frames(1, "a", &demo_with_border_colors(4)).unwrap();

    let mut sequence = Sequence::new("intro")
        .init()
        .load(id)
        .wait_loaded()
        .repeat_count(1, |body| body.play(id, 0, 1))
        .repeat_count(0, |body| body.play(id, 0, 1))
        .repeat_until(Condition::DiskTurned, |body| body.play(id, 0, 1))
        .end();

    planner.finalize_resources(&mut sequence).unwrap();

    match &sequence.steps[3] {
        SequenceStep::RepeatCount { count, prelude, body } => {
            assert_eq!(*count, 1);
            assert_eq!(prelude.len(), 1);
            assert!(body.is_empty());
        }
        other => panic!("expected RepeatCount(1), got {other:?}"),
    }
    match &sequence.steps[4] {
        SequenceStep::RepeatCount { count, prelude, body } => {
            assert_eq!(*count, 0);
            assert!(prelude.is_empty());
            assert!(body.is_empty());
        }
        other => panic!("expected RepeatCount(0), got {other:?}"),
    }
    match &sequence.steps[5] {
        SequenceStep::RepeatUntil { prelude, body, .. } => {
            assert_eq!(prelude.len(), 1);
            assert_eq!(body.len(), 1);
        }
        other => panic!("expected RepeatUntil, got {other:?}"),
    }
}

#[test]
fn already_resolved_site_is_an_ambiguity_error() {
    let mut planner = MasterPlanner::with_defaults().unwrap();
    let id = planner.add_encoded_frames(1, "a", &demo_with_border_colors(2)).unwrap();

    let mut sequence = Sequence::new("bad").init().load(id).wait_loaded().play(id, 0, 1).end();
    // Simulate a shared emitted site that was resolved once already.
    sequence.steps.insert(
        4,
        SequenceStep::PlayFrames {
            resource: id,
            offset: 0,
            count: 1,
            entry: EntryMode::Sequential,
        },
    );

    assert!(matches!(
        planner.finalize_resources(&mut sequence),
        Err(PlanError::AmbiguousEntry(_))
    ));
}

#[test]
fn playback_uses_frame_offsets_not_frame_numbers() {
    let mut planner = MasterPlanner::with_defaults().unwrap();
    let id = planner
        .add_encoded_frames(1, "a", &demo_with_border_colors(20))
        .unwrap();
    let plan = planner.build().unwrap();
    let layout = plan.resources[id as usize].layout().unwrap();

    // Each border-only record is 4 bytes (u16 count, opcode, colour), so frame
    // 10 starts at byte 40, not at the frame number.
    assert_eq!(plan.frame_offset(id, 10).unwrap(), layout.frame_offsets[10]);
    assert_eq!(plan.frame_offset(id, 10).unwrap(), 40);
    assert_ne!(plan.frame_offset(id, 10).unwrap(), 10);
    // The end sentinel is the native payload length.
    assert_eq!(plan.frame_offset(id, 20).unwrap(), layout.frame_offsets[20]);
}

#[test]
fn generated_entry_ends_with_a_goto_to_the_next_frame() {
    let mut planner = MasterPlanner::with_defaults().unwrap();
    let id = planner
        .add_encoded_frames(1, "act", &demo_with_screen_fills(&[0x20, 0x21, 0x22]))
        .unwrap();
    let mut sequence = Sequence::new("intro")
        .init()
        .load(id)
        .wait_loaded()
        .play(id, 0, 3)
        .play(id, 0, 1)
        .end();

    planner.finalize_resources(&mut sequence).unwrap();
    let plan = planner.build().unwrap();
    assert_eq!(plan.entries.len(), 1);

    for report in &plan.entries {
        let key = EntryKey {
            target: report.target,
            offset: report.target_offset,
            from: report.from,
        };
        let resource = &plan.resources[report.target as usize];
        let record = resource.frame_source.as_ref().unwrap().entries.get(&key).unwrap();
        let bytes = &record.bytes;
        assert!(bytes.len() >= 4);
        let goto = &bytes[bytes.len() - 4..];
        assert_eq!(goto[0], GOTO, "entry must end with GOTO");
        assert_eq!(goto[1], report.target);
        let resume = u16::from_le_bytes([goto[2], goto[3]]);
        let layout = resource.layout().unwrap();
        assert_eq!(resume, layout.frame_offsets[report.target_offset as usize + 1]);
    }
}

fn forced_entry(fills: &[u8], strategy: TransitionStrategy, allow_absolute: bool) -> (ResourcePlan, EntryKey) {
    let mut planner = MasterPlanner::with_defaults().unwrap();
    planner.config.transition_strategy = strategy;
    planner.config.allow_absolute_entry = allow_absolute;
    let id = planner
        .add_encoded_frames(1, "act", &demo_with_screen_fills(fills))
        .unwrap();
    let mut sequence = Sequence::new("intro")
        .init()
        .load(id)
        .wait_loaded()
        .play(id, 0, fills.len() as u16)
        .play(id, 0, 1)
        .end();
    planner.finalize_resources(&mut sequence).unwrap();
    let plan = planner.build().unwrap();
    let key = EntryKey {
        target: id,
        offset: 0,
        from: Predecessor::Frame {
            resource: id,
            frame: fills.len() as u16,
        },
    };
    (plan, key)
}

#[test]
fn transition_strategy_can_be_forced_and_auto_picks_the_smaller() {
    let fills = [0x20, 0x21, 0x22];
    let (input, key) = forced_entry(&fills, TransitionStrategy::InputAligned, false);
    assert_eq!(input.entry_strategy(&key), Some(BridgeStrategy::InputAligned));

    let (output, _) = forced_entry(&fills, TransitionStrategy::OutputAligned, false);
    assert_eq!(output.entry_strategy(&key), Some(BridgeStrategy::OutputAligned));

    let (auto, auto_key) = forced_entry(&fills, TransitionStrategy::Auto, false);
    let input_bytes = input.entries[0].bytes;
    let output_bytes = output.entries[0].bytes;
    let expected = if input_bytes <= output_bytes {
        BridgeStrategy::InputAligned
    } else {
        BridgeStrategy::OutputAligned
    };
    assert_eq!(auto.entry_strategy(&auto_key), Some(expected));
    assert_eq!(auto.entries[0].bytes, input_bytes.min(output_bytes));
}

fn unsafe_edge_planner(allow_absolute: bool) -> (MasterPlanner, Sequence) {
    let mut planner = MasterPlanner::with_defaults().unwrap();
    planner.config.allow_absolute_entry = allow_absolute;
    let a = planner
        .add_encoded_frames(1, "a", &demo_with_slot_zero_glyph(u64::MAX))
        .unwrap();
    let b = planner
        .add_encoded_frames(2, "b", &demo_with_slot_zero_glyph(0x0F0F_0F0F_0F0F_0F0F))
        .unwrap();

    let sequence = Sequence::new("intro")
        .init()
        .load(b)
        .wait_loaded()
        .play(b, 0, 1)
        .load(a)
        .wait_loaded()
        .play(a, 0, 1)
        .end();
    (planner, sequence)
}

#[test]
fn unsafe_bridge_fails_or_falls_back_to_an_absolute_entry() {
    let (mut planner, mut sequence) = unsafe_edge_planner(false);
    assert!(matches!(
        planner.finalize_resources(&mut sequence),
        Err(PlanError::UnsafeEntry(_))
    ));

    let (mut planner, mut sequence) = unsafe_edge_planner(true);
    planner.finalize_resources(&mut sequence).unwrap();
    let plan = planner.build().unwrap();
    assert_eq!(plan.entries.len(), 1);
    assert_eq!(plan.entries[0].strategy, BridgeStrategy::Absolute);
    assert_eq!(plan.entries[0].from, Predecessor::Frame { resource: 1, frame: 1 });
}

#[test]
fn encoded_frames_1x2_encoding_reaches_generated_bridges() {
    let make_demo = |rows: [u8; 4]| {
        let mut demo = EncodedFrames {
            char_encoding: CharEncoding::OneByTwo,
            ..EncodedFrames::default()
        };
        demo.frame(
            FrameBuilder::default()
                .push(Command::UpdateCharsRanged1x2Encoded(UpdateCharsRanged1x2Encoded {
                    offset: 0,
                    chars: vec![UpdateCharRanged1x2 {
                        data: decode_char_1x2(u32::from_le_bytes(rows)),
                    }],
                }))
                .build(),
        );
        demo
    };
    let demo_a = make_demo([0x22, 0x44, 0x66, 0x88]);
    let demo_b = make_demo([0x99, 0xAA, 0xBB, 0xCC]);
    let native_len = demo_a.frames[0].frame_record_bytes().len();

    let mut planner = MasterPlanner::with_defaults().unwrap();
    planner.config.allow_absolute_entry = true;
    let a = planner.add_encoded_frames(1, "a", &demo_a).unwrap();
    let b = planner.add_encoded_frames(2, "b", &demo_b).unwrap();
    assert_eq!(planner.resource(a).unwrap().char_encoding, CharEncoding::OneByTwo);

    // Slot 0 is visible on both screens, so the a -> b transition needs the
    // absolute entry fallback, which must also use 1x2 charset commands.
    let mut sequence = Sequence::new("intro")
        .init()
        .load(b)
        .wait_loaded()
        .play(b, 0, 1)
        .load(a)
        .wait_loaded()
        .play(a, 0, 1)
        .end();
    planner.finalize_resources(&mut sequence).unwrap();
    let entry_bytes = &planner.resource(a).unwrap().encoded_bytes[native_len..];
    assert!(!entry_bytes.is_empty());
    assert!(entry_bytes.contains(&UPDATE_CHARS_RANGED_1X2));
    assert!(!entry_bytes.contains(&UPDATE_CHARS_1X2));
    assert!(!entry_bytes.contains(&UPDATE_CHARS_RANGED_U16));
    assert!(!entry_bytes.contains(&UPDATE_CHARS_U16));
}

#[test]
fn opaque_resource_cannot_start_mid_stream() {
    let mut planner = MasterPlanner::with_defaults().unwrap();
    planner.add_frame_resource("raw", 1, 1, 2, vec![0xAA; 16]).unwrap();
    let id = planner.id("raw").unwrap();

    let mut sequence = Sequence::new("bad").init().load(id).wait_loaded().play(id, 1, 1).end();

    assert!(matches!(
        planner.finalize_resources(&mut sequence),
        Err(PlanError::MissingFrameLayout(_))
    ));
}

#[test]
fn entry_report_markdown_lists_each_edge() {
    let (plan, _) = forced_entry(&[0x20, 0x21, 0x22], TransitionStrategy::Auto, false);
    let table = super::report::EntryReport::markdown_table(&plan.entries);
    assert!(table.contains("| edge |"));
    assert!(table.contains("act"));
    assert!(table.contains("->"));
}

#[test]
fn transition_larger_than_a_slot_is_an_out_of_memory_error() {
    let mut config = MasterPlannerConfig::default();
    config.slot_size = 7;
    let mut planner = MasterPlanner::new(config).unwrap();
    let id = planner.add_encoded_frames(1, "a", &demo_with_border_colors(2)).unwrap();
    let mut sequence = Sequence::new("intro")
        .init()
        .load(id)
        .wait_loaded()
        .play(id, 0, 2)
        .play(id, 0, 1)
        .end();

    // The native 4-byte frame records fit, but the generated entry record is
    // 8 bytes (count, border delta, GOTO) and cannot fit in a 7-byte slot.
    assert!(matches!(
        planner.finalize_resources(&mut sequence),
        Err(PlanError::OutOfMemory(message)) if message.contains("transition")
    ));
}

#[test]
fn finalize_grows_slot_count_when_entries_do_not_fit() {
    let mut config = MasterPlannerConfig::default();
    config.slot_size = 16;
    let mut planner = MasterPlanner::new(config).unwrap();
    let id = planner.add_encoded_frames(1, "a", &demo_with_border_colors(3)).unwrap();
    assert_eq!(planner.resource(id).unwrap().slot_count, 1);

    let mut sequence = Sequence::new("intro")
        .init()
        .load(id)
        .wait_loaded()
        .play(id, 0, 3)
        .play(id, 0, 1)
        .end();
    planner.finalize_resources(&mut sequence).unwrap();

    // 12 native bytes + an 8-byte entry = 20 bytes => 2 slots of 16.
    assert_eq!(planner.resource(id).unwrap().slot_count, 2);
}
