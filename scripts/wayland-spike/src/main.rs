//! A spike: does xdg-desktop-portal's screen-cast damage metadata tell a
//! SPICE server the truth about what changed on a Wayland desktop?
//!
//! It opens one session that is both a RemoteDesktop and a ScreenCast session,
//! reads buffers off the PipeWire stream the portal hands back, and reports
//! three numbers -- whether the damage metadata arrived, how much of the
//! screen it claimed, and how many changed tiles it left out.

mod capture;
mod geometry;
mod portal;
mod report;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ashpd::desktop::screencast::{CursorMode, SourceType};
use clap::{Parser, Subcommand, ValueEnum};

use capture::{CaptureRequest, DAMAGE_SLOTS};
use portal::SessionRequest;

#[derive(Parser)]
#[command(
    name = "wayland-spike",
    about = "Measure xdg-desktop-portal screen-cast damage metadata"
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
    }
}

fn run_capture(
    request: SessionRequest,
    frames: usize,
    damage_slots: u32,
    timeout: Duration,
    json: Option<PathBuf>,
) -> Result<ExitCode> {
    // A multi-threaded runtime, because the D-Bus connection has to keep
    // answering while the PipeWire main loop owns this thread.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime the portal client needs")?;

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
    };
    let outcome = capture::capture(
        session
            .pipewire_fd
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
    let encoded = serde_json::to_string_pretty(&report).context("encoding the report as JSON")?;
    println!("{encoded}");
    if let Some(path) = json {
        std::fs::write(&path, format!("{encoded}\n"))
            .with_context(|| format!("writing the report to {}", path.display()))?;
    }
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
