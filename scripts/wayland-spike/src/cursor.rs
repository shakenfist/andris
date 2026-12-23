//! The cursor side: ask the ScreenCast half for cursor metadata and report
//! whether a usable bitmap and hot spot arrive.
//!
//! What andris needs is fixed by `CursorShape`: a width and height, a hot spot
//! inside them, and `width * height` 32-bit ARGB words, rows top to bottom
//! with no padding between them. So the questions here are whether a bitmap
//! arrives at all, whether a hot spot comes with it, what pixel format it is
//! in and whether its rows are packed.
//!
//! The damage measurement hides the cursor on purpose, so that pixels the
//! compositor need not declare as damage cannot manufacture a soundness
//! failure. This is the one place that asks for it.

use std::io::Write;

use anyhow::Result;
use serde::Serialize;

use crate::capture::{CaptureOutcome, CaptureRequest, CursorBitmap, CursorRecord};
use crate::portal::OpenSession;
use crate::report::{Environment, timestamp};

/// What `CursorShape::new` requires of a cursor image, so the report can say
/// which of them the portal met.
const SHAPE_REQUIREMENTS: &str = "width and height both non-zero, the hot spot strictly inside them, and exactly width * height \
     32-bit ARGB words with rows top to bottom and no padding";

#[derive(Serialize)]
pub struct CursorReport {
    pub spike: &'static str,
    pub subcommand: &'static str,
    pub recorded_at: String,
    pub environment: Environment,
    pub portal: PortalFacts,
    pub stream: StreamFacts,
    pub arrival: Arrival,
    /// Whether what arrived can be turned into andris's own cursor type.
    pub usable: Usable,
    pub updates: Vec<CursorUpdateRow>,
    pub notes: Notes,
}

#[derive(Serialize)]
pub struct PortalFacts {
    pub screen_cast_version: u32,
    pub requested_cursor_mode: String,
    pub available_cursor_modes: Option<String>,
    pub requested_sources: String,
}

#[derive(Serialize)]
pub struct StreamFacts {
    pub node_id: u32,
    pub negotiated_width: Option<u32>,
    pub negotiated_height: Option<u32>,
    pub buffers_dequeued: u64,
    pub stream_error: Option<String>,
    pub timed_out: bool,
}

/// Did cursor metadata arrive, and did it carry an image.
#[derive(Serialize)]
pub struct Arrival {
    pub buffers_with_cursor_metadata: u64,
    /// Updates whose id was not zero. SPA uses an id of zero for "no new
    /// cursor data", so the metadata being present is not the same as a
    /// cursor having been reported.
    pub cursor_updates: u64,
    pub cursor_bitmaps: u64,
    /// Updates that rode on a buffer with no pixels, which is how a
    /// compositor reports a cursor move on its own.
    pub cursor_only_frames: u64,
}

/// What a backend could do with the first image that arrived.
#[derive(Serialize)]
pub struct Usable {
    pub requirements: &'static str,
    pub bitmap_arrived: bool,
    pub hotspot_reported: bool,
    pub hotspot: Option<(i32, i32)>,
    pub hotspot_inside_bitmap: Option<bool>,
    pub format: Option<String>,
    pub size: Option<(u32, u32)>,
    pub stride: Option<i32>,
    pub rows_packed: Option<bool>,
    pub alpha_readable: Option<bool>,
    /// Whether every pixel was fully transparent, which is what a cursor mode
    /// the compositor accepted but did not honour looks like.
    pub entirely_transparent: Option<bool>,
    /// What the portal supplies that `CursorShape` has no field for.
    pub extra_fields: Vec<&'static str>,
}

#[derive(Serialize)]
pub struct CursorUpdateRow {
    /// Counts every dequeued buffer, skipped ones included, unlike
    /// `FrameRow.index`, which counts only measured buffers.
    pub dequeued_index: u64,
    pub id: u32,
    pub flags: u32,
    pub position: (i32, i32),
    pub hotspot: (i32, i32),
    pub bitmap_offset: u32,
    pub cursor_only_frame: bool,
    pub bitmap_format: Option<String>,
    pub bitmap_size: Option<(u32, u32)>,
    pub bitmap_stride: Option<i32>,
    pub bitmap_bytes: Option<usize>,
    pub transparent_pixels: Option<u64>,
    pub translucent_pixels: Option<u64>,
    pub opaque_pixels: Option<u64>,
}

#[derive(Serialize)]
pub struct Notes {
    pub cursor_modes: &'static str,
    pub shape: &'static str,
    pub position: &'static str,
    pub capture_default: &'static str,
}

