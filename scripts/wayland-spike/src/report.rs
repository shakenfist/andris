//! What the spike prints: JSON on stdout for a findings document to quote,
//! and a human summary on stderr.

use std::io::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::Serialize;

use crate::capture::{CaptureOutcome, CaptureRequest};
use crate::geometry::TILE;
use crate::portal::OpenSession;

/// Where a reader can check whether the compositor ran out of damage slots.
///
/// Mutter logs this as a `g_warning` and then collapses the damage array to a
/// single whole-frame region, which is indistinguishable in the metadata from
/// a source that never had a redraw clip. The spike does not scrape the log --
/// it is not on this process's stderr -- so the reader has to look.
pub const SLOT_STARVATION_WARNING: &str = "Not enough buffers (%d) to accommodate damaged regions \
     (%d) -- a g_warning from the compositor, so it appears on the journal of whatever serves the \
     session (`journalctl /usr/bin/gnome-shell`) or on the stderr of a compositor started by hand. One whole-frame \
     rectangle with that warning is slot starvation; one without it is a source that passed no \
     redraw clip.";

#[derive(Serialize)]
pub struct Report {
    pub spike: &'static str,
    pub subcommand: &'static str,
    pub recorded_at: String,
    pub environment: Environment,
    /// Absent on a self-test run, which connects to a PipeWire node directly
    /// and so has no portal session to describe.
    pub portal: Option<PortalFacts>,
    pub stream: StreamFacts,
    pub buffers: BufferFacts,
    pub arrival: Arrival,
    pub coarseness: Coarseness,
    pub soundness: Soundness,
    pub notes: Notes,
    pub frames: Vec<FrameRow>,
}

/// The session the measurement ran in, as the process can see it. Package
/// versions are deliberately absent: they belong to whoever records the run.
#[derive(Serialize)]
pub struct Environment {
    pub xdg_session_type: Option<String>,
    pub xdg_current_desktop: Option<String>,
    pub wayland_display: Option<String>,
    pub display: Option<String>,
}

impl Environment {
    pub fn read() -> Self {
        let variable = |name: &str| std::env::var(name).ok();
        Self {
            xdg_session_type: variable("XDG_SESSION_TYPE"),
            xdg_current_desktop: variable("XDG_CURRENT_DESKTOP"),
            wayland_display: variable("WAYLAND_DISPLAY"),
            display: variable("DISPLAY"),
        }
    }
}

#[derive(Serialize)]
pub struct PortalFacts {
    pub remote_desktop_version: u32,
    pub screen_cast_version: u32,
    pub requested_sources: String,
    pub cursor_mode: String,
    pub selected_devices: String,
    pub available_device_types: String,
    pub restore_token_returned: bool,
    pub streams: Vec<StreamRow>,
}

#[derive(Serialize)]
pub struct StreamRow {
    pub node_id: u32,
    pub size: Option<(i32, i32)>,
    pub position: Option<(i32, i32)>,
    pub source_type: Option<String>,
}

#[derive(Serialize)]
pub struct StreamFacts {
    pub node_id: u32,
    pub negotiated_format: Option<String>,
    pub negotiated_width: Option<u32>,
    pub negotiated_height: Option<u32>,
    pub bytes_per_pixel: Option<u32>,
    pub compared_bytes_per_pixel: Option<u32>,
    pub max_framerate: Option<String>,
    pub buffer_types: Vec<String>,
    pub damage_slots_requested: u32,
    pub damage_slots_negotiated: Option<u32>,
    pub stream_error: Option<String>,
    pub timed_out: bool,
    pub final_stream_state: String,
    pub stream_states: Vec<String>,
}

#[derive(Serialize)]
pub struct BufferFacts {
    pub frames_requested: usize,
    /// How many buffers the server allocated. Zero with a negotiated format
    /// means the buffer parameters were never agreed, which leaves the stream
    /// Paused and delivers nothing.
    pub allocated: u64,
    pub dequeued: u64,
    pub measured: u64,
    pub corrupted_skipped: u64,
    pub without_data: u64,
    pub unmappable: u64,
    /// Buffers whose chunk held fewer bytes than the negotiated frame needs.
    /// Skipped rather than measured: the rest of the framebuffer would hold
    /// bytes nobody wrote, and those read as changed pixels.
    pub too_short: u64,
}

