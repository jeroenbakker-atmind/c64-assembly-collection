use c64_assembler::{builder::InstructionBuilder, Instructions};

use super::{
    model::{Condition, EntryMode, Sequence, SequenceStep},
    plan::ResourcePlan,
    resources::{Predecessor, ResourceId},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmitError {
    Validation(String),
    Plan(String),
}

impl std::fmt::Display for EmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EmitError::Validation(message) => write!(f, "invalid sequence: {message}"),
            EmitError::Plan(message) => write!(f, "sequence does not match plan: {message}"),
        }
    }
}

impl std::error::Error for EmitError {}

/// Shared cleanup target for `WaitLoaded` failures. A normal `End` supplies this
/// label, so the abort path costs no extra cleanup code.
const ERROR_ABORT_LABEL: &str = "seq_error_abort";

/// Emits a Rust `Sequence` AST as ordinary 6502 assembler instructions.
pub struct SequenceEmitter<'a> {
    plan: &'a ResourcePlan,
    label_counter: usize,
}

impl<'a> SequenceEmitter<'a> {
    pub fn new(plan: &'a ResourcePlan) -> Self {
        Self { plan, label_counter: 0 }
    }

    /// Validates structural rules without requiring a resource plan.
    pub fn validate(sequence: &Sequence) -> Result<(), EmitError> {
        if !matches!(sequence.steps.first(), Some(SequenceStep::Init)) {
            return Err(EmitError::Validation("sequence must start with Init".to_string()));
        }
        let mut active = None;
        validate_steps(&sequence.steps, &mut active, false)
    }

    pub fn emit(&mut self, sequence: &Sequence) -> Result<Instructions, EmitError> {
        self.validate_with_plan(sequence)?;
        let mut builder = InstructionBuilder::default();
        builder.label(&sequence.name);
        let mut active = None;
        self.emit_steps(&sequence.steps, &mut builder, ERROR_ABORT_LABEL, &mut active)?;
        if !matches!(sequence.steps.last(), Some(SequenceStep::End)) {
            self.emit_abort_block(&mut builder);
        }
        Ok(builder.build())
    }

    /// Optional readable output for debugging; it is not executed at runtime.
    pub fn emit_asm_text(&mut self, sequence: &Sequence) -> Result<String, EmitError> {
        self.validate_with_plan(sequence)?;
        let mut lines = vec![format!("{}:", sequence.name)];
        let mut active = None;
        self.emit_text_steps(&sequence.steps, &mut lines, ERROR_ABORT_LABEL, &mut active)?;
        if !matches!(sequence.steps.last(), Some(SequenceStep::End)) {
            self.emit_text_abort_block(&mut lines);
        }
        Ok(lines.join("\n"))
    }

    fn validate_with_plan(&self, sequence: &Sequence) -> Result<(), EmitError> {
        Self::validate(sequence)?;
        for step in &sequence.steps {
            self.validate_resources(step)?;
        }
        Ok(())
    }