impl Notes {
    const fn new() -> Self {
        Self {
            cursor_modes: "The portal offers three cursor modes. Hidden keeps the cursor out of \
                           the stream, embedded composites it into the pixels, and metadata sends \
                           it beside them as SPA_META_Cursor. Only metadata can serve a SPICE \
                           server, which sends the cursor to the client as a shape and a position \
                           for the client to draw.",
            shape: "An id of zero means no new cursor data, and a cursor update can carry a \
                    position with no image: the image is sent when the shape changes. So a run \
                    that sees updates but no bitmap has not failed to read the metadata -- the \
                    shape did not change while it watched. Moving the pointer onto a window whose \
                    cursor differs forces one.",
            position: "SPA_META_Cursor carries a position as well as a hot spot. andris keeps \
                       those apart: CursorShape holds the image and its hot spot, and where the \
                       pointer is belongs to the inputs path, so the position reported here has \
                       no field in that type.",
            capture_default: "The capture subcommand hides the cursor by default and this one \
                              does not change that: an embedded cursor puts pixels on the screen \
                              that the compositor need not report as damage, which would read as \
                              a soundness failure the measurement invented.",
        }
    }
}

/// Build the report from a capture run that negotiated cursor metadata.
pub fn build(
    session: &OpenSession,
    request: CaptureRequest,
    requested_sources: String,
    cursor_mode: String,
    outcome: &CaptureOutcome,
) -> CursorReport {
    let tally = &outcome.tally;
    let first = outcome
        .cursors
        .iter()
        .find(|update| update.bitmap.is_some());
    CursorReport {
        spike: "wayland-spike",
        subcommand: "cursor",
        recorded_at: timestamp(),
        environment: Environment::read(),
        portal: PortalFacts {
            screen_cast_version: session.screen_cast_version,
            requested_cursor_mode: cursor_mode,
            available_cursor_modes: session
                .available_cursor_modes
                .map(|modes| format!("{modes:?}")),
            requested_sources,
        },
        stream: StreamFacts {
            node_id: request.node_id,
            negotiated_width: outcome.negotiated.map(|negotiated| negotiated.size.width),
            negotiated_height: outcome.negotiated.map(|negotiated| negotiated.size.height),
            buffers_dequeued: tally.buffers_dequeued,
            stream_error: outcome.stream_error.clone(),
            timed_out: outcome.timed_out,
        },
        arrival: Arrival {
            buffers_with_cursor_metadata: tally.buffers_with_cursor_metadata,
            cursor_updates: tally.cursor_updates,
            cursor_bitmaps: tally.cursor_bitmaps,
            cursor_only_frames: outcome
                .cursors
                .iter()
                .filter(|update| update.cursor_only_frame)
                .count() as u64,
        },
        usable: usable(first),
        updates: outcome.cursors.iter().map(row).collect(),
        notes: Notes::new(),
    }
}

/// What the first image that arrived says about whether a backend could use
/// these cursors.
fn usable(first: Option<&CursorRecord>) -> Usable {
    // An update can carry a position with no image, and such an update says
    // nothing about whether a backend could draw the cursor.
    let Some((update, bitmap)) =
        first.and_then(|update| update.bitmap.as_ref().map(|bitmap| (update, bitmap)))
    else {
        return Usable {
            requirements: SHAPE_REQUIREMENTS,
            bitmap_arrived: false,
            hotspot_reported: false,
            hotspot: None,
            hotspot_inside_bitmap: None,
            format: None,
            size: None,
            stride: None,
            rows_packed: None,
            alpha_readable: None,
            entirely_transparent: None,
            extra_fields: Vec::new(),
        };
    };
    Usable {
        requirements: SHAPE_REQUIREMENTS,
        bitmap_arrived: true,
        hotspot_reported: true,
        hotspot: Some(update.hotspot),
        hotspot_inside_bitmap: Some(hotspot_inside(update.hotspot, bitmap)),
        format: Some(bitmap.format.clone()),
        size: Some((bitmap.width, bitmap.height)),
        stride: Some(bitmap.stride),
        rows_packed: Some(i64::from(bitmap.stride) == bitmap.row_bytes as i64),
        alpha_readable: Some(bitmap.alpha_byte.is_some()),
        entirely_transparent: bitmap.alpha_byte.map(|_| {
            bitmap.translucent_pixels == 0 && bitmap.opaque_pixels == 0 && bitmap.width > 0
        }),
        extra_fields: vec!["position", "id", "flags"],
    }
}

/// Whether the hot spot falls inside the image, which `CursorShape::new`
/// requires and refuses the shape without.
fn hotspot_inside(hotspot: (i32, i32), bitmap: &CursorBitmap) -> bool {
    hotspot.0 >= 0
        && hotspot.1 >= 0
        && (hotspot.0 as i64) < i64::from(bitmap.width)
        && (hotspot.1 as i64) < i64::from(bitmap.height)
}

fn row(update: &CursorRecord) -> CursorUpdateRow {
    CursorUpdateRow {
        dequeued_index: update.dequeued_index,
        id: update.id,
        flags: update.flags,
        position: update.position,
        hotspot: update.hotspot,
        bitmap_offset: update.bitmap_offset,
        cursor_only_frame: update.cursor_only_frame,
        bitmap_format: update.bitmap.as_ref().map(|bitmap| bitmap.format.clone()),
        bitmap_size: update
            .bitmap
            .as_ref()
            .map(|bitmap| (bitmap.width, bitmap.height)),
        bitmap_stride: update.bitmap.as_ref().map(|bitmap| bitmap.stride),
        bitmap_bytes: update.bitmap.as_ref().map(|bitmap| bitmap.data_len),
        transparent_pixels: update
            .bitmap
            .as_ref()
            .map(|bitmap| bitmap.transparent_pixels),
        translucent_pixels: update
            .bitmap
            .as_ref()
            .map(|bitmap| bitmap.translucent_pixels),
        opaque_pixels: update.bitmap.as_ref().map(|bitmap| bitmap.opaque_pixels),
    }
}