/// Did the damage metadata arrive at all, and on how many buffers.
#[derive(Serialize)]
pub struct Arrival {
    pub buffers_with_damage_metadata: u64,
    pub buffers_measured: u64,
    pub fraction: f64,
}

/// How much of the screen the reported damage claimed.
#[derive(Serialize)]
pub struct Coarseness {
    pub screen_area_pixels: u64,
    /// Null on a run that measured no frames. All three are an `Option` so
    /// that such a run cannot be quoted as having measured a coarseness of
    /// zero, which is the tightest damage a compositor could report.
    pub mean_damage_area_ratio: Option<f64>,
    pub min_damage_area_ratio: Option<f64>,
    pub max_damage_area_ratio: Option<f64>,
    pub frames_reporting_the_whole_frame: u64,
    pub reported_area_union_pixels: u64,
    pub reported_area_sum_pixels: u64,
}

/// Changed pixels the reported damage did not account for.
#[derive(Serialize)]
pub struct Soundness {
    pub tile_side_pixels: u32,
    pub comparisons: u64,
    pub changed_tiles: u64,
    pub changed_tiles_outside_damage: u64,
    pub changed_tiles_partly_covered: u64,
    pub changed_pixels: u64,
    pub changed_pixels_outside_damage: u64,
    /// None when nothing was compared, so a run that measured nothing cannot be quoted as sound.
    pub sound: Option<bool>,
}

#[derive(Serialize)]
pub struct Notes {
    pub arrival: &'static str,
    pub coarseness: &'static str,
    pub soundness: &'static str,
    pub buffers_without_metadata: &'static str,
    pub corrupted_chunks: &'static str,
    pub stale_damage_tail: &'static str,
    pub slot_starvation: &'static str,
    pub cursor: &'static str,
}

impl Notes {
    const fn new() -> Self {
        Self {
            arrival: "How many measured buffers carried SPA_META_VideoDamage. Both Mutter's \
                      virtual and monitor paths populate it on every recorded frame, so arrival \
                      does not distinguish them: only the geometry does.",
            coarseness: "The area of the union of the reported rectangles over the negotiated \
                         stream area. The union rather than the sum, because overlapping \
                         rectangles would otherwise be counted twice; reported_area_sum_pixels \
                         above the union says they overlapped.",
            soundness: "changed_tiles_outside_damage is the number this measurement exists for: \
                        tiles whose pixels changed between consecutive buffers and which no \
                        reported rectangle touches. A backend that fed damage into a tile region \
                        would never look at those tiles. Zero, or it is a correctness bug. \
                        changed_pixels_outside_damage asks the same at pixel granularity, for a \
                        backend that trusted the rectangles exactly.",
            buffers_without_metadata: "A measured buffer that carried no damage metadata is read \
                                       as the whole frame having been reported, which is all a \
                                       client could assume. It is counted in arrival separately, \
                                       so 'no metadata' is never read as 'metadata saying \
                                       everything changed'.",
            corrupted_chunks: "Buffers whose chunk is flagged SPA_CHUNK_FLAG_CORRUPTED or carries \
                               no bytes are skipped and counted, not measured. Mutter marks a \
                               cursor-only frame that way and leaves the damage array holding \
                               whatever the previous frame on that buffer wrote.",
            stale_damage_tail: "The damage array is read to its first entry with a zero side, \
                                which is SPA's end marker. Mutter writes the rectangles it has \
                                and neither zeroes nor terminates the slots behind them, so a \
                                frame reporting fewer rectangles than an earlier frame on the \
                                same buffer can leave the earlier frame's readable. That \
                                over-reports damage: it inflates coarseness, and a stale \
                                rectangle can also cover a region the compositor omitted, which \
                                biases soundness toward zero. Each frame's \
                                rectangles_repeated_from_buffer says how much of its array may be \
                                stale.",
            slot_starvation: SLOT_STARVATION_WARNING,
            cursor: "The cursor mode is reported above. With the cursor embedded in the stream, \
                     cursor movement puts pixels on the screen that the compositor need not \
                     report as damage, which would show up as changed tiles outside the reported \
                     damage. Hidden is the default for that reason.",
        }
    }
}

