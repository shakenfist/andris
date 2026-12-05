//! Andris, a SPICE server that exports an existing X11 desktop.
//!
//! The binary is a thin wrapper around this library, so that tests can
//! drive the server in-process.
//!
//! - [`config`] holds the command line and its validation;
//! - [`install`] holds `andris install-unit`, which installs the systemd
//!   user unit;
//! - [`platform`] holds the seams between the server and the desktop,
//!   and their implementations;
//! - [`server`] holds the SPICE server.
//!
//! Unsafe code is denied crate-wide. There are three exceptions, which
//! alone allow it and justify each block: the X11 backend's MIT-SHM
//! capture, `platform::x11::shm`, which maps memory the X server
//! writes; the qemu backend's screen mapping, `platform::qemu::shm`,
//! which maps memory qemu writes and which only `--features qemu`
//! compiles at all; and the bindings to libpulse,
//! `platform::pulse::ffi`, which andris loads at run time rather than
//! links.

#![deny(unsafe_code)]

pub mod config;
pub mod install;
pub mod platform;
pub mod server;
#[cfg(test)]
mod test_logs;
#[cfg(test)]
mod test_wire;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tracing::{error, info, warn};

use config::{AudioConfig, ClipboardConfig, Config, PlatformConfig};
use platform::pulse::{self, PulseSource};
use platform::synthetic::{SyntheticPlatform, ToneSource};
use platform::x11::{X11Options, X11Platform};
use platform::{AudioSource, GoneSignal, Platform};
use server::{DisplayOptions, HandshakeTimeouts, STOP_GRACE, Server, ServerHandle, ServerOptions};

/// How long andris waits for connections to close once the desktop has
/// gone. There is no desktop left to take released keys, so this only
/// lets each client see its connection close.
pub const GONE_GRACE: Duration = Duration::from_secs(1);

/// Andris's name and version, as `--version` prints them.
pub fn banner() -> String {
    format!("andris {}", env!("CARGO_PKG_VERSION"))
}

/// Run andris with a validated configuration: build the platform the
/// configuration names, start the listeners, and serve until SIGINT or
/// SIGTERM, or until the desktop goes. Fails, naming why, if the desktop
/// went.
///
/// Sound is resolved before the desktop is opened, so that a missing
/// libpulse is reported even when opening the desktop then fails.
pub fn run(config: Config) -> Result<()> {
    let audio = audio_source(&config.audio);
    let platform = open_platform(&config.platform, config.clipboard, audio)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the async runtime")?;
    runtime.block_on(serve(config, platform))
}

/// Open the desktop `desktop` names, with `audio` as its sound and
/// `clipboard` deciding what of its clipboard clients may share: the
/// platform [`run`] serves. Apart from [`run`] so that
/// `--no-clipboard` can be tested on the path that applies it.
fn open_platform(
    desktop: &PlatformConfig,
    clipboard: ClipboardConfig,
    audio: Option<Arc<dyn AudioSource>>,
) -> Result<Platform> {
    let mut platform = match desktop {
        PlatformConfig::Synthetic { size } => {
            info!("exporting a synthetic {size} desktop");
            SyntheticPlatform::new(*size)?.platform()
        }
        PlatformConfig::X11 { display: name } => {
            info!("exporting X display {name}");
            let options = X11Options {
                clipboard: clipboard.is_on(),
                clipboard_secrets: clipboard.secrets(),
                ..X11Options::default()
            };
            X11Platform::connect_with(name, options)?.platform()
        }
        #[cfg(feature = "qemu")]
        PlatformConfig::Qemu { qmp } => {
            info!("exporting the guest of the qemu at {}", qmp.display());
            platform::qemu::QemuPlatform::connect(qmp)?.platform()
        }
    };
    // The one place sound is decided: whatever the platform was built
    // with is replaced, so --no-audio and a missing libpulse apply to
    // every backend alike.
    platform.audio = audio;
    if !clipboard.is_on() {
        // The X11 backend has not started its clipboard at all, so it
        // offers none already. The others read nothing from a desktop's
        // clipboard, so withholding theirs from the server is enough.
        info!("the clipboard is off");
        platform.clipboard = None;
    }
    Ok(platform)
}

/// The sound source `audio` names, saying which in the log. Nothing is
/// captured yet: capture starts when a client listens.
///
/// PulseAudio capture needs libpulse, which is loaded here. If it cannot
/// be, andris logs why, with the package to install, and serves without
/// sound, as with `--no-audio`: no source, so no playback channel.
fn audio_source(audio: &AudioConfig) -> Option<Arc<dyn AudioSource>> {
    audio_source_from(audio, pulse::LIBRARY)
}