/// Write the human summary.
pub fn summarise(report: &CursorReport, out: &mut impl Write) -> Result<()> {
    writeln!(out, "wayland-spike cursor, {}", report.recorded_at)?;
    writeln!(
        out,
        "  portal        ScreenCast v{}, cursor mode {}, available {}",
        report.portal.screen_cast_version,
        report.portal.requested_cursor_mode,
        report
            .portal
            .available_cursor_modes
            .as_deref()
            .unwrap_or("not reported")
    )?;
    writeln!(
        out,
        "  arrival       {}/{} buffers carried cursor metadata, {} update(s) with data, {} image(s)",
        report.arrival.buffers_with_cursor_metadata,
        report.stream.buffers_dequeued,
        report.arrival.cursor_updates,
        report.arrival.cursor_bitmaps
    )?;
    if report.usable.bitmap_arrived {
        writeln!(
            out,
            "  image         {} {}x{}, stride {}, rows {}, hot spot {:?} {}",
            report.usable.format.as_deref().unwrap_or("?"),
            report.usable.size.map_or(0, |size| size.0),
            report.usable.size.map_or(0, |size| size.1),
            report.usable.stride.unwrap_or(0),
            if report.usable.rows_packed == Some(true) {
                "packed"
            } else {
                "PADDED"
            },
            report.usable.hotspot.unwrap_or((0, 0)),
            if report.usable.hotspot_inside_bitmap == Some(true) {
                "inside the image"
            } else {
                "OUTSIDE the image"
            }
        )?;
        if report.usable.entirely_transparent == Some(true) {
            writeln!(
                out,
                "  NOTE: every pixel of the image is fully transparent, which is a cursor mode \
                 accepted but not honoured rather than a cursor."
            )?;
        }
    } else {
        writeln!(
            out,
            "  image         none arrived. An update carries an image when the shape changes, so \
             move the pointer over a window with a different cursor and run again."
        )?;
    }
    if let Some(error) = &report.stream.stream_error {
        writeln!(out, "  STREAM ERROR: {error}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitmap(width: u32, height: u32, stride: i32) -> CursorBitmap {
        CursorBitmap {
            format: "BGRA".to_string(),
            width,
            height,
            stride,
            row_bytes: u64::from(width) * 4,
            data_len: (stride.unsigned_abs() as usize) * height as usize,
            alpha_byte: Some(3),
            transparent_pixels: 0,
            translucent_pixels: 0,
            opaque_pixels: u64::from(width) * u64::from(height),
        }
    }

    fn update(hotspot: (i32, i32), bitmap: Option<CursorBitmap>) -> CursorRecord {
        CursorRecord {
            dequeued_index: 0,
            id: 1,
            flags: 0,
            position: (10, 20),
            hotspot,
            bitmap_offset: 32,
            cursor_only_frame: false,
            bitmap,
        }
    }

    #[test]
    fn a_hot_spot_is_inside_only_when_both_axes_are() {
        let image = bitmap(24, 24, 96);
        assert!(hotspot_inside((0, 0), &image));
        assert!(hotspot_inside((23, 23), &image));
        assert!(!hotspot_inside((24, 0), &image));
        assert!(!hotspot_inside((0, 24), &image));
        assert!(!hotspot_inside((-1, 0), &image));
    }

    #[test]
    fn an_update_with_no_image_reports_nothing_usable() {
        let nothing = usable(None);
        assert!(!nothing.bitmap_arrived);
        assert_eq!(nothing.hotspot, None);

        let positional = usable(Some(&update((4, 4), None)));
        assert!(!positional.bitmap_arrived);
    }

    #[test]
    fn a_packed_image_is_told_from_a_padded_one() {
        let packed = usable(Some(&update((4, 4), Some(bitmap(24, 24, 96)))));
        assert_eq!(packed.rows_packed, Some(true));
        assert_eq!(packed.hotspot_inside_bitmap, Some(true));
        assert_eq!(packed.entirely_transparent, Some(false));

        let padded = usable(Some(&update((4, 4), Some(bitmap(24, 24, 128)))));
        assert_eq!(padded.rows_packed, Some(false));
    }

    #[test]
    fn an_image_with_no_opaque_pixel_is_reported_as_transparent() {
        let mut image = bitmap(24, 24, 96);
        image.opaque_pixels = 0;
        image.transparent_pixels = 24 * 24;
        let blank = usable(Some(&update((0, 0), Some(image))));
        assert_eq!(blank.entirely_transparent, Some(true));
    }
}
