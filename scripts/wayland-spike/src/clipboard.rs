//! The clipboard side: a round trip of UTF-8 text through
//! `org.freedesktop.portal.Clipboard`, in both directions.
//!
//! Outward is `SetSelection` followed by the `SelectionTransfer` signal, which
//! hands back a serial to answer with `SelectionWrite` and
//! `SelectionWriteDone`: the portal does not take the text, it asks for it
//! when something pastes. Inward is the `SelectionOwnerChanged` signal and
//! then `SelectionRead`.
//!
//! Andris's own clipboard seam is text alone -- the trait takes and yields an
//! `Arc<str>` -- so only `text/plain;charset=utf-8` is asked for here. What
//! other MIME types the portal advertises anyway is reported rather than
//! chased.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use ashpd::desktop::Session;
use ashpd::desktop::clipboard::{Clipboard, SelectionOwnerChanged, SetSelectionOptions};
use ashpd::desktop::remote_desktop::RemoteDesktop;
use futures_util::{Stream, StreamExt};
use serde::Serialize;

use crate::portal::OpenSession;
use crate::report::{Environment, timestamp};

/// Ceiling on an inbound selection read; andris carries clipboard text as an `Arc<str>`.
const INWARD_CAP_BYTES: usize = 4 * 1024 * 1024;

/// The only MIME type andris's clipboard seam can carry.
pub const TEXT_MIME: &str = "text/plain;charset=utf-8";

/// What to put on the clipboard and how long to wait for each half.
#[derive(Clone, Debug)]
pub struct ClipboardRequest {
    pub text: String,
    /// How long to wait for the portal to ask for the text it was offered.
    pub transfer_timeout: Duration,
    /// How long to wait for something else on the desktop to take the
    /// clipboard, for the inward half. Zero skips it.
    pub inbound_timeout: Duration,
    /// Put the inbound selection itself in the report. Off by default: the
    /// inward half reads whatever the operator copied in another application,
    /// which on a working desktop may be a password or a private message, and
    /// the report goes to stdout and to `--json`.
    pub echo_text: bool,
}

/// Run the round trip against an already-started session.
pub async fn probe(session: &OpenSession, request: &ClipboardRequest) -> Result<ClipboardReport> {
    let clipboard = Clipboard::new()
        .await
        .context("opening a proxy for org.freedesktop.portal.Clipboard")?;

    // Subscribed before anything is offered: the portal answers a SetSelection
    // with a SelectionTransfer, and a signal stream created afterwards would
    // miss it.
    // Boxed so the streams can be passed by reference: the signal streams the
    // proxy builds are not Unpin on their own.
    let mut transfers = Box::pin(
        clipboard
            .receive_selection_transfer()
            .await
            .context("subscribing to Clipboard.SelectionTransfer")?,
    );
    let mut owners = Box::pin(
        clipboard
            .receive_selection_owner_changed()
            .await
            .context("subscribing to Clipboard.SelectionOwnerChanged")?,
    );

    let outward = outward(session, &clipboard, &mut transfers, request).await?;
    let inward = if request.inbound_timeout.is_zero() {
        None
    } else {
        Some(inward(session, &clipboard, &mut owners, request).await?)
    };

    Ok(ClipboardReport {
        spike: "wayland-spike",
        subcommand: "clipboard",
        recorded_at: timestamp(),
        environment: Environment::read(),
        portal: PortalFacts {
            remote_desktop_version: session.remote_desktop_version,
            clipboard_version: session.clipboard_version,
            clipboard_enabled: session.clipboard_enabled,
            requested_before_start: true,
            mime_types_offered: vec![TEXT_MIME.to_string()],
        },
        outward,
        inward,
        notes: Notes::new(),
    })
}

