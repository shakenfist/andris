//! The consent side: ask for a session that can be restored, keep the token,
//! and replay it on a later run.
//!
//! The token goes on `RemoteDesktop.SelectDevices`, never on
//! `ScreenCast.SelectSources`. The portal frontend refuses persistence on the
//! `SelectSources` path for a session that is also a remote-desktop session --
//! the string `Remote desktop sessions cannot persist` sits in the frontend
//! binary beside the `SelectSources` state assertion -- while `ashpd` offers
//! `set_persist_mode` on both, so the type system does not stop the mistake.
//! `--wrong-call` makes it deliberately, so the refusal can be quoted rather
//! than asserted.
//!
//! What one run cannot answer is whether a token survives a reboot. That needs
//! the token to still be on disk later, which is why it is stored under the
//! user's state directory and not in a scratch directory a reboot may clear.

use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

use crate::portal::OpenSession;
use crate::report::{Environment, timestamp};

/// Where the token lives when the caller names no path.
///
/// `$XDG_STATE_HOME`, falling back to `$HOME/.local/state`, because the
/// restore question has a half that can only be answered after a reboot and a
/// scratch directory may not survive one.
pub fn default_token_path() -> Result<PathBuf> {
    token_path_from(
        std::env::var_os("XDG_STATE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

fn token_path_from(state_home: Option<&OsStr>, home: Option<&OsStr>) -> Result<PathBuf> {
    let base = match state_home {
        Some(state) if !state.is_empty() => PathBuf::from(state),
        _ => {
            let home = home.filter(|home| !home.is_empty()).context(
                "neither XDG_STATE_HOME nor HOME is set, so there is nowhere to keep the restore \
                 token that outlives a reboot: pass --token-path",
            )?;
            PathBuf::from(home).join(".local/state")
        }
    };
    Ok(base.join("wayland-spike/restore-token"))
}

/// Read the stored token, if there is one.
///
/// A token restores a session that captures the screen and injects input
/// without a dialog, so a file readable by group or others is refused.
pub fn load(path: &Path) -> Result<Option<String>> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.permissions().mode() & 0o077 != 0 => anyhow::bail!(
            "the restore token at {} is accessible to other users (mode {:o}): chmod 600 it",
            path.display(),
            meta.permissions().mode() & 0o777
        ),
        _ => {}
    }
    match std::fs::read_to_string(path) {
        Ok(token) => {
            let token = token.trim().to_string();
            Ok(if token.is_empty() { None } else { Some(token) })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            Err(error).with_context(|| format!("reading the restore token at {}", path.display()))
        }
    }
}

/// Write the token the portal just handed back, replacing any older one.
///
/// A token is nominally single use: the portal returns a fresh one with each
/// restored session, and replaying a spent token is a dialog rather than a
/// restore. So the new one always overwrites.
pub fn store(path: &Path, token: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("opening the restore token at {}", path.display()))?;
    // An existing file keeps its old mode through `mode()`, so set it explicitly.
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("restricting {}", path.display()))?;
    file.write_all(format!("{token}\n").as_bytes())
        .with_context(|| format!("writing the restore token to {}", path.display()))?;
    Ok(())
}

#[derive(Serialize)]
pub struct PersistReport {
    pub spike: &'static str,
    pub subcommand: &'static str,
    pub recorded_at: String,
    pub environment: Environment,
    pub request: RequestFacts,
    pub session: SessionFacts,
    pub token: TokenFacts,
    pub notes: Notes,
}

#[derive(Serialize)]
pub struct RequestFacts {
    pub persist_mode: String,
    /// Which call carried the persistence options.
    pub persist_mode_sent_on: &'static str,
    pub screen_cast_half: bool,
    pub token_replayed: bool,
    pub token_path: String,
}

#[derive(Serialize)]
pub struct SessionFacts {
    pub remote_desktop_version: u32,
    pub screen_cast_version: u32,
    pub selected_devices: String,
    pub streams: usize,
    pub stream_sizes: Vec<Option<(i32, i32)>>,
    /// How long `Start` took. The portal tells a client nothing about whether
    /// a dialog was shown, so this is the only evidence: a restored session
    /// answers in milliseconds.
    pub start_elapsed_ms: u64,
}

#[derive(Serialize)]
pub struct TokenFacts {
    pub returned: bool,
    pub stored_at: Option<String>,
    /// Whether the token that came back differs from the one replayed, which
    /// is what a single-use token looks like when it is honoured.
    pub replaced_the_replayed_token: Option<bool>,
    /// Whether the ScreenCast half came back with the session. Open question:
    /// `SelectDevices` is the only call that may carry a token on a combined
    /// session, so whether one token restores both halves is answered by the
    /// streams arriving on a restored run without a second token.
    pub screen_cast_half_restored: Option<bool>,
}

#[derive(Serialize)]
pub struct Notes {
    pub which_call: &'static str,
    pub single_use: &'static str,
    pub dialog: &'static str,
    pub reboot: &'static str,
}

impl Notes {
    const fn new() -> Self {
        Self {
            which_call: "persist_mode and restore_token go on RemoteDesktop.SelectDevices. The \
                         portal frontend refuses them on ScreenCast.SelectSources for a session \
                         that is also a remote-desktop session, and ashpd offers the options on \
                         both interfaces, so the mistake compiles. Run with --wrong-call to see \
                         the refusal.",
            single_use: "A token is nominally single use: a restored session comes back with a \
                         fresh one, and replaying a spent token asks for consent again. So each \
                         run overwrites the stored token with whatever came back, and a run that \
                         restored but returned no new token is itself a finding.",
            dialog: "Nothing in the portal protocol tells a client whether a consent dialog was \
                     shown. start_elapsed_ms is the proxy: a session that restored silently \
                     answers in milliseconds, and one a human clicked through does not. Whoever \
                     runs this records which they saw.",
            reboot: "This answers the restart half only: the spike process goes away and comes \
                     back. Whether the token survives a reboot is a separate run, after one, \
                     against the token this left on disk -- which is why the token is kept under \
                     the user's state directory rather than in a scratch directory.",
        }
    }
}