#[derive(Serialize)]
pub struct FrameRow {
    pub index: u64,
    pub damage_metadata_present: bool,
    /// Valid entries in the damage array, and how many of them still had
    /// pixels inside the framebuffer once clipped to it.
    pub reported_rectangles: usize,
    /// Of those, how many equal the same slot of the previous frame on this buffer, so may be stale.
    pub rectangles_repeated_from_buffer: Option<usize>,
    pub damage_rectangles: usize,
    pub damage_slots: Option<u32>,
    pub damage_area_union_pixels: u64,
    pub damage_area_sum_pixels: u64,
    pub damage_area_ratio: f64,
    pub rectangles: Vec<[i64; 4]>,
    pub changed_tiles: Option<u64>,
    pub changed_tiles_outside_damage: Option<u64>,
    pub changed_tiles_partly_covered: Option<u64>,
    pub changed_pixels: Option<u64>,
    pub changed_pixels_outside_damage: Option<u64>,
}

/// Build the report from a finished run.
pub fn build(
    session: Option<&OpenSession>,
    request: CaptureRequest,
    requested_sources: String,
    cursor_mode: String,
    outcome: &CaptureOutcome,
) -> Report {
    let tally = &outcome.tally;
    let screen_area = outcome
        .negotiated
        .map_or(0, |negotiated| negotiated.size.area());
    let ratios: Vec<f64> = outcome
        .frames
        .iter()
        .map(|frame| frame.coarseness)
        .collect();
    let measured = tally.buffers_measured;

    Report {
        spike: "wayland-spike",
        subcommand: "capture",
        recorded_at: timestamp(),
        environment: Environment::read(),
        portal: session.map(|session| PortalFacts {
            remote_desktop_version: session.remote_desktop_version,
            screen_cast_version: session.screen_cast_version,
            requested_sources,
            cursor_mode,
            selected_devices: format!("{:?}", session.devices),
            available_device_types: format!("{:?}", session.available_device_types),
            restore_token_returned: session.restore_token.is_some(),
            streams: session
                .streams
                .iter()
                .map(|stream| StreamRow {
                    node_id: stream.node_id,
                    size: stream.size,
                    position: stream.position,
                    source_type: stream.source_type.map(|kind| format!("{kind:?}")),
                })
                .collect(),
        }),
        stream: StreamFacts {
            node_id: request.node_id,
            negotiated_format: outcome
                .negotiated
                .map(|negotiated| format!("{:?}", negotiated.format)),
            negotiated_width: outcome.negotiated.map(|negotiated| negotiated.size.width),
            negotiated_height: outcome.negotiated.map(|negotiated| negotiated.size.height),
            bytes_per_pixel: outcome.negotiated.map(|n| n.bytes_per_pixel),
            compared_bytes_per_pixel: outcome.negotiated.map(|n| n.compared_bytes),
            max_framerate: outcome
                .negotiated
                .map(|n| format!("{}/{}", n.max_framerate.num, n.max_framerate.denom)),
            buffer_types: outcome.buffer_types.clone(),
            damage_slots_requested: request.damage_slots,
            damage_slots_negotiated: tally.damage_slots_negotiated,
            stream_error: outcome.stream_error.clone(),
            timed_out: outcome.timed_out,
            final_stream_state: outcome.final_state.clone(),
            stream_states: outcome.state_history.clone(),
        },
        buffers: BufferFacts {
            frames_requested: request.frames,
            allocated: tally.buffers_allocated,
            dequeued: tally.buffers_dequeued,
            measured,
            corrupted_skipped: tally.buffers_corrupted,
            without_data: tally.buffers_without_data,
            unmappable: tally.buffers_unmappable,
            too_short: tally.buffers_short,
        },
        arrival: Arrival {
            buffers_with_damage_metadata: tally.buffers_with_damage_metadata,
            buffers_measured: measured,
            fraction: ratio(tally.buffers_with_damage_metadata, measured),
        },
        coarseness: Coarseness {
            screen_area_pixels: screen_area,
            mean_damage_area_ratio: mean(&ratios),
            min_damage_area_ratio: extreme(&ratios, f64::min),
            max_damage_area_ratio: extreme(&ratios, f64::max),
            frames_reporting_the_whole_frame: outcome
                .frames
                .iter()
                .filter(|frame| screen_area > 0 && frame.damage_union_area >= screen_area)
                .count() as u64,
            reported_area_union_pixels: tally.damage_union_area,
            reported_area_sum_pixels: tally.damage_sum_area,
        },
        soundness: Soundness {
            tile_side_pixels: TILE,
            comparisons: tally.comparisons,
            changed_tiles: tally.diff.changed_tiles,
            changed_tiles_outside_damage: tally.diff.changed_tiles_outside_damage,
            changed_tiles_partly_covered: tally.diff.changed_tiles_partly_covered,
            changed_pixels: tally.diff.changed_pixels,
            changed_pixels_outside_damage: tally.diff.changed_pixels_outside_damage,
            sound: (tally.comparisons > 0).then_some(tally.diff.changed_tiles_outside_damage == 0),
        },
        notes: Notes::new(),
        frames: outcome
            .frames
            .iter()
            .map(|frame| FrameRow {
                index: frame.index,
                damage_metadata_present: frame.damage_metadata_present,
                reported_rectangles: frame.reported_rectangles,
                rectangles_repeated_from_buffer: frame.rectangles_repeated_from_buffer,
                damage_rectangles: frame.damage_rectangles,
                damage_slots: frame.damage_slots,
                damage_area_union_pixels: frame.damage_union_area,
                damage_area_sum_pixels: frame.damage_sum_area,
                damage_area_ratio: frame.coarseness,
                rectangles: frame
                    .rectangles
                    .iter()
                    .map(|rectangle| [rectangle.x, rectangle.y, rectangle.width, rectangle.height])
                    .collect(),
                changed_tiles: frame.diff.map(|diff| diff.changed_tiles),
                changed_tiles_outside_damage: frame
                    .diff
                    .map(|diff| diff.changed_tiles_outside_damage),
                changed_tiles_partly_covered: frame
                    .diff
                    .map(|diff| diff.changed_tiles_partly_covered),
                changed_pixels: frame.diff.map(|diff| diff.changed_pixels),
                changed_pixels_outside_damage: frame
                    .diff
                    .map(|diff| diff.changed_pixels_outside_damage),
            })
            .collect(),
    }
}