/// Offer text, then answer the portal's request for it.
async fn outward<S>(
    session: &OpenSession,
    clipboard: &Clipboard,
    transfers: &mut S,
    request: &ClipboardRequest,
) -> Result<Outward>
where
    S: Stream<Item = (Session<RemoteDesktop>, String, u32)> + Unpin,
{
    let offered = Instant::now();
    clipboard
        .set_selection(
            session.session(),
            SetSelectionOptions::default().set_mime_types(&[TEXT_MIME]),
        )
        .await
        .context("Clipboard.SetSelection")?;

    let Ok(Some((_, mime_type, serial))) =
        tokio::time::timeout(request.transfer_timeout, transfers.next()).await
    else {
        return Ok(Outward {
            set_selection: true,
            transfer_requested: false,
            transfer_mime_type: None,
            transfer_serial: None,
            bytes_written: 0,
            write_done_reported: None,
            waited_ms: u64::try_from(offered.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
    };

    let fd = clipboard
        .selection_write(session.session(), serial)
        .await
        .context("Clipboard.SelectionWrite")?;
    let mut file = std::fs::File::from(std::os::fd::OwnedFd::from(fd));
    // A failed write is still reported to the portal, as a failed transfer, before the error is returned.
    let wrote = file.write_all(request.text.as_bytes());
    let written = if wrote.is_ok() { request.text.len() } else { 0 };
    // Closed before SelectionWriteDone, so the reader sees end of file rather
    // than waiting on a descriptor this process still holds.
    drop(file);
    clipboard
        .selection_write_done(session.session(), serial, wrote.is_ok())
        .await
        .context("Clipboard.SelectionWriteDone")?;
    wrote.context("writing the text to the file descriptor SelectionWrite returned")?;

    Ok(Outward {
        set_selection: true,
        transfer_requested: true,
        transfer_mime_type: Some(mime_type),
        transfer_serial: Some(serial),
        bytes_written: written,
        write_done_reported: Some(true),
        waited_ms: u64::try_from(offered.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

/// Wait for something else to take the clipboard, then read what it put there.
async fn inward<S>(
    session: &OpenSession,
    clipboard: &Clipboard,
    owners: &mut S,
    request: &ClipboardRequest,
) -> Result<Inward>
where
    S: Stream<Item = (Session<RemoteDesktop>, SelectionOwnerChanged)> + Unpin,
{
    let waiting = Instant::now();
    let deadline = waiting + request.inbound_timeout;
    let mut seen = Vec::new();
    // The portal announces this session's own selection too, so the wait is
    // for an announcement naming somebody else as the owner.
    let changed = loop {
        let now = Instant::now();
        if now >= deadline {
            break None;
        }
        match tokio::time::timeout(deadline - now, owners.next()).await {
            Err(_) | Ok(None) => break None,
            Ok(Some((_, changed))) => {
                seen.push(OwnerChange {
                    session_is_owner: changed.session_is_owner(),
                    mime_types: changed.mime_types().to_vec(),
                });
                if changed.session_is_owner() != Some(true) {
                    break Some(changed);
                }
            }
        }
    };

    let Some(changed) = changed else {
        return Ok(Inward {
            owner_changes: seen,
            owner_changed: false,
            mime_types_advertised: Vec::new(),
            text_mime_advertised: false,
            bytes_read: 0,
            text_is_utf8: false,
            text: None,
            read_error: None,
            waited_ms: u64::try_from(waiting.elapsed().as_millis()).unwrap_or(u64::MAX),
        });
    };

    let advertised: Vec<String> = changed.mime_types().to_vec();
    let text_offered = advertised.iter().any(|mime| mime == TEXT_MIME);
    let mut bytes = Vec::new();
    let mut read_error = None;
    match clipboard.selection_read(session.session(), TEXT_MIME).await {
        Ok(fd) => {
            let file = std::fs::File::from(std::os::fd::OwnedFd::from(fd));
            // One byte past the cap tells a selection of exactly the cap from a
            // longer one that was cut short.
            match file
                .take(INWARD_CAP_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
            {
                Err(error) => read_error = Some(error.to_string()),
                Ok(_) if bytes.len() > INWARD_CAP_BYTES => {
                    bytes.truncate(INWARD_CAP_BYTES);
                    read_error = Some(format!("selection truncated at {INWARD_CAP_BYTES} bytes"));
                }
                Ok(_) => {}
            }
        }
        Err(error) => read_error = Some(error.to_string()),
    }

    let bytes_read = bytes.len();
    let (text_is_utf8, text) = read_back(bytes, request.echo_text);
    Ok(Inward {
        owner_changes: seen,
        owner_changed: true,
        mime_types_advertised: advertised,
        text_mime_advertised: text_offered,
        bytes_read,
        text_is_utf8,
        text,
        read_error,
        waited_ms: u64::try_from(waiting.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

/// What the report says about the bytes read off the selection: whether they
/// decoded as UTF-8, and the text itself only if it was asked for.
///
/// Separated from the read so that the gate can be tested. The bytes are the
/// desktop's own clipboard, so the default has to be that they do not reach a
/// report that is printed and written to a file.
fn read_back(bytes: Vec<u8>, echo: bool) -> (bool, Option<String>) {
    let decoded = String::from_utf8(bytes).ok();
    let is_utf8 = decoded.is_some();
    (is_utf8, if echo { decoded } else { None })
}

#[derive(Serialize)]
pub struct ClipboardReport {
    pub spike: &'static str,
    pub subcommand: &'static str,
    pub recorded_at: String,
    pub environment: Environment,
    pub portal: PortalFacts,
    pub outward: Outward,
    pub inward: Option<Inward>,
    pub notes: Notes,
}

#[derive(Serialize)]
pub struct PortalFacts {
    pub remote_desktop_version: u32,
    pub clipboard_version: Option<u32>,
    /// What `Start` said: a session that did not ask for the clipboard before
    /// `Start` does not have one.
    pub clipboard_enabled: bool,
    pub requested_before_start: bool,
    pub mime_types_offered: Vec<String>,
}

#[derive(Serialize)]
pub struct Outward {
    pub set_selection: bool,
    /// Whether the portal came back asking for the text. It asks only when
    /// something pastes, so a desktop where nothing did reports false and the
    /// outward half is unanswered rather than broken.
    pub transfer_requested: bool,
    pub transfer_mime_type: Option<String>,
    pub transfer_serial: Option<u32>,
    pub bytes_written: usize,
    pub write_done_reported: Option<bool>,
    pub waited_ms: u64,
}

#[derive(Serialize)]
pub struct Inward {
    pub owner_changes: Vec<OwnerChange>,
    pub owner_changed: bool,
    pub mime_types_advertised: Vec<String>,
    pub text_mime_advertised: bool,
    pub bytes_read: usize,
    /// Whether the bytes read decoded as UTF-8, which is all andris's
    /// `Arc<str>` seam needs to know about them.
    pub text_is_utf8: bool,
    /// The selection itself, only when `--echo-text` asked for it.
    pub text: Option<String>,
    pub read_error: Option<String>,
    pub waited_ms: u64,
}

#[derive(Serialize)]
pub struct OwnerChange {
    pub session_is_owner: Option<bool>,
    pub mime_types: Vec<String>,
}

#[derive(Serialize)]
pub struct Notes {
    pub outward: &'static str,
    pub inward: &'static str,
    pub mime_types: &'static str,
}

impl Notes {
    const fn new() -> Self {
        Self {
            outward: "SetSelection offers a MIME type rather than text: the portal asks for the \
                      bytes with a SelectionTransfer signal when something on the desktop pastes, \
                      and the answer is a SelectionWrite file descriptor followed by \
                      SelectionWriteDone. So transfer_requested false means nothing pasted while \
                      the spike waited, not that the offer failed.",
            inward: "SelectionRead needs somebody else to own the selection, which the spike \
                     cannot arrange from inside itself: copy text in another application while it \
                     waits. The portal also announces this session's own selection, so the wait \
                     is for an announcement that names another owner. What arrives is whatever is \
                     really on the desktop clipboard, so the report carries its length and its \
                     UTF-8 validity and not the text, unless --echo-text asked for it.",
            mime_types: "Only text/plain;charset=utf-8 is offered and read, because andris's \
                         clipboard seam carries an Arc<str> and nothing else. What the other side \
                         advertises is recorded in mime_types_advertised without being fetched.",
        }
    }
}

/// Write the human summary.
pub fn summarise(report: &ClipboardReport, out: &mut impl Write) -> Result<()> {
    writeln!(out, "wayland-spike clipboard, {}", report.recorded_at)?;
    writeln!(
        out,
        "  portal        Clipboard v{}, enabled on the session: {}",
        report
            .portal
            .clipboard_version
            .map_or_else(|| "?".to_string(), |version| version.to_string()),
        report.portal.clipboard_enabled
    )?;
    writeln!(
        out,
        "  outward       SetSelection sent; transfer {} after {} ms{}",
        if report.outward.transfer_requested {
            "requested"
        } else {
            "NOT requested"
        },
        report.outward.waited_ms,
        match (
            &report.outward.transfer_mime_type,
            report.outward.bytes_written
        ) {
            (Some(mime), written) => format!(", {written} byte(s) written as {mime}"),
            (None, _) => String::new(),
        }
    )?;
    match &report.inward {
        None => writeln!(out, "  inward        not attempted")?,
        Some(inward) => {
            writeln!(
                out,
                "  inward        {} after {} ms, {} byte(s) read{}",
                if inward.owner_changed {
                    "another owner announced"
                } else {
                    "NO other owner announced"
                },
                inward.waited_ms,
                inward.bytes_read,
                if inward.text_mime_advertised {
                    ""
                } else {
                    " (the owner did not advertise UTF-8 text)"
                }
            )?;
            if inward.bytes_read > 0 {
                writeln!(
                    out,
                    "                the bytes read {} valid UTF-8{}",
                    if inward.text_is_utf8 {
                        "are"
                    } else {
                        "are NOT"
                    },
                    if inward.text.is_some() {
                        "; --echo-text put the selection itself in the report"
                    } else {
                        " (the selection itself is not reported; --echo-text reports it)"
                    }
                )?;
            }
            if !inward.mime_types_advertised.is_empty() {
                writeln!(
                    out,
                    "                advertised: {}",
                    inward.mime_types_advertised.join(", ")
                )?;
            }
            if let Some(error) = &inward.read_error {
                writeln!(out, "                READ FAILED: {error}")?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_selection_is_reported_only_when_it_was_asked_for() {
        let text = b"a password, as far as this can tell".to_vec();
        assert_eq!(read_back(text.clone(), false), (true, None));
        assert_eq!(
            read_back(text.clone(), true),
            (true, Some(String::from_utf8(text).expect("utf-8")))
        );
    }

    #[test]
    fn bytes_that_are_not_utf8_say_so_and_are_still_withheld() {
        // andris's seam carries an Arc<str>, so whether the bytes decode is
        // the fact the round trip turns on; the bytes themselves are not it.
        let bytes = vec![0xff, 0xfe, b'a'];
        assert_eq!(read_back(bytes.clone(), false), (false, None));
        assert_eq!(read_back(bytes, true), (false, None));
    }
}
