//! A spike: can a SPICE server serve a Wayland desktop through
//! xdg-desktop-portal, and does the screen-cast damage metadata tell it the
//! truth about what changed?
//!
//! `capture` opens one session that is both a RemoteDesktop and a ScreenCast
//! session, reads buffers off the PipeWire stream the portal hands back, and
//! reports three numbers -- whether the damage metadata arrived, how much of
//! the screen it claimed, and how many changed tiles it left out. The other
//! four subcommands ask the rest of the questions a backend would have to
//! answer: `input`, `clipboard`, `cursor` and `persist`.

mod capture;
mod clipboard;
mod cursor;
mod geometry;
mod input;
mod persist;
mod portal;
mod report;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, SourceType};
use clap::{Parser, Subcommand, ValueEnum};

use capture::{CaptureRequest, DAMAGE_SLOTS};
use clipboard::ClipboardRequest;
use input::{DEFAULT_KEY, InputRequest, LockKey};
use portal::SessionRequest;

#[derive(Parser)]
#[command(
    name = "wayland-spike",
    about = "Ask an xdg-desktop-portal session what a SPICE server would need of it"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Capture frames and report damage arrival, coarseness and soundness.
    Capture {
        /// How many buffers carrying pixels to measure.
        #[arg(long, default_value_t = 60)]
        frames: usize,
        /// Which kind of source to ask the portal to share.
        #[arg(long, value_enum, default_value_t = Source::Monitor)]
        source: Source,
        /// Where the cursor goes. Hidden keeps it out of the pixels, so
        /// cursor movement cannot be counted as a changed tile.
        #[arg(long, value_enum, default_value_t = Cursor::Hidden)]
        cursor: Cursor,
        /// How many damage rectangles to negotiate room for.
        #[arg(long, default_value_t = DAMAGE_SLOTS)]
        damage_slots: u32,
        /// How long to wait for the frames before giving up.
        #[arg(long, default_value_t = 30)]
        timeout_seconds: u64,
        /// Write the JSON report here as well as to stdout.
        #[arg(long)]
        json: Option<PathBuf>,
    },
    /// Inject input through libei, and read the lock-key state back.
    Input {
        /// The evdev key code to press and release. The default does nothing
        /// on its own.
        #[arg(long, default_value_t = DEFAULT_KEY)]
        key: u32,
        /// A relative pointer motion, which is sent and then undone.
        #[arg(long, default_value_t = 1.0, allow_negative_numbers = true)]
        dx: f32,
        #[arg(long, default_value_t = 0.0, allow_negative_numbers = true)]
        dy: f32,
        /// Press a lock key, read the modifier state back, and press it again
        /// to leave the desktop as it was found.
        #[arg(long, value_enum)]
        toggle: Option<LockKey>,
        /// Also put a ScreenCast half on the session, which a backend would
        /// have, to see whether input behaves differently on a combined one.
        #[arg(long)]
        with_screen_cast: bool,
        /// How long to keep reading events after each action.
        #[arg(long, default_value_t = 2)]
        settle_seconds: u64,
        /// How long the whole exchange may take.
        #[arg(long, default_value_t = 30)]
        timeout_seconds: u64,
        /// Write the keymap the server sent here, for inspection.
        #[arg(long)]
        keymap_out: Option<PathBuf>,
        /// Write the JSON report here as well as to stdout.
        #[arg(long)]
        json: Option<PathBuf>,
    },
    /// Put UTF-8 text on the clipboard and read text back off it.
    Clipboard {
        /// The text to offer.
        #[arg(long, default_value = "wayland-spike clipboard round trip")]
        text: String,
        /// How long to wait for the portal to ask for the text it was offered.
        #[arg(long, default_value_t = 10)]
        transfer_seconds: u64,
        /// How long to wait for something else on the desktop to take the
        /// clipboard. Zero skips the inward half.
        #[arg(long, default_value_t = 20)]
        inbound_seconds: u64,
        /// Also put a ScreenCast half on the session, which a backend would
        /// have.
        #[arg(long)]
        with_screen_cast: bool,
        /// Write the JSON report here as well as to stdout.
        #[arg(long)]
        json: Option<PathBuf>,
    },
    /// Ask for cursor metadata and report whether a bitmap and hot spot come.
    Cursor {
        /// How many cursor images to wait for.
        #[arg(long, default_value_t = 3)]
        frames: usize,
        #[arg(long, value_enum, default_value_t = Source::Monitor)]
        source: Source,
        /// How long to wait before giving up.
        #[arg(long, default_value_t = 30)]
        timeout_seconds: u64,
        /// Write the JSON report here as well as to stdout.
        #[arg(long)]
        json: Option<PathBuf>,
    },
    /// Ask for a restorable session, keep the token, and replay it.
    Persist {
        /// Where the token is kept. The default is under the user's state
        /// directory so that it outlives a reboot.
        #[arg(long)]
        token_path: Option<PathBuf>,
        /// Do not replay a stored token, only ask for a new one.
        #[arg(long)]
        no_replay: bool,
        /// Ask for persistence on `ScreenCast.SelectSources` instead, which
        /// the portal frontend refuses for a remote-desktop session. Here to
        /// provoke that refusal and quote it.
        #[arg(long)]
        wrong_call: bool,
        /// Leave the ScreenCast half off, making this a RemoteDesktop-only
        /// session rather than the combined one the question is about.
        #[arg(long)]
        no_screen_cast: bool,
        #[arg(long, value_enum, default_value_t = Source::Monitor)]
        source: Source,
        /// Write the JSON report here as well as to stdout.
        #[arg(long)]
        json: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Source {
    Monitor,
    Window,
    Virtual,
}

impl Source {
    fn source_type(self) -> SourceType {
        match self {
            Self::Monitor => SourceType::MONITOR,
            Self::Window => SourceType::WINDOW,
            Self::Virtual => SourceType::VIRTUAL,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Cursor {
    Hidden,
    Embedded,
    Metadata,
}

impl Cursor {
    fn cursor_mode(self) -> CursorMode {
        match self {
            Self::Hidden => CursorMode::HIDDEN,
            Self::Embedded => CursorMode::EMBEDDED,
            Self::Metadata => CursorMode::METADATA,
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(error) => {
            let mut stderr = std::io::stderr().lock();
            let _ = writeln!(stderr, "wayland-spike: {error}");
            for cause in error.chain().skip(1) {
                let _ = writeln!(stderr, "  because: {cause}");
            }
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Command::Capture {
            frames,
            source,
            cursor,
            damage_slots,
            timeout_seconds,
            json,
        } => {
            let request = SessionRequest {
                sources: source.source_type(),
                cursor_mode: cursor.cursor_mode(),
                ..SessionRequest::default()
            };
            run_capture(
                request,
                frames,
                damage_slots,
                Duration::from_secs(timeout_seconds),
                json,
            )
        }
        Command::Input {
            key,
            dx,
            dy,
            toggle,
            with_screen_cast,
            settle_seconds,
            timeout_seconds,
            keymap_out,
            json,
        } => {
            let session = SessionRequest {
                screen_cast: with_screen_cast,
                ..SessionRequest::default()
            };
            let input = InputRequest {
                key,
                dx,
                dy,
                toggle,
                settle: Duration::from_secs(settle_seconds),
                timeout: Duration::from_secs(timeout_seconds),
                keymap_out,
            };
            run_input(session, input, json)
        }
        Command::Clipboard {
            text,
            transfer_seconds,
            inbound_seconds,
            with_screen_cast,
            json,
        } => {
            let session = SessionRequest {
                screen_cast: with_screen_cast,
                request_clipboard: true,
                ..SessionRequest::default()
            };
            let clipboard = ClipboardRequest {
                text,
                transfer_timeout: Duration::from_secs(transfer_seconds),
                inbound_timeout: Duration::from_secs(inbound_seconds),
            };
            run_clipboard(session, clipboard, json)
        }
        Command::Cursor {
            frames,
            source,
            timeout_seconds,
            json,
        } => {
            let request = SessionRequest {
                sources: source.source_type(),
                // The one subcommand that asks for the cursor on purpose.
                cursor_mode: CursorMode::METADATA,
                ..SessionRequest::default()
            };
            run_cursor(request, frames, Duration::from_secs(timeout_seconds), json)
        }
        Command::Persist {
            token_path,
            no_replay,
            wrong_call,
            no_screen_cast,
            source,
            json,
        } => run_persist(
            source,
            token_path,
            no_replay,
            wrong_call,
            !no_screen_cast,
            json,
        ),
    }
}

/// A runtime for the portal client. Multi-threaded because the D-Bus
/// connection has to keep answering while another thread owns the work.
fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime the portal client needs")
}

/// Write the report to stdout, and to `json` if one was named.
fn emit<T: serde::Serialize>(report: &T, json: Option<PathBuf>) -> Result<()> {
    let encoded = serde_json::to_string_pretty(report).context("encoding the report as JSON")?;
    println!("{encoded}");
    if let Some(path) = json {
        std::fs::write(&path, format!("{encoded}\n"))
            .with_context(|| format!("writing the report to {}", path.display()))?;
    }
    Ok(())
}

fn run_input(
    session_request: SessionRequest,
    input_request: InputRequest,
    json: Option<PathBuf>,
) -> Result<ExitCode> {
    let runtime = runtime()?;
    runtime.block_on(async move {
        let session = portal::open(&session_request).await?;
        let outcome = input::probe(&session, &input_request).await;
        let _ = session.close().await;
        let report = outcome?;
        emit(&report, json)?;
        input::summarise(&report, &mut std::io::stderr().lock()).context("writing the summary")?;
        // The injection going nowhere is the finding, not an error, so the
        // exit code distinguishes it without hiding the report.
        if !report.injection.key_injected && !report.injection.pointer_injected {
            return Ok(ExitCode::from(3));
        }
        Ok(ExitCode::SUCCESS)
    })
}

fn run_clipboard(
    session_request: SessionRequest,
    clipboard_request: ClipboardRequest,
    json: Option<PathBuf>,
) -> Result<ExitCode> {
    let runtime = runtime()?;
    runtime.block_on(async move {
        let session = portal::open(&session_request).await?;
        let outcome = clipboard::probe(&session, &clipboard_request).await;
        let _ = session.close().await;
        let report = outcome?;
        emit(&report, json)?;
        clipboard::summarise(&report, &mut std::io::stderr().lock())
            .context("writing the summary")?;
        if !report.portal.clipboard_enabled {
            return Ok(ExitCode::from(3));
        }
        Ok(ExitCode::SUCCESS)
    })
}

fn run_cursor(
    request: SessionRequest,
    frames: usize,
    timeout: Duration,
    json: Option<PathBuf>,
) -> Result<ExitCode> {
    let runtime = runtime()?;
    let session = runtime.block_on(portal::open(&request))?;
    let stream = *session
        .streams
        .first()
        .context("the portal returned no stream to read")?;
    let capture_request = CaptureRequest {
        node_id: stream.node_id,
        frames,
        damage_slots: DAMAGE_SLOTS,
        timeout,
        cursor_meta: true,
    };
    let fd = session
        .pipewire_fd
        .as_ref()
        .context("the session has no ScreenCast half, so there is no cursor to read")?
        .try_clone()
        .context("duplicating the PipeWire socket the portal opened")?;

    let outcome = match capture::capture(fd, capture_request) {
        Ok(outcome) => outcome,
        Err(error) => {
            let _ = runtime.block_on(session.close());
            return Err(error);
        }
    };

    let report = cursor::build(
        &session,
        capture_request,
        format!("{:?}", request.sources),
        format!("{:?}", request.cursor_mode),
        &outcome,
    );
    emit(&report, json)?;
    cursor::summarise(&report, &mut std::io::stderr().lock()).context("writing the summary")?;
    runtime
        .block_on(session.close())
        .context("closing the portal session")?;

    if let Some(error) = &outcome.stream_error {
        bail!("the PipeWire stream failed: {error}");
    }
    if report.arrival.cursor_bitmaps == 0 {
        return Ok(ExitCode::from(3));
    }
    Ok(ExitCode::SUCCESS)
}

fn run_persist(
    source: Source,
    token_path: Option<PathBuf>,
    no_replay: bool,
    wrong_call: bool,
    screen_cast: bool,
    json: Option<PathBuf>,
) -> Result<ExitCode> {
    let token_path = match token_path {
        Some(path) => path,
        None => persist::default_token_path()?,
    };
    let replayed = if no_replay {
        None
    } else {
        persist::load(&token_path)?
    };

    // ExplicitlyRevoked: the session stays restorable until the user takes the
    // permission away, which is the mode a server that reconnects wants.
    let persist_mode = PersistMode::ExplicitlyRevoked;
    let request = SessionRequest {
        sources: source.source_type(),
        screen_cast,
        restore_token: replayed.clone(),
        // On SelectDevices unless the caller asked for the refusal.
        persist_mode: if wrong_call {
            PersistMode::DoNot
        } else {
            persist_mode
        },
        screen_cast_persist_mode: wrong_call.then_some(persist_mode),
        ..SessionRequest::default()
    };
    let sent_on = if wrong_call {
        "ScreenCast.SelectSources"
    } else {
        "RemoteDesktop.SelectDevices"
    };

    let runtime = runtime()?;
    let session = runtime.block_on(portal::open(&request))?;

    let stored = match session.restore_token.as_deref() {
        Some(token) => {
            persist::store(&token_path, token)?;
            eprintln!(
                "wayland-spike: restore token stored at {}",
                token_path.display()
            );
            true
        }
        None => false,
    };
    let report = persist::build(
        &session,
        format!("{persist_mode:?}"),
        sent_on,
        replayed.as_deref(),
        &token_path,
        stored,
    );
    emit(&report, json)?;
    persist::summarise(&report, &mut std::io::stderr().lock()).context("writing the summary")?;
    runtime
        .block_on(session.close())
        .context("closing the portal session")?;

    if !report.token.returned {
        return Ok(ExitCode::from(3));
    }
    Ok(ExitCode::SUCCESS)
}

fn run_capture(
    request: SessionRequest,
    frames: usize,
    damage_slots: u32,
    timeout: Duration,
    json: Option<PathBuf>,
) -> Result<ExitCode> {
    let runtime = runtime()?;
    let session = runtime.block_on(portal::open(&request))?;
    let stream = *session
        .streams
        .first()
        .context("the portal returned no stream to read")?;

    let capture_request = CaptureRequest {
        node_id: stream.node_id,
        frames,
        damage_slots,
        timeout,
        // The damage measurement does not ask for the cursor; `cursor` does.
        cursor_meta: false,
    };
    let outcome = capture::capture(
        session
            .pipewire_fd
            .as_ref()
            .context("the session has no ScreenCast half, so there are no pixels to read")?
            .try_clone()
            .context("duplicating the PipeWire socket the portal opened")?,
        capture_request,
    );

    // Close the session whatever happened, then deal with the failure.
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            let _ = runtime.block_on(session.close());
            return Err(error);
        }
    };

    let report = report::build(
        &session,
        capture_request,
        format!("{:?}", request.sources),
        format!("{:?}", request.cursor_mode),
        &outcome,
    );
    emit(&report, json)?;
    report::summarise(&report, &mut std::io::stderr().lock()).context("writing the summary")?;

    runtime
        .block_on(session.close())
        .context("closing the portal session")?;

    if let Some(error) = &outcome.stream_error {
        bail!("the PipeWire stream failed: {error}");
    }
    // The report is already out, so an incomplete run is an exit code rather
    // than an error: the numbers it did measure are still worth having. 3
    // rather than 2, which clap uses for a usage error.
    if (outcome.tally.buffers_measured as usize) < frames {
        return Ok(ExitCode::from(3));
    }
    Ok(ExitCode::SUCCESS)
}
