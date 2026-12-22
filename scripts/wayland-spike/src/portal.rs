//! The xdg-desktop-portal side: one session that is both a RemoteDesktop
//! session and a ScreenCast session.
//!
//! `SelectDevices` goes to `org.freedesktop.portal.RemoteDesktop` and
//! `SelectSources` to `org.freedesktop.portal.ScreenCast`, but both are called
//! on the *same* session handle. The frontend refuses `persist_mode` on
//! `SelectSources` for a session that has had `SelectDevices` called on it, so
//! persistence is asked for on the RemoteDesktop half alone.

use std::os::fd::OwnedFd;

use anyhow::{Context, Result, bail};
use ashpd::desktop::remote_desktop::{
    DeviceType, RemoteDesktop, SelectDevicesOptions, StartOptions,
};
use ashpd::desktop::screencast::{
    CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType, Stream,
};
use ashpd::desktop::{CreateSessionOptions, PersistMode, Session};

/// The bus name, object path and interfaces the spike needs.
pub const PORTAL_DESTINATION: &str = "org.freedesktop.portal.Desktop";
pub const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
pub const REMOTE_DESKTOP_INTERFACE: &str = "org.freedesktop.portal.RemoteDesktop";
pub const SCREEN_CAST_INTERFACE: &str = "org.freedesktop.portal.ScreenCast";

/// Ask the session bus which of `required` the portal actually exports, and
/// fail naming the ones it does not.
///
/// The frontend exports an interface only while a backend serves it, so a host
/// with no compositor session exports neither RemoteDesktop nor ScreenCast
/// while answering introspection perfectly happily. Asking first turns what
/// would otherwise be a property-read error partway through the handshake into
/// one diagnostic that names what is missing.
pub async fn require_interfaces(required: &[&str]) -> Result<Vec<String>> {
    let connection = ashpd::zbus::Connection::session()
        .await
        .context("connecting to the D-Bus session bus")?;
    let introspectable = ashpd::zbus::Proxy::new(
        &connection,
        PORTAL_DESTINATION,
        PORTAL_PATH,
        "org.freedesktop.DBus.Introspectable",
    )
    .await
    .with_context(|| format!("addressing {PORTAL_DESTINATION} at {PORTAL_PATH}"))?;
    let xml: String = introspectable
        .call("Introspect", &())
        .await
        .with_context(|| format!("introspecting {PORTAL_DESTINATION} at {PORTAL_PATH}"))?;

    let exported = interface_names(&xml);
    let missing: Vec<&str> = required
        .iter()
        .copied()
        .filter(|interface| !exported.iter().any(|name| name == interface))
        .collect();
    if !missing.is_empty() {
        bail!(
            "{PORTAL_DESTINATION} at {PORTAL_PATH} does not export: {}.\n\
             It exports: {}.\n\
             The frontend exports a portal interface only while a backend serves it, so this is \
             what a host with no running compositor session looks like: with no GNOME session \
             there is no xdg-desktop-portal-gnome to serve ScreenCast or RemoteDesktop. Start a \
             session the portal can serve and try again.",
            missing.join(", "),
            if exported.is_empty() {
                "nothing".to_string()
            } else {
                exported.join(", ")
            }
        );
    }
    Ok(exported)
}

/// The interface names in an introspection document, in the order they appear.
fn interface_names(xml: &str) -> Vec<String> {
    let mut names = Vec::new();
    for fragment in xml.split("<interface name=\"").skip(1) {
        if let Some((name, _)) = fragment.split_once('"') {
            names.push(name.to_string());
        }
    }
    names
}

/// What to ask the portal for.
#[derive(Clone, Debug)]
pub struct SessionRequest {
    pub sources: SourceType,
    pub cursor_mode: CursorMode,
    pub devices: DeviceType,
    pub multiple: bool,
    pub persist_mode: PersistMode,
    pub restore_token: Option<String>,
}

impl Default for SessionRequest {
    fn default() -> Self {
        Self {
            sources: SourceType::MONITOR,
            // Hidden by default. An embedded cursor puts pixels on the screen
            // that the compositor need not report as damage, which would show
            // up as changed tiles outside the reported damage -- a soundness
            // failure manufactured by the measurement itself.
            cursor_mode: CursorMode::HIDDEN,
            devices: DeviceType::KEYBOARD | DeviceType::POINTER,
            multiple: false,
            persist_mode: PersistMode::DoNot,
            restore_token: None,
        }
    }
}

/// One stream the portal handed back.
#[derive(Clone, Copy, Debug)]
pub struct StreamDescription {
    pub node_id: u32,
    pub size: Option<(i32, i32)>,
    pub position: Option<(i32, i32)>,
    pub source_type: Option<SourceType>,
}