fn ratio(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        return 0.0;
    }
    part as f64 / whole as f64
}

fn mean(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    Some(values.iter().sum::<f64>() / values.len() as f64)
}

fn extreme(values: &[f64], pick: fn(f64, f64) -> f64) -> Option<f64> {
    values.iter().copied().reduce(pick)
}

/// Write the human summary. Terse, and loud where the answer is a bug.
pub fn summarise(report: &Report, out: &mut impl Write) -> Result<()> {
    writeln!(out, "wayland-spike capture, {}", report.recorded_at)?;
    writeln!(
        out,
        "  stream        node {} {}, {}, {} buffer(s)",
        report.stream.node_id,
        match (
            report.stream.negotiated_width,
            report.stream.negotiated_height
        ) {
            (Some(width), Some(height)) => format!("{width}x{height}"),
            _ => "unnegotiated".to_string(),
        },
        report
            .stream
            .negotiated_format
            .clone()
            .unwrap_or_else(|| "no format".to_string()),
        report.stream.buffer_types.join(", ")
    )?;
    writeln!(
        out,
        "  damage slots  {} requested, {} negotiated",
        report.stream.damage_slots_requested,
        match report.stream.damage_slots_negotiated {
            Some(slots) => slots.to_string(),
            None => "none seen".to_string(),
        }
    )?;
    writeln!(
        out,
        "  states        {}",
        if report.stream.stream_states.is_empty() {
            "none recorded".to_string()
        } else {
            report.stream.stream_states.join(" -> ")
        }
    )?;
    writeln!(
        out,
        "  buffers       {} allocated, {} dequeued, {} measured, {} corrupted and skipped, {} too short",
        report.buffers.allocated,
        report.buffers.dequeued,
        report.buffers.measured,
        report.buffers.corrupted_skipped,
        report.buffers.too_short
    )?;
    writeln!(
        out,
        "  arrival       {}/{} measured buffers carried damage metadata",
        report.arrival.buffers_with_damage_metadata, report.arrival.buffers_measured
    )?;
    match (
        report.coarseness.mean_damage_area_ratio,
        report.coarseness.min_damage_area_ratio,
        report.coarseness.max_damage_area_ratio,
    ) {
        (Some(mean), Some(min), Some(max)) => writeln!(
            out,
            "  coarseness    mean {mean:.4} of the screen (min {min:.4}, max {max:.4}); {} frame(s) reported the whole frame",
            report.coarseness.frames_reporting_the_whole_frame
        )?,
        // No frame was measured. Printing a mean of zero here would say the
        // compositor reported the tightest damage there is.
        _ => writeln!(
            out,
            "  coarseness    not measured: no buffer carried a frame"
        )?,
    }
    writeln!(
        out,
        "  soundness     {} changed {}x{} tile(s) outside all reported damage, of {} changed, over {} comparison(s)",
        report.soundness.changed_tiles_outside_damage,
        report.soundness.tile_side_pixels,
        report.soundness.tile_side_pixels,
        report.soundness.changed_tiles,
        report.soundness.comparisons
    )?;
    writeln!(
        out,
        "                {} changed pixel(s) outside all reported damage, {} tile(s) only partly covered",
        report.soundness.changed_pixels_outside_damage,
        report.soundness.changed_tiles_partly_covered
    )?;
    if report.soundness.sound == Some(false) {
        writeln!(
            out,
            "  UNSOUND: the compositor reported no damage for {} changed tile(s). A backend that \
             trusted this damage would have shipped stale pixels.",
            report.soundness.changed_tiles_outside_damage
        )?;
    }
    if report.soundness.comparisons == 0 {
        writeln!(
            out,
            "  NOTE: no two measured buffers to compare, so soundness says nothing yet."
        )?;
    }
    if report
        .stream
        .damage_slots_negotiated
        .is_some_and(|slots| slots < 2)
    {
        writeln!(
            out,
            "  NOTE: one damage slot was negotiated, so whole-frame damage is expected from every \
             source, including a virtual one. This is not evidence about the compositor."
        )?;
    }
    if report.stream.timed_out {
        writeln!(
            out,
            "  NOTE: the capture deadline passed before {} buffers were measured. The stream was \
             left {}.",
            report.buffers.frames_requested, report.stream.final_stream_state
        )?;
    }
    if let Some(error) = &report.stream.stream_error {
        writeln!(out, "  STREAM ERROR: {error}")?;
    }
    Ok(())
}