/// Build the report from a session opened with a persistence request.
pub fn build(
    session: &OpenSession,
    persist_mode: String,
    persist_mode_sent_on: &'static str,
    replayed: Option<&str>,
    token_path: &Path,
    stored: bool,
) -> PersistReport {
    let returned = session.restore_token.as_deref();
    PersistReport {
        spike: "wayland-spike",
        subcommand: "persist",
        recorded_at: timestamp(),
        environment: Environment::read(),
        request: RequestFacts {
            persist_mode,
            persist_mode_sent_on,
            screen_cast_half: session.pipewire_fd.is_some(),
            token_replayed: replayed.is_some(),
            token_path: token_path.display().to_string(),
        },
        session: SessionFacts {
            remote_desktop_version: session.remote_desktop_version,
            screen_cast_version: session.screen_cast_version,
            selected_devices: format!("{:?}", session.devices),
            streams: session.streams.len(),
            stream_sizes: session.streams.iter().map(|stream| stream.size).collect(),
            start_elapsed_ms: u64::try_from(session.start_elapsed.as_millis()).unwrap_or(u64::MAX),
        },
        token: TokenFacts {
            returned: returned.is_some(),
            stored_at: stored.then(|| token_path.display().to_string()),
            replaced_the_replayed_token: match (replayed, returned) {
                (Some(old), Some(new)) => Some(old != new),
                _ => None,
            },
            screen_cast_half_restored: replayed.map(|_| !session.streams.is_empty()),
        },
        notes: Notes::new(),
    }
}

/// Write the human summary.
pub fn summarise(report: &PersistReport, out: &mut impl Write) -> Result<()> {
    writeln!(out, "wayland-spike persist, {}", report.recorded_at)?;
    writeln!(
        out,
        "  requested     persist_mode {} on {}",
        report.request.persist_mode, report.request.persist_mode_sent_on
    )?;
    writeln!(
        out,
        "  token         {} on this run, {}",
        if report.request.token_replayed {
            "replayed"
        } else {
            "none to replay"
        },
        report.request.token_path
    )?;
    writeln!(
        out,
        "  session       started in {} ms, {} stream(s), devices {}",
        report.session.start_elapsed_ms, report.session.streams, report.session.selected_devices
    )?;
    writeln!(
        out,
        "  returned      {}{}",
        if report.token.returned {
            "a token"
        } else {
            "NO token, so this session cannot be restored"
        },
        match report.token.stored_at.as_deref() {
            Some(path) => format!(", stored at {path}"),
            None => String::new(),
        }
    )?;
    if let Some(replaced) = report.token.replaced_the_replayed_token {
        writeln!(
            out,
            "                the returned token {} the one replayed",
            if replaced {
                "differs from"
            } else {
                "IS THE SAME AS"
            }
        )?;
    }
    if let Some(restored) = report.token.screen_cast_half_restored {
        writeln!(
            out,
            "  screen cast   {} on the restored session, from the SelectDevices token alone",
            if restored {
                "came back"
            } else {
                "did NOT come back"
            }
        )?;
    }
    writeln!(
        out,
        "  Whether a consent dialog appeared is not in the protocol: record what you saw beside \
         the {} ms above.",
        report.session.start_elapsed_ms
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_round_trips_through_the_file_it_is_kept_in() {
        let directory = std::env::temp_dir().join(format!(
            "wayland-spike-token-{}-{}",
            std::process::id(),
            line!()
        ));
        let path = directory.join("nested/restore-token");
        assert!(
            load(&path)
                .expect("a missing token is not an error")
                .is_none()
        );

        store(&path, "a-token").expect("storing a token");
        assert_eq!(
            load(&path).expect("reading it back").as_deref(),
            Some("a-token")
        );

        // A token is single use, so the next run's token replaces it.
        store(&path, "another-token").expect("replacing the token");
        assert_eq!(
            load(&path).expect("reading the replacement").as_deref(),
            Some("another-token")
        );

        let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        assert!(load(&path).is_err(), "a world-readable token is refused");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");

        std::fs::write(&path, "   \n").expect("writing whitespace");
        assert!(load(&path).expect("reading whitespace").is_none());

        std::fs::remove_dir_all(&directory).expect("removing the directory");
    }

    #[test]
    fn the_default_path_is_under_the_state_directory() {
        let state = |state: Option<&str>, home: Option<&str>| {
            token_path_from(state.map(OsStr::new), home.map(OsStr::new))
        };
        assert_eq!(
            state(Some("/state"), Some("/home/someone")).expect("a path"),
            PathBuf::from("/state/wayland-spike/restore-token")
        );
        assert_eq!(
            state(None, Some("/home/someone")).expect("a path"),
            PathBuf::from("/home/someone/.local/state/wayland-spike/restore-token")
        );
        assert_eq!(
            state(Some(""), Some("/home/someone")).expect("a path"),
            PathBuf::from("/home/someone/.local/state/wayland-spike/restore-token")
        );
        assert!(state(None, None).is_err());
        assert!(state(Some(""), Some("")).is_err());
    }
}
