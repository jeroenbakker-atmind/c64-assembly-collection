//! Build-time markdown report with Mermaid packet diagrams.
//!
//! The disk diagram is derived from the finished D64 image so that the
//! application PRG chains and every mastered resource sector are authoritative.
//! The memory diagram is derived from the generated PRG length and the final
//! resource destinations in the planner.

use std::collections::BTreeMap;
use std::io;

use c64::create_disk::MasteredRange;
use cbm::disk::{directory::FileType, file::FileOps, Disk, D64};

use crate::sequence::ResourcePlan;

const MEMORY_CELL_SIZE: usize = 64;
const MEMORY_CELL_COUNT: usize = 65536 / MEMORY_CELL_SIZE;
const MEMORY_BITS_PER_ROW: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiskTrack {
    track: u8,
    sectors: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PacketField {
    first: usize,
    last: usize,
    label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MemorySegment {
    first_bit: usize,
    last_bit: usize,
    label: String,
}

#[derive(Debug, Clone, PartialEq)]
struct DiskFile {
    name: String,
    file_type: FileType,
    first_sector: (u8, u8),
    sector_count: usize,
}

struct DiskMap {
    labels: BTreeMap<(u8, u8), String>,
    files: Vec<DiskFile>,
}

/// Render the complete `build-<introname>.md` report.
pub fn render_build_report(
    intro_name: &str,
    disk_name: &str,
    disk: &D64,
    plan: &ResourcePlan,
    ranges: &[MasteredRange],
    prg: &[u8],
) -> io::Result<String> {
    let format = disk.disk_format()?;
    let tracks: Vec<DiskTrack> = (format.first_track..=format.last_track)
        .map(|track| DiskTrack {
            track,
            sectors: format.sectors_in_track(track),
        })
        .collect();
    let disk_map = collect_disk_map(disk, plan, ranges)?;

    let program_len = prg.len().saturating_sub(2);
    let disk_diagram = disk_packet_mermaid(disk_name, &tracks, &disk_map.labels);
    let memory_diagram = memory_packet_mermaid(&format!("Memory map: {intro_name}"), program_len);

    let mut out = String::new();
    out.push_str(&format!("# Build report: {intro_name}\n\n"));
    out.push_str("## Disk layout\n\n");
    out.push_str(&disk_diagram);
    out.push('\n');
    out.push_str(
        "`X` marks sectors that do not exist on this disk and `free` marks unused sectors. \
         `interleave` marks sector 0 on each data track, which the streaming planner skips \
         because of its interleave rule; DOS files can still use it. Track 18 is the CBM DOS \
         directory/index track.\n\n",
    );
    out.push_str("### Files\n\n");
    out.push_str("| file | type | first t/s | sectors |\n");
    out.push_str("|------|------|-----------|--------:|\n");
    for file in &disk_map.files {
        out.push_str(&format!(
            "| {} | {} | {}/{} | {} |\n",
            file.name, file.file_type, file.first_sector.0, file.first_sector.1, file.sector_count,
        ));
    }

    out.push_str("\n## Memory map\n\n");
    out.push_str(&memory_diagram);
    out.push('\n');
    out.push_str(
        "One bit is 64 bytes, so zero page occupies four bits and each row covers 32 bits \
         (2 KB). The application extent is taken from the current build. Resource destinations \
         and frame-slot assignments change as the intro grows, so the diagram does not \
         enumerate them; the resource table below lists the actual destinations.\n\n",
    );
    out.push_str("### Resources\n\n");
    out.push_str("| resource | id | dest | bytes | sectors | disk start |\n");
    out.push_str("|----------|---:|-----:|------:|--------:|------------|\n");
    for range in &plan.ranges {
        out.push_str(&format!(
            "| {} | {} | ${:04X} | {} | {} | {}/{} |\n",
            range.name,
            range.resource_id,
            range.dest,
            range.payload_bytes,
            range.sector_count,
            range.start.track,
            range.start.sector,
        ));
    }

    Ok(out)
}

fn collect_disk_map(disk: &D64, plan: &ResourcePlan, ranges: &[MasteredRange]) -> io::Result<DiskMap> {
    let format = disk.disk_format()?;
    let mut labels = BTreeMap::new();
    for track in format.first_track..=format.last_track {
        for sector in 0..format.sectors_in_track(track) {
            // The planner's interleave permutation starts at physical sector 1,
            // so sector 0 is outside the resource pool. It is still BAM-free and
            // DOS files may occupy it, so resources and file chains overwrite
            // this label below.
            let label = if sector == 0 && track != format.directory_track {
                "interleave"
            } else {
                "free"
            };
            labels.insert((track, sector), label.to_string());
        }
    }

    for (range, load_range) in ranges.iter().zip(&plan.ranges) {
        for &(track, sector) in &range.locations {
            labels.insert((track, sector), load_range.name.clone());
        }
    }

    let mut files = Vec::new();
    for entry in disk.directory()? {
        let file = disk.open_file_from_entry(&entry)?;
        let sectors = file.occupied_sectors()?;
        let name = entry.filename.to_string();
        for location in &sectors {
            labels.insert((location.0, location.1), name.clone());
        }
        files.push(DiskFile {
            name,
            file_type: entry.file_attributes.file_type,
            first_sector: (entry.first_sector.0, entry.first_sector.1),
            sector_count: sectors.len(),
        });
    }

    // The whole directory track is reserved by CBM DOS. Mark it last so the
    // report always identifies the index even when the directory is empty.
    for sector in 0..format.sectors_in_track(format.directory_track) {
        let label = if sector == 0 { "index BAM" } else { "index dir" };
        labels.insert((format.directory_track, sector), label.to_string());
    }

    Ok(DiskMap { labels, files })
}

fn disk_packet_mermaid(disk_name: &str, tracks: &[DiskTrack], labels: &BTreeMap<(u8, u8), String>) -> String {
    let bits_per_row = tracks
        .iter()
        .map(|track| track.sectors as usize)
        .max()
        .unwrap_or(1)
        .max(1);
    let mut fields = Vec::with_capacity(tracks.len() * bits_per_row);

    for (row, track) in tracks.iter().enumerate() {
        let row_base = row * bits_per_row;
        let mut slot = 0;
        while slot < bits_per_row {
            let label = disk_sector_label(track, slot, labels);
            let mut end = slot;
            while end + 1 < bits_per_row && disk_sector_label(track, end + 1, labels) == label {
                end += 1;
            }
            fields.push(PacketField {
                first: row_base + slot,
                last: row_base + end,
                label,
            });
            slot = end + 1;
        }
    }

    render_packet(&format!("Disk {disk_name}"), bits_per_row, &fields)
}

fn disk_sector_label(track: &DiskTrack, slot: usize, labels: &BTreeMap<(u8, u8), String>) -> String {
    if slot >= track.sectors as usize {
        return "X".to_string();
    }
    labels
        .get(&(track.track, slot as u8))
        .cloned()
        .unwrap_or_else(|| "free".to_string())
}

fn memory_packet_mermaid(title: &str, program_len: usize) -> String {
    let segments = memory_segments(program_len);
    let fields: Vec<PacketField> = segments
        .into_iter()
        .map(|segment| PacketField {
            first: segment.first_bit,
            last: segment.last_bit,
            label: segment.label,
        })
        .collect();
    render_packet(title, MEMORY_BITS_PER_ROW, &fields)
}

fn memory_segments(program_len: usize) -> Vec<MemorySegment> {
    let mut cells: Vec<Option<String>> = vec![None; MEMORY_CELL_COUNT];

    fill_cells(&mut cells, 0x0000, 0x00FF, "Zero page");
    fill_cells(&mut cells, 0x0100, 0x07FF, "Stack / KERNAL workspace");
    fill_cells(&mut cells, 0x0800, 0x27FF, "Application free");
    fill_cells(&mut cells, 0x2800, 0x2FFF, "Charset");
    fill_cells(&mut cells, 0x3000, 0x33FF, "Screen RAM");
    fill_cells(&mut cells, 0x3400, 0x3DFF, "Scratch / growth margin");
    fill_cells(&mut cells, 0x3E00, 0x3EFF, "Runtime status");
    fill_cells(&mut cells, 0x3F00, 0x3FFF, "Spare program RAM");
    fill_cells(&mut cells, 0x4000, 0x9FFF, "Resources");
    fill_cells(&mut cells, 0xA000, 0xBFFF, "Music region");
    fill_cells(&mut cells, 0xC000, 0xCFFF, "Free RAM");
    fill_cells(&mut cells, 0xD000, 0xD3FF, "VIC-II registers");
    fill_cells(&mut cells, 0xD400, 0xD7FF, "SID registers");
    fill_cells(&mut cells, 0xD800, 0xDBFF, "Color RAM");
    fill_cells(&mut cells, 0xDC00, 0xDFFF, "CIA / I/O");
    fill_cells(&mut cells, 0xE000, 0xFFFF, "KERNAL ROM");

    if program_len > 0 {
        let end = (0x0800usize + program_len).min(0x27FF) as u16;
        fill_cells(&mut cells, 0x0801, end, "Application");
    }

    let mut segments: Vec<MemorySegment> = Vec::new();
    for (bit, label) in cells.into_iter().enumerate() {
        let label = label.unwrap_or_else(|| "free".to_string());
        match segments.last_mut() {
            Some(segment) if segment.label == label => segment.last_bit = bit,
            _ => segments.push(MemorySegment {
                first_bit: bit,
                last_bit: bit,
                label,
            }),
        }
    }
    segments
}

fn fill_cells(cells: &mut [Option<String>], start: u16, end: u16, label: impl Into<String>) {
    if start > end {
        return;
    }
    let first = start as usize / MEMORY_CELL_SIZE;
    let last = end as usize / MEMORY_CELL_SIZE;
    let label = label.into();
    for cell in &mut cells[first..=last] {
        *cell = Some(label.clone());
    }
}

fn render_packet(title: &str, bits_per_row: usize, fields: &[PacketField]) -> String {
    let mut out = String::new();
    out.push_str("```mermaid\n");
    out.push_str("---\n");
    out.push_str(&format!("title: \"{}\"\n", escape_yaml(title)));
    out.push_str("config:\n");
    out.push_str("  packet:\n");
    out.push_str(&format!("    bitsPerRow: {bits_per_row}\n"));
    out.push_str("---\n");
    out.push_str("packet-beta\n");
    for field in fields {
        if field.first == field.last {
            out.push_str(&format!("  {}: \"{}\"\n", field.first, escape_label(&field.label)));
        } else {
            out.push_str(&format!(
                "  {}-{}: \"{}\"\n",
                field.first,
                field.last,
                escape_label(&field.label)
            ));
        }
    }
    out.push_str("```\n");
    out
}

fn escape_yaml(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn escape_label(value: &str) -> String {
    value.replace('"', "'").replace('\n', " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(track: u8, sectors: u8) -> DiskTrack {
        DiskTrack { track, sectors }
    }

    #[test]
    fn disk_packet_uses_the_widest_track_and_marks_missing_sectors() {
        let tracks = [track(1, 21), track(18, 19), track(25, 18)];
        let mut labels = BTreeMap::new();
        labels.insert((1, 0), "act1".to_string());
        labels.insert((18, 0), "index BAM".to_string());
        for sector in 1..19 {
            labels.insert((18, sector), "index dir".to_string());
        }

        let diagram = disk_packet_mermaid("development", &tracks, &labels);

        assert!(diagram.contains("bitsPerRow: 21"));
        assert!(diagram.contains("0: \"act1\""));
        assert!(diagram.contains("1-20: \"free\""));
        assert!(diagram.contains("21: \"index BAM\""));
        assert!(diagram.contains("22-39: \"index dir\""));
        // Track 18 has two non-existent sector slots at indices 19 and 20.
        assert!(diagram.contains("40-41: \"X\""));
        // Track 25 has three non-existent slots.
        assert!(diagram.contains("60-62: \"X\""));
        assert!(!diagram.contains("T01/S00"));
    }

    #[test]
    fn memory_packet_covers_64k_in_64_byte_cells() {
        let segments = memory_segments(256);
        let diagram = memory_packet_mermaid("test", 256);

        assert!(diagram.contains("bitsPerRow: 32"));
        assert_eq!(segments.first().unwrap().first_bit, 0);
        assert_eq!(segments.last().unwrap().last_bit, 1023);
        for pair in segments.windows(2) {
            assert_eq!(pair[0].last_bit + 1, pair[1].first_bit);
        }

        let zero_page = segments.iter().find(|segment| segment.label == "Zero page").unwrap();
        assert_eq!((zero_page.first_bit, zero_page.last_bit), (0, 3));

        for required in [
            "Application",
            "Application free",
            "Charset",
            "Screen RAM",
            "Color RAM",
            "Resources",
            "Music region",
            "KERNAL ROM",
        ] {
            assert!(
                segments
                    .iter()
                    .any(|segment| segment.label.eq_ignore_ascii_case(required)),
                "missing {required}"
            );
        }
    }

    #[test]
    fn memory_packet_shows_application_usage_without_resource_names() {
        let segments = memory_segments(256);
        let diagram = memory_packet_mermaid("test", 256);

        let application = segments.iter().find(|segment| segment.label == "Application").unwrap();
        assert_eq!(application.first_bit, 0x0801 / MEMORY_CELL_SIZE);
        assert_eq!(application.last_bit, (0x0800 + 256) / MEMORY_CELL_SIZE);

        let resources = segments.iter().find(|segment| segment.label == "Resources").unwrap();
        assert_eq!(resources.first_bit, 0x4000 / MEMORY_CELL_SIZE);
        assert_eq!(resources.last_bit, 0x9FFF / MEMORY_CELL_SIZE);

        let music = segments.iter().find(|segment| segment.label == "Music region").unwrap();
        assert_eq!(music.first_bit, 0xA000 / MEMORY_CELL_SIZE);
        assert_eq!(music.last_bit, 0xBFFF / MEMORY_CELL_SIZE);

        assert!(diagram.contains("32-36: \"Application\""));
        assert!(diagram.contains("37-159: \"Application free\""));
        assert!(diagram.contains("256-639: \"Resources\""));
        assert!(!diagram.contains("act1"));
        assert!(!diagram.contains("Frame slots"));
    }

    #[test]
    fn packet_rendering_escapes_labels_and_yaml_titles() {
        let fields = [PacketField {
            first: 0,
            last: 3,
            label: "say \"hello\"".to_string(),
        }];
        let diagram = render_packet("A \"title\"", 4, &fields);

        assert!(diagram.contains("title: \"A \\\"title\\\"\""));
        assert!(diagram.contains("0-3: \"say 'hello'\""));
    }
}
