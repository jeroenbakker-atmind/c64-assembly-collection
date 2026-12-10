use super::{
    model::{Sequence, SequenceStep},
    resources::{BridgeStrategy, DiskLocation, Predecessor, ResourceId},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimingStatus {
    Boot,
    Ok,
    Tight,
    UnderrunRisk,
}

impl TimingStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            TimingStatus::Boot => "boot",
            TimingStatus::Ok => "OK",
            TimingStatus::Tight => "TIGHT",
            TimingStatus::UnderrunRisk => "UNDERRUN_RISK",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResourceReport {
    pub resource_id: ResourceId,
    pub name: String,
    pub act: Option<u32>,
    pub frame_count: Option<u16>,
    pub bytes: usize,
    pub sectors: u8,
    pub start: DiskLocation,
    pub dest: u16,
    pub lead_frames: Option<u16>,
    pub need_ms: f32,
    pub margin_ms: Option<f32>,
    pub status: TimingStatus,
}

impl ResourceReport {
    pub fn markdown_table(reports: &[ResourceReport]) -> String {
        let mut out = String::new();
        out.push_str("| resource | id | act | frames | bytes | sectors | t/s start | dest | lead frames | need ms | margin ms | status |\n");
        out.push_str("|---------:|---:|----:|-------:|------:|--------:|----------:|-----:|------------:|--------:|----------:|:------:|\n");
        for report in reports {
            let act = report.act.map(|act| act.to_string()).unwrap_or_else(|| "-".to_string());
            let frames = report
                .frame_count
                .map(|count| count.to_string())
                .unwrap_or_else(|| "-".to_string());
            let lead = report
                .lead_frames
                .map(|frames| frames.to_string())
                .unwrap_or_else(|| "-".to_string());
            let margin = report
                .margin_ms
                .map(|margin| format!("{margin:.0}"))
                .unwrap_or_else(|| "-".to_string());
            out.push_str(&format!(
                "| {:<8} | {:>2} | {:>3} | {:>6} | {:>5} | {:>7} | {}/{} | {:>4X} | {:>11} | {:>7.0} | {:>9} | {} |\n",
                report.name,
                report.resource_id,
                act,
                frames,
                report.bytes,
                report.sectors,
                report.start.track,
                report.start.sector,
                report.dest,
                lead,
                report.need_ms,
                margin,
                report.status.as_str(),
            ));
        }
        out
    }
}

/// Diagnostics for one generated transition record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryReport {
    pub target: ResourceId,
    pub target_name: String,
    /// 0-based target offset.
    pub target_offset: u16,
    pub from: Predecessor,
    pub from_name: Option<String>,
    pub strategy: BridgeStrategy,
    pub bytes: u16,
    pub offset: u16,
}

impl EntryReport {
    pub fn markdown_table(entries: &[EntryReport]) -> String {
        let mut out = String::new();
        out.push_str("| edge | target frame | strategy | bytes | offset |\n");
        out.push_str("|------|-------------:|----------|------:|-------:|\n");
        for entry in entries {
            let from = match &entry.from {
                Predecessor::Boot => "boot".to_string(),
                Predecessor::Frame { resource, frame } => {
                    let name = entry.from_name.as_deref().unwrap_or("?");
                    format!("{name}({resource})@{frame}")
                }
            };
            out.push_str(&format!(
                "| {from} -> {}@{} | {} | {:?} | {} | {} |\n",
                entry.target_name,
                entry.target_offset,
                entry.target_offset + 1,
                entry.strategy,
                entry.bytes,
                entry.offset,
            ));
        }
        out
    }
}

/// Adds sequence-derived timing information to resource reports.
pub fn annotate_timing(
    reports: &mut [ResourceReport],
    sequence: &Sequence,
    refreshes_per_frame: u8,
    safety_margin_frames: u8,
) {
    let mut state = TimingWalkState::default();
    walk_steps(&sequence.steps, &mut state);
    let frame_ms = refreshes_per_frame as f32 * 20.0;

    for report in reports.iter_mut() {
        if state.boot_resources.contains(&report.resource_id) {
            // The cold-start transfer has no frame budget to overlap; it is a
            // deliberate boot hold, not an underrun risk.
            report.lead_frames = Some(0);
            report.margin_ms = None;
            report.status = TimingStatus::Boot;
            continue;
        }
        if let Some(lead_frames) = state.lead_frames.get(&report.resource_id).copied() {
            report.lead_frames = Some(lead_frames);
            let available_ms = lead_frames as f32 * frame_ms;
            let margin_ms = available_ms - report.need_ms;
            report.margin_ms = Some(margin_ms);
            report.status = if margin_ms < 0.0 {
                TimingStatus::UnderrunRisk
            } else if margin_ms < safety_margin_frames as f32 * frame_ms {
                TimingStatus::Tight
            } else {
                TimingStatus::Ok
            };
        }
    }
}

#[derive(Default)]
struct TimingWalkState {
    pending: Option<(ResourceId, u16, bool)>,
    boot_candidate: bool,
    boot_resources: std::collections::BTreeSet<ResourceId>,
    lead_frames: std::collections::BTreeMap<ResourceId, u16>,
}

fn walk_steps(steps: &[SequenceStep], state: &mut TimingWalkState) {
    for step in steps {
        match step {
            SequenceStep::Init => {
                state.boot_candidate = true;
            }
            SequenceStep::Load(resource) => {
                state.pending = Some((*resource, 0, state.boot_candidate));
            }
            SequenceStep::StreamPart { next, frames, .. } => {
                state.boot_candidate = false;
                state.lead_frames.insert(*next, *frames);
            }
            SequenceStep::PlayFrames { count, .. } => {
                if let Some((_, lead, _)) = state.pending.as_mut() {
                    *lead = lead.saturating_add(*count);
                }
            }
            SequenceStep::WaitLoaded => {
                if let Some((resource, lead, boot)) = state.pending.take() {
                    if boot && lead == 0 {
                        state.boot_resources.insert(resource);
                    } else {
                        state.lead_frames.insert(resource, lead);
                    }
                    state.boot_candidate = false;
                }
            }
            SequenceStep::RepeatCount { prelude, body, .. } | SequenceStep::RepeatUntil { prelude, body, .. } => {
                // Loops that only play frames while a load is in flight still
                // contribute their lead frames to that load.
                walk_steps(prelude, state);
                walk_steps(body, state);
            }
            _ => {}
        }
    }
}