impl StreamDescription {
    fn of(stream: &Stream) -> Self {
        Self {
            node_id: stream.pipe_wire_node_id(),
            size: stream.size(),
            position: stream.position(),
            source_type: stream.source_type(),
        }
    }
}

/// A started combined session, and the PipeWire socket it serves.
///
/// Holding this alive holds the session open; dropping it does not close the
/// session on the portal's side, so [`close`][Self::close] is the tidy exit.
pub struct OpenSession {
    pub streams: Vec<StreamDescription>,
    pub devices: DeviceType,
    pub available_device_types: DeviceType,
    pub restore_token: Option<String>,
    pub remote_desktop_version: u32,
    pub screen_cast_version: u32,
    pub pipewire_fd: OwnedFd,
    session: Session<RemoteDesktop>,
}

impl OpenSession {
    pub async fn close(self) -> Result<()> {
        self.session
            .close()
            .await
            .context("closing the portal session")
    }
}

/// Create a combined RemoteDesktop and ScreenCast session, start it, and open
/// the PipeWire remote it serves.
pub async fn open(request: &SessionRequest) -> Result<OpenSession> {
    require_interfaces(&[REMOTE_DESKTOP_INTERFACE, SCREEN_CAST_INTERFACE]).await?;

    let remote_desktop = RemoteDesktop::new()
        .await
        .with_context(|| format!("opening a proxy for {REMOTE_DESKTOP_INTERFACE}"))?;
    let screen_cast = Screencast::new()
        .await
        .with_context(|| format!("opening a proxy for {SCREEN_CAST_INTERFACE}"))?;
    let available_device_types = remote_desktop
        .available_device_types()
        .await
        .context("reading RemoteDesktop.AvailableDeviceTypes")?;

    let session = remote_desktop
        .create_session(CreateSessionOptions::default())
        .await
        .context("RemoteDesktop.CreateSession")?;

    let mut devices = SelectDevicesOptions::default()
        .set_devices(request.devices)
        .set_persist_mode(request.persist_mode);
    if let Some(token) = request.restore_token.as_deref() {
        devices = devices.set_restore_token(token);
    }
    remote_desktop
        .select_devices(&session, devices)
        .await
        .context("RemoteDesktop.SelectDevices")?
        .response()
        .context("RemoteDesktop.SelectDevices was refused")?;

    // On the same session handle: a combined session, not a second one. No
    // persist_mode here -- the frontend refuses it on this path for a session
    // that is also a remote-desktop session.
    let sources = SelectSourcesOptions::default()
        .set_sources(request.sources)
        .set_cursor_mode(request.cursor_mode)
        .set_multiple(request.multiple);
    screen_cast
        .select_sources(&session, sources)
        .await
        .context("ScreenCast.SelectSources on the remote-desktop session")?
        .response()
        .context("ScreenCast.SelectSources was refused")?;

    let selected = remote_desktop
        .start(&session, None, StartOptions::default())
        .await
        .context("RemoteDesktop.Start")?
        .response()
        .context("RemoteDesktop.Start was refused, or consent was declined")?;

    let streams: Vec<StreamDescription> = selected
        .streams()
        .iter()
        .map(StreamDescription::of)
        .collect();
    if streams.is_empty() {
        bail!(
            "RemoteDesktop.Start returned no screen-cast streams. SelectSources was called on the \
             same session, so either the compositor shared input devices only, or it has no \
             source of the requested type to share."
        );
    }

    let pipewire_fd = screen_cast
        .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
        .await
        .context("ScreenCast.OpenPipeWireRemote")?;

    Ok(OpenSession {
        streams,
        devices: selected.devices(),
        available_device_types,
        restore_token: selected.restore_token().map(ToOwned::to_owned),
        remote_desktop_version: remote_desktop.version(),
        screen_cast_version: screen_cast.version(),
        pipewire_fd,
        session,
    })
}

#[cfg(test)]
mod tests {
    use super::interface_names;

    #[test]
    fn interface_names_are_read_out_of_an_introspection_document() {
        let xml = r#"<!DOCTYPE node PUBLIC "-//freedesktop//DTD D-BUS Object Introspection 1.0//EN">
<node>
  <interface name="org.freedesktop.DBus.Introspectable">
    <method name="Introspect"><arg name="xml" type="s" direction="out"/></method>
  </interface>
  <interface name="org.freedesktop.portal.Settings">
    <property name="version" type="u" access="read"/>
  </interface>
</node>"#;
        assert_eq!(
            interface_names(xml),
            vec![
                "org.freedesktop.DBus.Introspectable".to_string(),
                "org.freedesktop.portal.Settings".to_string(),
            ]
        );
    }

    #[test]
    fn a_document_with_no_interfaces_names_none() {
        assert!(interface_names("<node></node>").is_empty());
    }
}