/// The current time as `YYYY-MM-DDTHH:MM:SSZ`, so a findings document can name
/// the date a number was measured on without a dependency on a date crate.
pub fn timestamp() -> String {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(since) => format_utc(since.as_secs()),
        Err(_) => "before 1970".to_string(),
    }
}

/// Seconds since the epoch as a UTC timestamp, by the civil-from-days
/// algorithm: shift the epoch to 1 March so that the leap day falls at the end
/// of the year, then undo the shift.
fn format_utc(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let time = seconds % 86_400;
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        time / 3_600,
        (time % 3_600) / 60,
        time % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_seconds_become_a_utc_timestamp() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(format_utc(1_766_361_600), "2025-12-22T00:00:00Z");
        assert_eq!(format_utc(1_767_139_199), "2025-12-30T23:59:59Z");
    }

    #[test]
    fn a_ratio_of_nothing_is_zero_rather_than_a_division_by_zero() {
        assert_eq!(ratio(0, 0), 0.0);
        assert_eq!(mean(&[]), None);
        assert_eq!(extreme(&[], f64::min), None);
        assert_eq!(extreme(&[], f64::max), None);
    }

    #[test]
    fn a_run_that_measured_nothing_reports_no_coarseness_rather_than_zero() {
        // A mean of 0.0 beside a null minimum and maximum would read as
        // damage tighter than any compositor can report, rather than as
        // nothing having been measured at all.
        assert_eq!(mean(&[]), None);
        assert_eq!(mean(&[0.5, 0.25]), Some(0.375));
    }

    #[test]
    fn extremes_are_the_values_measured_and_not_a_seed() {
        assert_eq!(extreme(&[0.5, 1.0, 0.25], f64::min), Some(0.25));
        assert_eq!(extreme(&[0.5, 1.0, 0.25], f64::max), Some(1.0));
    }
}