/// [`audio_source`], loading libpulse from the library `file`, which
/// tests name to see it missing.
fn audio_source_from(audio: &AudioConfig, file: &str) -> Option<Arc<dyn AudioSource>> {
    match audio {
        AudioConfig::Off => {
            info!("sound is off");
            None
        }
        AudioConfig::Pulse { source } => {
            if let Err(err) = pulse::load_from(file) {
                warn!(
                    "cannot load libpulse, so andris serves without sound; install libpulse0 \
                     (Debian, Ubuntu) or pulseaudio-libs (Fedora, RHEL) for sound: {err}"
                );
                return None;
            }
            info!("sound comes from PulseAudio source {source}, captured while a client listens");
            Some(Arc::new(PulseSource::new(source.as_str())))
        }
        AudioConfig::Tone => {
            info!("sound is a synthetic tone");
            Some(Arc::new(ToneSource::default()))
        }
    }
}

/// The server's options, as `config` asks for them.
///
/// Apart from [`serve`] so that it can be tested. Every field here
/// carries a value the operator set, and one left behind -- a `None`
/// where a configured value belongs -- still compiles and still passes
/// every test the option itself has, because those stop at [`Config`]
/// and never look at what the server was handed. Every value in
/// [`Config`] must therefore arrive here, and the test below is what
/// says so.
fn server_options(config: Config) -> ServerOptions {
    ServerOptions {
        listen: config.listen,
        tls: config.tls,
        ticket: config.ticket,
        display: DisplayOptions {
            frame_interval: config.frame_interval,
            jpeg_quality: config.jpeg_quality,
            ..DisplayOptions::default()
        },
        timeouts: HandshakeTimeouts::default(),
        max_clients: config.max_clients,
        client_timeout: config.client_timeout,
    }
}

/// Serve `platform` as `config` says, as [`run`] describes.
async fn serve(config: Config, platform: Platform) -> Result<()> {
    let size = platform.geometry.size()?;
    info!("the desktop is {size}");
    let options = server_options(config);
    let gone = platform.gone.clone();
    // Listen before the listeners are ready, so that a signal sent once
    // andris has said it is listening is never met by the default action,
    // which would end the process without releasing held input.
    let signals = Signals::listen()?;
    let handle = Server::bind(options, platform).await?.spawn()?;
    serve_until(handle, signals.next(), gone).await
}

/// SIGINT and SIGTERM, each listened for from [`Signals::listen`] on.
struct Signals {
    interrupt: Signal,
    terminate: Signal,
}

impl Signals {
    fn listen() -> Result<Self> {
        Ok(Self {
            interrupt: signal(SignalKind::interrupt()).context("listening for SIGINT")?,
            terminate: signal(SignalKind::terminate()).context("listening for SIGTERM")?,
        })
    }

    /// Wait for either signal, and name the one that came.
    async fn next(mut self) -> &'static str {
        tokio::select! {
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.terminate.recv() => "SIGTERM",
        }
    }
}