    fn validate_resources(&self, step: &SequenceStep) -> Result<(), EmitError> {
        match step {
            SequenceStep::Load(resource) => self.check_resource(*resource),
            SequenceStep::StreamPart { next, previous, .. } => {
                self.check_resource(*next)?;
                self.check_resource(*previous)
            }
            SequenceStep::Recycle(resource) | SequenceStep::PlayFrames { resource, .. } => {
                self.check_resource(*resource)
            }
            SequenceStep::RepeatCount { prelude, body, .. } | SequenceStep::RepeatUntil { prelude, body, .. } => {
                for nested in prelude.iter().chain(body.iter()) {
                    self.validate_resources(nested)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn check_resource(&self, resource: ResourceId) -> Result<(), EmitError> {
        if self.plan.resources.iter().any(|item| item.id == resource) {
            Ok(())
        } else {
            Err(EmitError::Plan(format!("unknown resource id {resource}")))
        }
    }

    /// Resolve the byte offset a playback site starts at.
    fn playback_offset(&self, resource: ResourceId, offset: u16, entry: EntryMode) -> Result<u16, EmitError> {
        let result = match entry {
            // Raw, unresolved sequences behave as before. This keeps tests that
            // emit a hand-built sequential Sequence working.
            EntryMode::Unresolved | EntryMode::Sequential => self.plan.frame_offset(resource, offset),
            EntryMode::Entry(key) => self.plan.entry_offset(&key),
        };
        result.map_err(|error| EmitError::Plan(error.to_string()))
    }

    fn emit_steps(
        &mut self,
        steps: &[SequenceStep],
        builder: &mut InstructionBuilder,
        abort_label: &str,
        active: &mut Option<ResourceId>,
    ) -> Result<(), EmitError> {
        for step in steps {
            match step {
                SequenceStep::Init => {
                    builder
                        .jsr_addr("engine__init")
                        .jsr_addr("engine__loader__init")
                        .jsr_addr("engine__condition__init");
                }
                SequenceStep::Load(resource) => {
                    builder.lda_imm(*resource).jsr_addr("engine__loader__start");
                    *active = Some(*resource);
                }
                SequenceStep::WaitLoaded => {
                    self.emit_wait_loaded(builder, abort_label);
                    *active = None;
                }
                SequenceStep::StreamPart {
                    next,
                    previous,
                    frames,
                    entry,
                    rewind_entry,
                } => {
                    let start = self.playback_offset(*previous, 0, *entry)?;
                    let rewind_start = self.playback_offset(*previous, 0, *rewind_entry)?;
                    let label = self.unique_label("stream");
                    let done_label = format!("{label}_done");
                    let play_label = format!("{label}_play");
                    let borrow_label = format!("{label}_borrow");
                    let not_complete_label = format!("{label}_not_complete");
                    builder.lda_imm(*next).jsr_addr("engine__loader__start");
                    *active = Some(*next);
                    // Point CURRENT_PTR at the replayed resource once, then let
                    // each PlayFrames(1) advance it. Repeating resource__use on
                    // every frame would rewind to frame 0 and freeze the image.
                    builder
                        .lda_imm(*previous)
                        .ldx_imm(start as u8)
                        .ldy_imm((start >> 8) as u8)
                        .jsr_addr("engine__resource__use");
                    builder.lda_imm(0).sta_addr("SEQUENCE_LOAD_DONE");
                    builder
                        .lda_imm(*frames as u8)
                        .sta_addr("SEQUENCE_REMAINING_LO")
                        .lda_imm((*frames >> 8) as u8)
                        .sta_addr("SEQUENCE_REMAINING_HI");
                    builder.label(&label);
                    // Poll every frame, but switch only after the current pass is
                    // complete. A load that finishes early must not skip the rest
                    // of the previous animation.
                    builder.jsr_addr("engine__condition__load_complete");
                    builder.bne_addr(&not_complete_label);
                    builder.lda_imm(1).sta_addr("SEQUENCE_LOAD_DONE");
                    builder.label(&not_complete_label);
                    builder
                        .lda_addr("SEQUENCE_REMAINING_LO")
                        .ora_addr("SEQUENCE_REMAINING_HI")
                        .bne_addr(&play_label);
                    // The current pass is complete. A latched completion ends the
                    // stream; otherwise rewind and keep the old animation moving.
                    builder.lda_addr("SEQUENCE_LOAD_DONE").bne_addr(&done_label);
                    builder
                        .lda_imm(*previous)
                        .ldx_imm(rewind_start as u8)
                        .ldy_imm((rewind_start >> 8) as u8)
                        .jsr_addr("engine__resource__use")
                        .lda_imm(*frames as u8)
                        .sta_addr("SEQUENCE_REMAINING_LO")
                        .lda_imm((*frames >> 8) as u8)
                        .sta_addr("SEQUENCE_REMAINING_HI");
                    builder.label(&play_label);
                    builder
                        .lda_imm(1)
                        .ldx_imm(0)
                        .jsr_addr("engine__frame__play_n")
                        .lda_addr("SEQUENCE_REMAINING_LO")
                        .bne_addr(&borrow_label)
                        .dec_addr("SEQUENCE_REMAINING_HI")
                        .label(&borrow_label)
                        .dec_addr("SEQUENCE_REMAINING_LO")
                        .jmp_addr(&label);
                    builder.label(&done_label);
                    self.emit_wait_loaded(builder, abort_label);
                    *active = None;
                }
                SequenceStep::Recycle(_) => {}
                SequenceStep::PlayFrames {
                    resource,
                    offset,
                    count,
                    entry,
                } => {
                    let start = self.playback_offset(*resource, *offset, *entry)?;
                    builder
                        .lda_imm(*resource)
                        .ldx_imm(start as u8)
                        .ldy_imm((start >> 8) as u8)
                        .jsr_addr("engine__resource__use")
                        .lda_imm(*count as u8)
                        .ldx_imm((*count >> 8) as u8)
                        .jsr_addr("engine__frame__play_n");
                }
                SequenceStep::WaitRefreshes(refreshes) => {
                    builder.lda_imm(*refreshes).jsr_addr("engine__refresh__wait_n");
                }
                SequenceStep::SetPalette { background, foreground } => {
                    builder
                        .lda_imm(u8::from(*background))
                        .ldx_imm(u8::from(*foreground))
                        .jsr_addr("engine__set_palette_single");
                }
                SequenceStep::SetPaletteMulticolor {
                    background,
                    color1,
                    color2,
                    foreground,
                } => {
                    builder
                        .lda_imm(u8::from(*foreground))
                        .sta_addr("PALETTE_FOREGROUND")
                        .lda_imm(u8::from(*background))
                        .ldx_imm(u8::from(*color1))
                        .ldy_imm(u8::from(*color2))
                        .jsr_addr("engine__set_palette_multicolor");
                }
                SequenceStep::RepeatCount { count, prelude, body } => {
                    if *count == 0 {
                        continue;
                    }
                    if prelude.is_empty() && !body.is_empty() {
                        // Unresolved raw sequence: keep the original loop shape.
                        builder.ldx_imm(*count as u8);
                        let label = self.unique_label("repeat");
                        builder.label(&label);
                        // Body primitives clobber X, so preserve the loop counter
                        // on the stack around the emitted body.
                        builder.txa().pha();
                        self.emit_steps(body, builder, abort_label, active)?;
                        builder.pla().tax().dex().bne_addr(&label);
                    } else {
                        // First pass is peeled out, the remaining passes loop.
                        self.emit_steps(prelude, builder, abort_label, active)?;
                        if *count > 1 {
                            builder.ldx_imm((*count - 1) as u8);
                            let label = self.unique_label("repeat");
                            builder.label(&label).txa().pha();
                            self.emit_steps(body, builder, abort_label, active)?;
                            builder.pla().tax().dex().bne_addr(&label);
                        }
                    }
                }
                SequenceStep::RepeatUntil {
                    condition,
                    prelude,
                    body,
                } => {
                    if prelude.is_empty() && !body.is_empty() {
                        // Unresolved raw sequence: keep the original loop shape.
                        let label = self.unique_label("until");
                        let done_label = format!("{label}_done");
                        builder.label(&label);
                        if *condition == Condition::LoadComplete {
                            self.emit_steps(body, builder, abort_label, active)?;
                            self.emit_condition_check(builder, *condition);
                            builder.beq_addr(&done_label);
                            builder.jmp_addr(&label).label(&done_label);
                            if active.take().is_some() {
                                self.emit_wait_loaded(builder, abort_label);
                            }
                        } else {
                            self.emit_condition_check(builder, *condition);
                            builder.beq_addr(&done_label);
                            self.emit_steps(body, builder, abort_label, active)?;
                            builder.jmp_addr(&label).label(&done_label);
                        }
                    } else {
                        let done_label = self.unique_label("until_done");
                        // First pass is peeled out, then the post-check loop runs.
                        self.emit_steps(prelude, builder, abort_label, active)?;
                        self.emit_condition_check(builder, *condition);
                        builder.beq_addr(&done_label);
                        let label = self.unique_label("until");
                        builder.label(&label);
                        self.emit_steps(body, builder, abort_label, active)?;
                        self.emit_condition_check(builder, *condition);
                        builder.beq_addr(&done_label);
                        builder.jmp_addr(&label).label(&done_label);
                        if *condition == Condition::LoadComplete && active.take().is_some() {
                            self.emit_wait_loaded(builder, abort_label);
                        }
                    }
                }
                SequenceStep::End => {
                    builder
                        .label(abort_label)
                        .jsr_addr("engine__loader__deinit")
                        .jsr_addr("engine__deinit")
                        .rts();
                }
            }
        }
        Ok(())
    }

    fn emit_condition_check(&mut self, builder: &mut InstructionBuilder, condition: Condition) {
        match condition {
            Condition::LoadComplete => {
                builder.jsr_addr("engine__condition__load_complete");
            }
            Condition::MusicBefore(position) => {
                builder.lda_imm(position).jsr_addr("engine__condition__music_before");
            }
            Condition::DiskTurned => {
                builder.jsr_addr("engine__condition__disk_turned");
            }
        }
    }

    fn emit_wait_loaded(&mut self, builder: &mut InstructionBuilder, abort_label: &str) {
        let ok_label = self.unique_label("wait_ok");
        builder
            .jsr_addr("engine__loader__wait_loaded")
            .bcc_addr(&ok_label)
            .jmp_addr(abort_label)
            .label(&ok_label);
    }

    fn emit_abort_block(&self, builder: &mut InstructionBuilder) {
        builder
            .label(ERROR_ABORT_LABEL)
            .jsr_addr("engine__loader__deinit")
            .jsr_addr("engine__deinit")
            .rts();
    }

    fn emit_text_steps(
        &mut self,
        steps: &[SequenceStep],
        lines: &mut Vec<String>,
        abort_label: &str,
        active: &mut Option<ResourceId>,
    ) -> Result<(), EmitError> {
        for step in steps {
            match step {
                SequenceStep::Init => {
                    lines.push("    jsr engine__init".to_string());
                    lines.push("    jsr engine__loader__init".to_string());
                    lines.push("    jsr engine__condition__init".to_string());
                }
                SequenceStep::Load(resource) => {
                    lines.push(format!("    lda #{resource}"));
                    lines.push("    jsr engine__loader__start".to_string());
                    *active = Some(*resource);
                }
                SequenceStep::WaitLoaded => {
                    self.emit_text_wait_loaded(lines, abort_label);
                    *active = None;
                }
                SequenceStep::StreamPart {
                    next,
                    previous,
                    frames,
                    entry,
                    rewind_entry,
                } => {
                    let start = self.playback_offset(*previous, 0, *entry)?;
                    let rewind_start = self.playback_offset(*previous, 0, *rewind_entry)?;
                    let label = self.unique_label("stream");
                    let done_label = format!("{label}_done");
                    let play_label = format!("{label}_play");
                    let borrow_label = format!("{label}_borrow");
                    let not_complete_label = format!("{label}_not_complete");
                    lines.push(format!("    lda #{next}"));
                    lines.push("    jsr engine__loader__start".to_string());
                    *active = Some(*next);
                    // Point CURRENT_PTR at the replayed resource once, then let
                    // each PlayFrames(1) advance it. Repeating resource__use on
                    // every frame would rewind to frame 0 and freeze the image.
                    lines.push(format!("    lda #{previous}"));
                    lines.push(format!("    ldx #${:02X}", start as u8));
                    lines.push(format!("    ldy #${:02X}", (start >> 8) as u8));
                    lines.push("    jsr engine__resource__use".to_string());
                    lines.push("    lda #$00".to_string());
                    lines.push("    sta SEQUENCE_LOAD_DONE".to_string());
                    lines.push(format!("    lda #<{frames}"));
                    lines.push("    sta SEQUENCE_REMAINING_LO".to_string());
                    lines.push(format!("    lda #>{frames}"));
                    lines.push("    sta SEQUENCE_REMAINING_HI".to_string());
                    lines.push(format!("{label}:"));
                    // Poll every frame, but switch only after the current pass is
                    // complete. A load that finishes early must not skip the rest
                    // of the previous animation.
                    lines.push("    jsr engine__condition__load_complete".to_string());
                    lines.push(format!("    bne {not_complete_label}"));
                    lines.push("    lda #$01".to_string());
                    lines.push("    sta SEQUENCE_LOAD_DONE".to_string());
                    lines.push(format!("{not_complete_label}:"));
                    lines.push("    lda SEQUENCE_REMAINING_LO".to_string());
                    lines.push("    ora SEQUENCE_REMAINING_HI".to_string());
                    lines.push(format!("    bne {play_label}"));
                    // The current pass is complete. A latched completion ends the
                    // stream; otherwise rewind and keep the old animation moving.
                    lines.push("    lda SEQUENCE_LOAD_DONE".to_string());
                    lines.push(format!("    bne {done_label}"));
                    lines.push(format!("    lda #{previous}"));
                    lines.push(format!("    ldx #${:02X}", rewind_start as u8));
                    lines.push(format!("    ldy #${:02X}", (rewind_start >> 8) as u8));
                    if matches!(rewind_entry, EntryMode::Entry(_)) {
                        lines.push(format!(
                            "    ; rewind entry for {previous}@0 from frame {frames} starts at ${:04X}",
                            rewind_start
                        ));
                    }
                    lines.push("    jsr engine__resource__use".to_string());
                    lines.push(format!("    lda #<{frames}"));
                    lines.push("    sta SEQUENCE_REMAINING_LO".to_string());
                    lines.push(format!("    lda #>{frames}"));
                    lines.push("    sta SEQUENCE_REMAINING_HI".to_string());
                    lines.push(format!("{play_label}:"));
                    lines.push("    lda #$01".to_string());
                    lines.push("    ldx #$00".to_string());
                    lines.push("    jsr engine__frame__play_n".to_string());
                    lines.push("    lda SEQUENCE_REMAINING_LO".to_string());
                    lines.push(format!("    bne {borrow_label}"));
                    lines.push("    dec SEQUENCE_REMAINING_HI".to_string());
                    lines.push(format!("{borrow_label}:"));
                    lines.push("    dec SEQUENCE_REMAINING_LO".to_string());
                    lines.push(format!("    jmp {label}"));
                    lines.push(format!("{done_label}:"));
                    self.emit_text_wait_loaded(lines, abort_label);
                    *active = None;
                }
                SequenceStep::Recycle(resource) => {
                    lines.push(format!("    ; recycle {resource} (build-time slot release)"));
                }
                SequenceStep::PlayFrames {
                    resource,
                    offset,
                    count,
                    entry,
                } => {
                    let start = self.playback_offset(*resource, *offset, *entry)?;
                    if let EntryMode::Entry(key) = entry {
                        let from = match key.from {
                            Predecessor::Boot => "boot".to_string(),
                            Predecessor::Frame { resource, frame } => format!("{resource}@{frame}"),
                        };
                        lines.push(format!(
                            "    ; transition entry for {resource}@{offset} from {} starts at ${:04X}",
                            from, start
                        ));
                    }
                    lines.push(format!("    lda #{resource}"));
                    lines.push(format!("    ldx #${:02X}", start as u8));
                    lines.push(format!("    ldy #${:02X}", (start >> 8) as u8));
                    lines.push("    jsr engine__resource__use".to_string());
                    lines.push(format!("    lda #<{count}"));
                    lines.push(format!("    ldx #>{count}"));
                    lines.push("    jsr engine__frame__play_n".to_string());
                }
                SequenceStep::WaitRefreshes(refreshes) => {
                    lines.push(format!("    lda #{refreshes}"));
                    lines.push("    jsr engine__refresh__wait_n".to_string());
                }
                SequenceStep::SetPalette { background, foreground } => {
                    lines.push(format!("    lda #${:02X}", u8::from(*background)));
                    lines.push(format!("    ldx #${:02X}", u8::from(*foreground)));
                    lines.push("    jsr engine__set_palette_single".to_string());
                }
                SequenceStep::SetPaletteMulticolor {
                    background,
                    color1,
                    color2,
                    foreground,
                } => {
                    lines.push(format!("    lda #${:02X}", u8::from(*foreground)));
                    lines.push("    sta PALETTE_FOREGROUND".to_string());
                    lines.push(format!("    lda #${:02X}", u8::from(*background)));
                    lines.push(format!("    ldx #${:02X}", u8::from(*color1)));
                    lines.push(format!("    ldy #${:02X}", u8::from(*color2)));
                    lines.push("    jsr engine__set_palette_multicolor".to_string());
                }
                SequenceStep::RepeatCount { count, prelude, body } => {
                    if *count == 0 {
                        continue;
                    }
                    if prelude.is_empty() && !body.is_empty() {
                        lines.push(format!("    ldx #{count}"));
                        let label = self.unique_label("repeat");
                        lines.push(format!("{label}:"));
                        lines.push("    txa".to_string());
                        lines.push("    pha".to_string());
                        self.emit_text_steps(body, lines, abort_label, active)?;
                        lines.push("    pla".to_string());
                        lines.push("    tax".to_string());
                        lines.push("    dex".to_string());
                        lines.push(format!("    bne {label}"));
                    } else {
                        self.emit_text_steps(prelude, lines, abort_label, active)?;
                        if *count > 1 {
                            lines.push(format!("    ldx #{}", *count - 1));
                            let label = self.unique_label("repeat");
                            lines.push(format!("{label}:"));
                            lines.push("    txa".to_string());
                            lines.push("    pha".to_string());
                            self.emit_text_steps(body, lines, abort_label, active)?;
                            lines.push("    pla".to_string());
                            lines.push("    tax".to_string());
                            lines.push("    dex".to_string());
                            lines.push(format!("    bne {label}"));
                        }
                    }
                }
                SequenceStep::RepeatUntil {
                    condition,
                    prelude,
                    body,
                } => {
                    if prelude.is_empty() && !body.is_empty() {
                        let label = self.unique_label("until");
                        let done_label = format!("{label}_done");
                        lines.push(format!("{label}:"));
                        if *condition == Condition::LoadComplete {
                            lines.push("    ; one complete pass before the completion check".to_string());
                            self.emit_text_steps(body, lines, abort_label, active)?;
                            self.emit_text_condition_check(lines, *condition);
                            lines.push(format!("    beq {done_label}"));
                            lines.push(format!("    jmp {label}"));
                            lines.push(format!("{done_label}:"));
                            if active.take().is_some() {
                                lines.push("    ; terminal load result: C=0 done, C=1 error".to_string());
                                self.emit_text_wait_loaded(lines, abort_label);
                            }
                        } else {
                            self.emit_text_condition_check(lines, *condition);
                            lines.push(format!("    beq {done_label}"));
                            self.emit_text_steps(body, lines, abort_label, active)?;
                            lines.push(format!("    jmp {label}"));
                            lines.push(format!("{done_label}:"));
                        }
                    } else {
                        let done_label = self.unique_label("until_done");
                        self.emit_text_steps(prelude, lines, abort_label, active)?;
                        self.emit_text_condition_check(lines, *condition);
                        lines.push(format!("    beq {done_label}"));
                        let label = self.unique_label("until");
                        lines.push(format!("{label}:"));
                        self.emit_text_steps(body, lines, abort_label, active)?;
                        self.emit_text_condition_check(lines, *condition);
                        lines.push(format!("    beq {done_label}"));
                        lines.push(format!("    jmp {label}"));
                        lines.push(format!("{done_label}:"));
                        if *condition == Condition::LoadComplete && active.take().is_some() {
                            lines.push("    ; terminal load result: C=0 done, C=1 error".to_string());
                            self.emit_text_wait_loaded(lines, abort_label);
                        }
                    }
                }
                SequenceStep::End => {
                    lines.push(format!("{abort_label}:"));
                    lines.push("    jsr engine__loader__deinit".to_string());
                    lines.push("    jsr engine__deinit".to_string());
                    lines.push("    rts".to_string());
                }
            }
        }
        Ok(())
    }

    fn emit_text_condition_check(&mut self, lines: &mut Vec<String>, condition: Condition) {
        match condition {
            Condition::LoadComplete => lines.push("    jsr engine__condition__load_complete".to_string()),
            Condition::MusicBefore(position) => {
                lines.push(format!("    lda #{position}"));
                lines.push("    jsr engine__condition__music_before".to_string());
            }
            Condition::DiskTurned => lines.push("    jsr engine__condition__disk_turned".to_string()),
        }
    }

    fn emit_text_wait_loaded(&mut self, lines: &mut Vec<String>, abort_label: &str) {
        let ok_label = self.unique_label("wait_ok");
        lines.push("    jsr engine__loader__wait_loaded".to_string());
        lines.push(format!("    bcc {ok_label}"));
        lines.push(format!("    jmp {abort_label}"));
        lines.push(format!("{ok_label}:"));
    }

    fn emit_text_abort_block(&self, lines: &mut Vec<String>) {
        lines.push(format!("{ERROR_ABORT_LABEL}:"));
        lines.push("    jsr engine__loader__deinit".to_string());
        lines.push("    jsr engine__deinit".to_string());
        lines.push("    rts".to_string());
    }

    fn unique_label(&mut self, prefix: &str) -> String {
        let label = format!("seq_{prefix}_{}", self.label_counter);
        self.label_counter += 1;
        label
    }
}

fn validate_steps(steps: &[SequenceStep], active: &mut Option<ResourceId>, in_loop: bool) -> Result<(), EmitError> {
    for (index, step) in steps.iter().enumerate() {
        match step {
            SequenceStep::Init => {
                if in_loop {
                    return Err(EmitError::Validation("Init must not appear in a loop body".to_string()));
                }
                if index != 0 {
                    return Err(EmitError::Validation("Init must be the first step".to_string()));
                }
            }
            SequenceStep::Load(resource) => {
                if in_loop {
                    return Err(EmitError::Validation("Load must not appear in a loop body".to_string()));
                }
                if active.is_some() {
                    return Err(EmitError::Validation(
                        "Load emitted while another load is pending".to_string(),
                    ));
                }
                *active = Some(*resource);
            }
            SequenceStep::WaitLoaded => {
                if in_loop {
                    return Err(EmitError::Validation(
                        "WaitLoaded must not appear in a loop body".to_string(),
                    ));
                }
                if active.take().is_none() {
                    return Err(EmitError::Validation("WaitLoaded without a pending Load".to_string()));
                }
            }
            SequenceStep::StreamPart {
                next, previous, frames, ..
            } => {
                if in_loop {
                    return Err(EmitError::Validation(
                        "StreamPart must not appear in a loop body".to_string(),
                    ));
                }
                if *next == *previous {
                    return Err(EmitError::Validation(
                        "StreamPart cannot replay the resource it is loading".to_string(),
                    ));
                }
                if *frames == 0 {
                    return Err(EmitError::Validation("StreamPart frames must be non-zero".to_string()));
                }
                if active.is_some() {
                    return Err(EmitError::Validation(
                        "StreamPart emitted while another load is pending".to_string(),
                    ));
                }
                // The emitted sequence starts and waits for its own load.
                *active = Some(*next);
                *active = None;
            }
            SequenceStep::Recycle(_) => {
                if in_loop {
                    return Err(EmitError::Validation(
                        "Recycle must not appear in a loop body".to_string(),
                    ));
                }
                if active.is_some() {
                    return Err(EmitError::Validation(
                        "Recycle emitted while a load is pending".to_string(),
                    ));
                }
            }
            SequenceStep::PlayFrames { resource, count, .. } => {
                if *count == 0 {
                    return Err(EmitError::Validation("PlayFrames count must be non-zero".to_string()));
                }
                if *active == Some(*resource) {
                    return Err(EmitError::Validation(format!(
                        "PlayFrames uses resource {resource} while it is loading"
                    )));
                }
            }
            SequenceStep::WaitRefreshes(refreshes) => {
                if *refreshes == 0 {
                    return Err(EmitError::Validation(
                        "WaitRefreshes count must be non-zero".to_string(),
                    ));
                }
            }
            SequenceStep::SetPalette { .. } => {
                if in_loop {
                    return Err(EmitError::Validation(
                        "SetPalette must not appear in a loop body".to_string(),
                    ));
                }
            }
            SequenceStep::SetPaletteMulticolor { foreground, .. } => {
                if in_loop {
                    return Err(EmitError::Validation(
                        "SetPaletteMulticolor must not appear in a loop body".to_string(),
                    ));
                }
                if u8::from(*foreground) > 7 {
                    return Err(EmitError::Validation(
                        "SetPaletteMulticolor foreground must be a colour in 0..=7".to_string(),
                    ));
                }
            }
            SequenceStep::RepeatCount { count, prelude, body } => {
                if in_loop {
                    return Err(EmitError::Validation("repeats must not be nested".to_string()));
                }
                if *count > u8::MAX as u16 + 1 {
                    return Err(EmitError::Validation(
                        "RepeatCount must leave at most 255 peeled passes".to_string(),
                    ));
                }
                validate_loop_body(prelude, active)?;
                validate_loop_body(body, active)?;
            }
            SequenceStep::RepeatUntil {
                condition,
                prelude,
                body,
            } => {
                if in_loop {
                    return Err(EmitError::Validation("repeats must not be nested".to_string()));
                }
                if *condition == Condition::LoadComplete
                    && !prelude
                        .iter()
                        .chain(body.iter())
                        .any(|step| matches!(step, SequenceStep::PlayFrames { .. } | SequenceStep::WaitRefreshes(_)))
                {
                    return Err(EmitError::Validation(
                        "LoadComplete loop body must play frames or wait refreshes".to_string(),
                    ));
                }
                validate_loop_body(prelude, active)?;
                validate_loop_body(body, active)?;
                if *condition == Condition::LoadComplete {
                    // A LoadComplete loop owns the pending load: it checks until
                    // the terminal DONE/ERROR state and emits the result check.
                    *active = None;
                }
            }
            SequenceStep::End => {
                if in_loop {
                    return Err(EmitError::Validation(
                        "End must only appear at the top level".to_string(),
                    ));
                }
                if active.is_some() {
                    return Err(EmitError::Validation("End reached with a pending Load".to_string()));
                }
                if index + 1 != steps.len() {
                    return Err(EmitError::Validation("End must be the final step".to_string()));
                }
            }
        }
    }
    Ok(())
}

fn validate_loop_body(body: &[SequenceStep], active: &mut Option<ResourceId>) -> Result<(), EmitError> {
    // A load may already be in flight when a loop starts: playing the previous
    // part until that load completes is the intended interleave. What must not
    // happen is a load being *created* or *completed* inside the loop.
    let active_on_entry = *active;
    validate_steps(body, active, true)?;
    if *active != active_on_entry {
        return Err(EmitError::Validation("loop body changes a pending Load".to_string()));
    }
    Ok(())
}
