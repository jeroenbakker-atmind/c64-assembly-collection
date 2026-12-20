use std::collections::BTreeSet;

use super::{
    model::{EntryMode, Sequence, SequenceStep},
    plan::PlanError,
    resources::{DiskResource, EntryKey, Predecessor, ResourceId},
};

/// Abstract visual state while walking the script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Visible {
    Boot,
    /// The screen shows output state `S[frame]` (1-based) of `resource`.
    Frame {
        resource: ResourceId,
        frame: u16,
    },
}

/// Walk the sequence, assign an entry mode to every playback site and collect
/// the transition records that must be generated.
pub(crate) fn resolve_entries(
    sequence: &mut Sequence,
    resources: &[DiskResource],
) -> Result<BTreeSet<EntryKey>, PlanError> {
    let mut edges = BTreeSet::new();
    let mut visible = Visible::Boot;
    resolve_steps(&mut sequence.steps, &mut visible, resources, &mut edges)?;
    Ok(edges)
}

fn resolve_steps(
    steps: &mut [SequenceStep],
    visible: &mut Visible,
    resources: &[DiskResource],
    edges: &mut BTreeSet<EntryKey>,
) -> Result<(), PlanError> {
    for step in steps {
        match step {
            SequenceStep::Init => *visible = Visible::Boot,
            SequenceStep::Load(_)
            | SequenceStep::WaitLoaded
            | SequenceStep::Recycle(_)
            | SequenceStep::WaitRefreshes(_)
            | SequenceStep::SetPalette { .. }
            | SequenceStep::SetPaletteMulticolor { .. }
            | SequenceStep::End => {}

            SequenceStep::PlayFrames {
                resource,
                offset,
                count,
                entry,
            } => {
                validate_play_range(resources, *resource, *offset, *count)?;
                let mode = choose_entry(*visible, *resource, *offset);
                assign(entry, mode, *resource, *offset, edges)?;
                *visible = Visible::Frame {
                    resource: *resource,
                    frame: offset.saturating_add(*count),
                };
            }

            SequenceStep::StreamPart {
                previous,
                frames,
                entry,
                rewind_entry,
                ..
            } => {
                let resource = find_resource(resources, *previous)?;
                let frame_count = resource
                    .frame
                    .as_ref()
                    .map(|frame| frame.frame_count())
                    .ok_or_else(|| {
                        PlanError::InvalidResource(format!("resource {} is not a frame resource", resource.name))
                    })?;
                if *frames == 0 {
                    return Err(PlanError::InvalidResource(format!(
                        "StreamPart of {} has zero frames",
                        resource.name
                    )));
                }
                if *frames > frame_count {
                    return Err(PlanError::InvalidResource(format!(
                        "StreamPart of {} uses {} frames, resource has {}",
                        resource.name, frames, frame_count
                    )));
                }
                if resource.layout().is_none() {
                    return Err(PlanError::MissingFrameLayout(format!(
                        "{} is replayed by StreamPart but has no native frame layout",
                        resource.name
                    )));
                }

                let first = choose_entry(*visible, *previous, 0);
                assign(entry, first, *previous, 0, edges)?;

                let rewind = EntryMode::Entry(EntryKey {
                    target: *previous,
                    offset: 0,
                    from: Predecessor::Frame {
                        resource: *previous,
                        frame: *frames,
                    },
                });
                assign(rewind_entry, rewind, *previous, 0, edges)?;
                *visible = Visible::Frame {
                    resource: *previous,
                    frame: *frames,
                };
            }

            SequenceStep::RepeatCount { count, prelude, body } => {
                let original = body.clone();
                if *count == 0 {
                    prelude.clear();
                    body.clear();
                    continue;
                }

                let mut after_first = *visible;
                *prelude = resolve_pass(original.clone(), &mut after_first, resources, edges)?;

                if *count == 1 {
                    body.clear();
                    *visible = after_first;
                } else {
                    let mut after_back = after_first;
                    *body = resolve_pass(original, &mut after_back, resources, edges)?;
                    ensure_state_stable(after_first, after_back, "RepeatCount")?;
                    *visible = after_back;
                }
            }

            SequenceStep::RepeatUntil { prelude, body, .. } => {
                let original = body.clone();

                let mut after_first = *visible;
                *prelude = resolve_pass(original.clone(), &mut after_first, resources, edges)?;

                let mut after_back = after_first;
                *body = resolve_pass(original, &mut after_back, resources, edges)?;
                ensure_state_stable(after_first, after_back, "RepeatUntil")?;
                *visible = after_back;
            }
        }
    }
    Ok(())
}

/// Resolve one complete pass. The pass is always a fresh clone, so every step
/// starts as `Unresolved`.
fn resolve_pass(
    mut steps: Vec<SequenceStep>,
    visible: &mut Visible,
    resources: &[DiskResource],
    edges: &mut BTreeSet<EntryKey>,
) -> Result<Vec<SequenceStep>, PlanError> {
    resolve_steps(&mut steps, visible, resources, edges)?;
    Ok(steps)
}

fn ensure_state_stable(first: Visible, later: Visible, kind: &str) -> Result<(), PlanError> {
    if first == later {
        Ok(())
    } else {
        Err(PlanError::InvalidResource(format!(
            "{kind} body is not state-stable: first pass ends at {first:?}, later pass at {later:?}"
        )))
    }
}

fn choose_entry(visible: Visible, target: ResourceId, offset: u16) -> EntryMode {
    match visible {
        Visible::Boot if offset == 0 => EntryMode::Sequential,
        Visible::Boot => EntryMode::Entry(EntryKey {
            target,
            offset,
            from: Predecessor::Boot,
        }),
        Visible::Frame { resource, frame } if resource == target && frame == offset => EntryMode::Sequential,
        Visible::Frame { resource, frame } => EntryMode::Entry(EntryKey {
            target,
            offset,
            from: Predecessor::Frame { resource, frame },
        }),
    }
}

/// Assigning an already resolved site means the same emitted code can be
/// reached from two different states. That is the one case we refuse.
fn assign(
    slot: &mut EntryMode,
    mode: EntryMode,
    target: ResourceId,
    offset: u16,
    edges: &mut BTreeSet<EntryKey>,
) -> Result<(), PlanError> {
    if !matches!(slot, EntryMode::Unresolved) {
        return Err(PlanError::AmbiguousEntry(format!(
            "playback of resource {target} at offset {offset} is emitted from more than one predecessor"
        )));
    }
    *slot = mode;
    if let EntryMode::Entry(key) = mode {
        edges.insert(key);
    }
    Ok(())
}

fn validate_play_range(
    resources: &[DiskResource],
    resource: ResourceId,
    offset: u16,
    count: u16,
) -> Result<(), PlanError> {
    let resource = find_resource(resources, resource)?;
    let frame = resource
        .frame
        .as_ref()
        .ok_or_else(|| PlanError::InvalidResource(format!("resource {} is not a frame resource", resource.name)))?;
    let end = offset
        .checked_add(count)
        .ok_or_else(|| PlanError::InvalidResource(format!("play range of {} overflows", resource.name)))?;
    if count == 0 || end > frame.frame_count() {
        return Err(PlanError::InvalidResource(format!(
            "play range {}..{} exceeds {} frame count {}",
            offset,
            end,
            resource.name,
            frame.frame_count()
        )));
    }
    Ok(())
}

fn find_resource(resources: &[DiskResource], id: ResourceId) -> Result<&DiskResource, PlanError> {
    resources
        .iter()
        .find(|resource| resource.id == id)
        .ok_or_else(|| PlanError::InvalidResource(format!("unknown resource id {id}")))
}