/// Run until `signal` returns or `gone` is set, then stop `handle`.
///
/// When `signal` returns, with the name of the signal that came, this logs
/// that and stops the server, waiting up to [`STOP_GRACE`] for the input
/// that connected clients held to be released, and returns `Ok`.
///
/// When the desktop goes, it logs that and stops the server, waiting only
/// [`GONE_GRACE`]: nothing held can be released into a desktop that has
/// gone, but each client still sees its connection close. It then fails,
/// naming why, so that the process exits with an error.
///
/// `andris` passes the signals it listens for as `signal`. Tests pass a
/// future of their own, so that no real signal is sent inside the test
/// process.
pub async fn serve_until(
    mut handle: ServerHandle,
    signal: impl Future<Output = &'static str>,
    mut gone: GoneSignal,
) -> Result<()> {
    let why = tokio::select! {
        name = signal => {
            info!("{name}: shutting down");
            if !handle.stop(STOP_GRACE).await {
                warn!(
                    "connections were still closing after {}s; keys or buttons held on the \
                     desktop may not have been released",
                    STOP_GRACE.as_secs()
                );
            }
            return Ok(());
        }
        why = gone.wait() => why,
    };
    // Not why: the error returned below says it, and main prints that.
    error!("the desktop has gone, so andris is stopping");
    if !handle.stop(GONE_GRACE).await {
        warn!(
            "connections were still closing after {}s; stopping anyway",
            GONE_GRACE.as_secs()
        );
    }
    bail!("the desktop has gone: {why}")
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::SocketAddr;
    use std::num::NonZeroUsize;

    use tempfile::NamedTempFile;

    use super::*;
    use crate::config::Ticket;
    use crate::platform::Size;
    use crate::server::TlsOptions;
    use crate::server::updates::JpegQuality;
    use crate::test_logs::Logs;

    /// A PEM file holding `contents`, as `--tls-cert` and `--tls-key`
    /// name.
    fn pem_file(contents: &str) -> NamedTempFile {
        let mut file = NamedTempFile::new().unwrap();
        file.write_all(contents.as_bytes()).unwrap();
        file
    }

    /// `--no-clipboard` withholds the clipboard on the path [`run`] takes,
    /// so a client is offered none. The synthetic platform has one to
    /// withhold, which is what makes it the one to check this on; the
    /// X11 backend's own handling is tested where it is.
    #[test]
    fn no_clipboard_withholds_the_platforms_clipboard() {
        let desktop = PlatformConfig::Synthetic {
            size: Size {
                width: 64,
                height: 48,
            },
        };
        let shared = open_platform(&desktop, ClipboardConfig::On { secrets: false }, None).unwrap();
        assert!(shared.clipboard.is_some(), "the clipboard is on by default");
        let withheld = open_platform(&desktop, ClipboardConfig::Off, None).unwrap();
        assert!(
            withheld.clipboard.is_none(),
            "--no-clipboard left the clipboard shared"
        );
    }

    /// Every value the operator configured reaches the server, each
    /// field of [`Config`] the server reads among them. This is a guard
    /// rather than a check of any one option: the mapping is
    /// assignments that nothing else reads, so a field dropped there is
    /// invisible to the options' own tests.
    #[test]
    fn the_server_is_given_what_was_configured() {
        // Through PEM files, as an operator's TLS arrives, so that the
        // options carry a configuration the server could serve.
        let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let cert = pem_file(&generated.cert.pem());
        let key = pem_file(&generated.signing_key.serialize_pem());
        let tls_listen: SocketAddr = "127.0.0.1:5906".parse().unwrap();
        let config = Config {
            listen: "127.0.0.1:5905".parse().unwrap(),
            tls: Some(TlsOptions {
                listen: tls_listen,
                config: crate::server::tls::load_server_config(cert.path(), key.path()).unwrap(),
            }),
            ticket: Ticket::new("a-long-enough-ticket").unwrap(),
            platform: PlatformConfig::Synthetic {
                size: Size {
                    width: 64,
                    height: 48,
                },
            },
            frame_interval: Duration::from_millis(40),
            jpeg_quality: JpegQuality::new(70),
            max_clients: NonZeroUsize::new(2).unwrap(),
            client_timeout: Some(Duration::from_secs(45)),
            audio: AudioConfig::Off,
            clipboard: ClipboardConfig::Off,
        };

        let options = server_options(config);

        assert_eq!(options.listen, "127.0.0.1:5905".parse().unwrap());
        assert_eq!(
            options.tls.map(|tls| tls.listen),
            Some(tls_listen),
            "the TLS listener did not reach the server"
        );
        assert_eq!(
            options.ticket.as_bytes(),
            b"a-long-enough-ticket",
            "the ticket clients must present did not reach the server"
        );
        assert_eq!(options.max_clients.get(), 2);
        assert_eq!(options.client_timeout, Some(Duration::from_secs(45)));
        assert_eq!(options.display.frame_interval, Duration::from_millis(40));
        assert_eq!(options.display.jpeg_quality, JpegQuality::new(70));
    }

    #[test]
    fn the_audio_configuration_picks_the_source() {
        assert!(audio_source(&AudioConfig::Off).is_none());
        // Neither starts capturing until opened, so neither needs a sound
        // server or a runtime here. PulseAudio capture does need libpulse,
        // which the development image installs.
        assert!(audio_source(&AudioConfig::Tone).is_some());
        assert!(
            audio_source(&AudioConfig::Pulse {
                source: "@DEFAULT_MONITOR@".into()
            })
            .is_some()
        );
    }

    #[test]
    fn without_libpulse_there_is_no_sound_and_a_warning_says_why() {
        let captured = Logs::default();
        let guard = captured.capture(tracing::Level::WARN);
        let source = audio_source_from(
            &AudioConfig::Pulse {
                source: "@DEFAULT_MONITOR@".into(),
            },
            "libandris-no-such-libpulse.so.0",
        );
        drop(guard);
        assert!(source.is_none(), "a PulseAudio source without libpulse");
        let logs = captured.text();
        let lines: Vec<&str> = logs.lines().collect();
        assert_eq!(lines.len(), 1, "{logs}");
        let line = lines[0];
        assert!(line.contains("WARN"), "{line}");
        for expected in [
            "cannot load libpulse",
            "libandris-no-such-libpulse.so.0",
            "serves without sound",
            "libpulse0 (Debian, Ubuntu)",
            "pulseaudio-libs (Fedora, RHEL)",
        ] {
            assert!(line.contains(expected), "{expected:?} missing from {line}");
        }
    }

    #[test]
    fn banner_has_name_and_version() {
        let banner = banner();
        let version = banner.strip_prefix("andris ").unwrap();
        assert!(!version.is_empty(), "no version in banner: {banner:?}");
        assert!(
            !version.chars().any(char::is_whitespace),
            "version contains whitespace: {version:?}"
        );
    }
}
