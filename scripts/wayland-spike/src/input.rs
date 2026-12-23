//! The libei side: inject input through the socket `ConnectToEIS` returns,
//! and establish whether the desktop's lock-key state can be read back.
//!
//! Injection is the easy half. The half that decides whether a Wayland
//! backend can satisfy andris's input seam is the read: `InputSink` must be
//! able to ask the desktop which of caps, num and scroll are on, both when a
//! client's inputs channel opens and in the loop that reconciles the client's
//! idea of the locks with the desktop's. libei answers that question, but not
//! in the shape a synchronous getter would: see [`LockStateReadback`].

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use ashpd::desktop::remote_desktop::ConnectToEISOptions;
use clap::ValueEnum;
use futures_util::StreamExt;
use reis::enumflags2::BitFlags;
use reis::event::{DeviceCapability, EiEvent, EiEventConverter};
use reis::tokio::EiEventStream;
use reis::{PendingRequestResult, ei};
use serde::Serialize;

use crate::portal::OpenSession;
use crate::report::{Environment, timestamp};

/// The evdev code of a key that does nothing on its own, used when the caller
/// names none: a backend has to prove it can send a key, not that it can
/// disturb the desktop.
pub const DEFAULT_KEY: u32 = 42;

/// Which lock key to toggle and read back.
#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum LockKey {
    Caps,
    Num,
    Scroll,
}

impl LockKey {
    /// The evdev code, from `linux/input-event-codes.h`, which is the encoding
    /// libei takes and the one andris's inputs channel has already decoded to
    /// by the time it reaches the platform seam.
    fn evdev_code(self) -> u32 {
        match self {
            Self::Caps => 58,
            Self::Num => 69,
            Self::Scroll => 70,
        }
    }

    /// The keysym an xkb keymap names this key's modifier binding by.
    fn keysym(self) -> &'static str {
        match self {
            Self::Caps => "Caps_Lock",
            Self::Num => "Num_Lock",
            Self::Scroll => "Scroll_Lock",
        }
    }
}

/// What to do once the input connection is up.
#[derive(Clone, Debug)]
pub struct InputRequest {
    pub key: u32,
    pub dx: f32,
    pub dy: f32,
    pub toggle: Option<LockKey>,
    /// How long to keep reading events after each action, for the answers that
    /// arrive as events rather than as replies.
    pub settle: Duration,
    /// The deadline for the whole exchange.
    pub timeout: Duration,
    pub keymap_out: Option<PathBuf>,
}

/// Run the input exchange against an already-started session.
pub async fn probe(session: &OpenSession, request: &InputRequest) -> Result<InputReport> {
    let deadline = Instant::now() + request.timeout;
    let fd = session
        .remote_desktop()
        .connect_to_eis(session.session(), ConnectToEISOptions::default())
        .await
        .context(
            "RemoteDesktop.ConnectToEIS. It needs version 2 of the portal's RemoteDesktop \
             interface; a version 1 portal offers only the NotifyKeyboard* and NotifyPointer* \
             methods, which inject input but cannot report the desktop's state back",
        )?;

    let stream = UnixStream::from(fd);
    let context = ei::Context::new(stream).context("wrapping the EIS socket in an ei context")?;

    // The low-level stream rather than `handshake_tokio`, because the
    // handshake response names the interfaces and versions the server agreed
    // to, and whether `ei_keyboard` is among them is part of the answer.
    let mut events = EiEventStream::new(context.clone())
        .context("registering the EIS socket with the async runtime")?;
    let handshake = reis::tokio::ei_handshake(
        &mut events,
        "wayland-spike",
        ei::handshake::ContextType::Sender,
    )
    .await
    .map_err(|error| anyhow!("the libei handshake failed: {error}"))?;

    let mut state = State::new();
    state.negotiated_interfaces = handshake
        .negotiated_interfaces
        .iter()
        .map(|(name, version)| (name.clone(), *version))
        .collect();
    state.serial_after_handshake = handshake.serial;
    let converter = EiEventConverter::new(&context, handshake);
    let connection = converter.connection().clone();

    // Phase one: let the server describe its seats and devices, binding every
    // capability it offers as each seat finishes describing itself.
    let mut events = Pump {
        events,
        converter,
        context: context.clone(),
    };
    events.until(&mut state, request.settle, deadline).await?;
    let _ = connection.flush();
    events.until(&mut state, request.settle, deadline).await?;

    // Phase two: inject.
    let started = Instant::now();
    for device in state.resumed.clone() {
        if device.has_capability(DeviceCapability::Keyboard)
            && let Some(keyboard) = device.interface::<ei::Keyboard>()
        {
            device
                .device()
                .start_emulating(connection.serial(), state.sequence);
            state.sequence += 1;
            keyboard.key(request.key, ei::keyboard::KeyState::Press);
            device
                .device()
                .frame(connection.serial(), micros(started.elapsed()));
            keyboard.key(request.key, ei::keyboard::KeyState::Released);
            device
                .device()
                .frame(connection.serial(), micros(started.elapsed()));
            device.device().stop_emulating(connection.serial());
            state.key_injected = true;
            state.key_device = device.name().map(ToOwned::to_owned);
        }
        // The motion is sent and then undone, so the pointer ends where it
        // started: this measures whether input arrives, not where it lands.
        if let Some(pointer) = device.interface::<ei::Pointer>() {
            device
                .device()
                .start_emulating(connection.serial(), state.sequence);
            state.sequence += 1;
            pointer.motion_relative(request.dx, request.dy);
            device
                .device()
                .frame(connection.serial(), micros(started.elapsed()));
            pointer.motion_relative(-request.dx, -request.dy);
            device
                .device()
                .frame(connection.serial(), micros(started.elapsed()));
            device.device().stop_emulating(connection.serial());
            state.pointer_injected = true;
            state.pointer_device = device.name().map(ToOwned::to_owned);
        }
    }
    connection
        .flush()
        .map_err(|error| anyhow!("flushing the injected input: {error}"))?;
    events.until(&mut state, request.settle, deadline).await?;

    // Phase three: the lock-key read, if one was asked for. The key is pressed
    // and released twice, so the desktop is left as it was found.
    let mut toggle = None;
    if let Some(lock) = request.toggle {
        let before = state.last_modifiers.clone();
        let events_before = state.modifier_events;
        tap_lock(&connection, &mut state, lock, started)?;
        events.until(&mut state, request.settle, deadline).await?;
        let toggled = state.last_modifiers.clone();
        let events_seen_after_first_tap = state.modifier_events - events_before;
        tap_lock(&connection, &mut state, lock, started)?;
        events.until(&mut state, request.settle, deadline).await?;
        toggle = Some(ToggleProbe {
            key: format!("{lock:?}").to_lowercase(),
            evdev_code: lock.evdev_code(),
            keysym: lock.keysym(),
            locked_before: before.as_ref().map(|m| m.locked),
            locked_while_toggled: toggled.as_ref().map(|m| m.locked),
            locked_after: state.last_modifiers.as_ref().map(|m| m.locked),
            modifier_events_after_key: state.modifier_events - events_before,
            observed: events_seen_after_first_tap > 0,
        });
    }

    let keymap = state.keymap_facts(request.keymap_out.as_deref())?;
    Ok(InputReport::build(session, request, state, toggle, keymap))
}

/// Microseconds, which is the unit `ei_device.frame` takes.
fn micros(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
}

/// Press and release one lock key on the first device that can take it.
fn tap_lock(
    connection: &reis::event::Connection,
    state: &mut State,
    lock: LockKey,
    started: Instant,
) -> Result<()> {
    let device = state
        .resumed
        .iter()
        .find(|device| device.has_capability(DeviceCapability::Keyboard))
        .cloned()
        .context("the server offered no resumed device with a keyboard to toggle a lock key on")?;
    let keyboard = device
        .interface::<ei::Keyboard>()
        .context("a device with the keyboard capability exposed no ei_keyboard interface")?;
    device
        .device()
        .start_emulating(connection.serial(), state.sequence);
    state.sequence += 1;
    keyboard.key(lock.evdev_code(), ei::keyboard::KeyState::Press);
    device
        .device()
        .frame(connection.serial(), micros(started.elapsed()));
    keyboard.key(lock.evdev_code(), ei::keyboard::KeyState::Released);
    device
        .device()
        .frame(connection.serial(), micros(started.elapsed()));
    device.device().stop_emulating(connection.serial());
    connection
        .flush()
        .map_err(|error| anyhow!("flushing a lock-key tap: {error}"))?;
    Ok(())
}

/// The event stream and the converter that turns protocol events into the
/// high-level ones, read together.
struct Pump {
    events: EiEventStream,
    converter: EiEventConverter,
    context: ei::Context,
}

impl Pump {
    /// Read events for `settle`, or until the whole exchange's `deadline`.
    ///
    /// A quiet server is not a failure: the libei protocol says a modifiers
    /// event is sent only when there is state to report, so "no events
    /// arrived" is a result and the caller reports it as one.
    async fn until(
        &mut self,
        state: &mut State,
        settle: Duration,
        deadline: Instant,
    ) -> Result<()> {
        let until = (Instant::now() + settle).min(deadline);
        loop {
            let now = Instant::now();
            if now >= until {
                return Ok(());
            }
            let next = match tokio::time::timeout(until - now, self.events.next()).await {
                Err(_) => return Ok(()),
                Ok(next) => next,
            };
            match next {
                None => {
                    state.trace.push("the EIS connection closed".to_string());
                    return Ok(());
                }
                Some(Err(error)) => bail!("reading from the EIS socket: {error}"),
                Some(Ok(PendingRequestResult::ParseError(message))) => {
                    bail!("the EIS server sent a message reis could not parse: {message}")
                }
                Some(Ok(PendingRequestResult::InvalidObject(object))) => state
                    .trace
                    .push(format!("an event arrived for unknown object {object}")),
                Some(Ok(PendingRequestResult::Request(event))) => {
                    self.converter
                        .handle_event(event)
                        .map_err(|error| anyhow!("handling an EIS event: {error}"))?;
                    while let Some(event) = self.converter.next_event() {
                        state.handle(event);
                    }
                    // Whatever handling queued -- a ping answer, a capability
                    // binding -- has to be sent.
                    let _ = self.context.flush();
                }
            }
        }
    }
}

/// What the exchange learned, as it learned it.
struct State {
    negotiated_interfaces: BTreeMap<String, u32>,
    serial_after_handshake: u32,
    sequence: u32,
    seats: Vec<SeatFacts>,
    devices: Vec<DeviceFacts>,
    resumed: Vec<reis::event::Device>,
    keymap: Option<KeymapBytes>,
    last_modifiers: Option<Modifiers>,
    modifier_events: u64,
    key_injected: bool,
    pointer_injected: bool,
    key_device: Option<String>,
    pointer_device: Option<String>,
    disconnected: Option<String>,
    trace: Vec<String>,
}

/// A keymap as the server sent it, before anything is read out of it.
struct KeymapBytes {
    kind: String,
    size: u32,
    bytes: Vec<u8>,
    read_error: Option<String>,
}

impl State {
    fn new() -> Self {
        Self {
            negotiated_interfaces: BTreeMap::new(),
            serial_after_handshake: 0,
            sequence: 0,
            seats: Vec::new(),
            devices: Vec::new(),
            resumed: Vec::new(),
            keymap: None,
            last_modifiers: None,
            modifier_events: 0,
            key_injected: false,
            pointer_injected: false,
            key_device: None,
            pointer_device: None,
            disconnected: None,
            trace: Vec::new(),
        }
    }

    fn handle(&mut self, event: EiEvent) {
        match event {
            EiEvent::SeatAdded(added) => {
                let name = added.seat.name().map(ToOwned::to_owned);
                // Bind everything on offer: a capability not bound yields no
                // device, and the question is what the server has.
                let wanted: BitFlags<DeviceCapability> = DeviceCapability::Keyboard
                    | DeviceCapability::Pointer
                    | DeviceCapability::PointerAbsolute
                    | DeviceCapability::Button
                    | DeviceCapability::Scroll;
                added.seat.bind_capabilities(wanted);
                self.trace
                    .push(format!("seat added: {}", name.as_deref().unwrap_or("?")));
                self.seats.push(SeatFacts { name });
            }
            EiEvent::DeviceAdded(added) => {
                let device = added.device;
                let capabilities = [
                    ("keyboard", DeviceCapability::Keyboard),
                    ("pointer", DeviceCapability::Pointer),
                    ("pointer_absolute", DeviceCapability::PointerAbsolute),
                    ("button", DeviceCapability::Button),
                    ("scroll", DeviceCapability::Scroll),
                    ("touch", DeviceCapability::Touch),
                    ("text", DeviceCapability::Text),
                ]
                .into_iter()
                .filter(|(_, capability)| device.has_capability(*capability))
                .map(|(name, _)| name.to_string())
                .collect();
                if let Some(keymap) = device.keymap()
                    && self.keymap.is_none()
                {
                    self.keymap = Some(read_keymap(keymap));
                }
                self.trace.push(format!(
                    "device added: {} ({:?})",
                    device.name().unwrap_or("?"),
                    device.device_type()
                ));
                self.devices.push(DeviceFacts {
                    name: device.name().map(ToOwned::to_owned),
                    device_type: format!("{:?}", device.device_type()),
                    capabilities,
                    dimensions: device.dimensions(),
                    regions: device
                        .regions()
                        .iter()
                        .map(|region| {
                            [
                                i64::from(region.x),
                                i64::from(region.y),
                                i64::from(region.width),
                                i64::from(region.height),
                            ]
                        })
                        .collect(),
                    has_keymap: device.keymap().is_some(),
                });
            }
            EiEvent::DeviceResumed(resumed) => {
                self.trace.push(format!(
                    "device resumed: {}",
                    resumed.device.name().unwrap_or("?")
                ));
                if !self.resumed.contains(&resumed.device) {
                    self.resumed.push(resumed.device);
                }
            }
            EiEvent::DevicePaused(paused) => {
                self.trace.push(format!(
                    "device paused: {}",
                    paused.device.name().unwrap_or("?")
                ));
                self.resumed.retain(|device| device != &paused.device);
            }
            EiEvent::DeviceRemoved(removed) => {
                self.resumed.retain(|device| device != &removed.device);
                self.trace.push("device removed".to_string());
            }
            EiEvent::KeyboardModifiers(modifiers) => {
                self.modifier_events += 1;
                self.trace.push(format!(
                    "keyboard modifiers: depressed 0x{:x}, latched 0x{:x}, locked 0x{:x}, group {}",
                    modifiers.depressed, modifiers.latched, modifiers.locked, modifiers.group
                ));
                self.last_modifiers = Some(Modifiers {
                    serial: modifiers.serial,
                    depressed: modifiers.depressed,
                    latched: modifiers.latched,
                    locked: modifiers.locked,
                    group: modifiers.group,
                });
            }
            EiEvent::Disconnected(disconnected) => {
                let reason = format!(
                    "{:?}: {}",
                    disconnected.reason,
                    disconnected
                        .explanation
                        .as_deref()
                        .unwrap_or("no reason given")
                );
                self.trace.push(format!("disconnected: {reason}"));
                self.disconnected = Some(reason);
            }
            other => self.trace.push(format!("{other:?}")),
        }
    }

    /// What the keymap says about which real modifier each lock key is bound
    /// to, which is what turns libei's modifier masks into andris's three
    /// booleans.
    fn keymap_facts(&self, write_to: Option<&std::path::Path>) -> Result<Option<KeymapFacts>> {
        let Some(keymap) = &self.keymap else {
            return Ok(None);
        };
        if let Some(path) = write_to {
            std::fs::write(path, &keymap.bytes)
                .with_context(|| format!("writing the keymap to {}", path.display()))?;
        }
        let text = std::str::from_utf8(&keymap.bytes)
            .ok()
            .map(ToOwned::to_owned);
        let maps = text.as_deref().map(modifier_maps).unwrap_or_default();
        let binding = |keysym: &str| {
            let keys = text
                .as_deref()
                .map(|text| key_names_for_keysym(text, keysym))
                .unwrap_or_default();
            modifier_for(&maps, &keys).map(|name| ModifierBinding {
                bit: real_modifier_bit(&name),
                modifier: name,
                keys,
            })
        };
        Ok(Some(KeymapFacts {
            kind: keymap.kind.clone(),
            size_bytes: keymap.size,
            bytes_read: keymap.bytes.len(),
            read_error: keymap.read_error.clone(),
            parses_as_text: text.is_some(),
            written_to: write_to.map(|path| path.display().to_string()),
            modifier_maps: maps
                .iter()
                .map(|(name, members)| (name.clone(), members.clone()))
                .collect(),
            caps: binding("Caps_Lock"),
            num: binding("Num_Lock"),
            scroll: binding("Scroll_Lock"),
        }))
    }
}

/// Read a keymap file descriptor the server passed.
fn read_keymap(keymap: &reis::event::Keymap) -> KeymapBytes {
    let kind = format!("{:?}", keymap.type_);
    let mut bytes = Vec::new();
    let mut read_error = None;
    match keymap.fd.try_clone() {
        Ok(fd) => {
            use std::io::Read;
            let file = std::fs::File::from(fd);
            if let Err(error) = file.take(u64::from(keymap.size)).read_to_end(&mut bytes) {
                read_error = Some(error.to_string());
            }
        }
        Err(error) => read_error = Some(error.to_string()),
    }
    // A keymap is sent as a NUL-terminated string in a shared mapping, so the
    // terminator is not part of the text.
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    KeymapBytes {
        kind,
        size: keymap.size,
        bytes,
        read_error,
    }
}

/// XKB's eight real modifiers have fixed indices, and a modifier mask is a set
/// of those indices. A keymap binds names like `Num_Lock` to them, so the mask
/// cannot be read without the keymap.
fn real_modifier_bit(name: &str) -> Option<u32> {
    match name {
        "Shift" => Some(0),
        "Lock" => Some(1),
        "Control" => Some(2),
        "Mod1" => Some(3),
        "Mod2" => Some(4),
        "Mod3" => Some(5),
        "Mod4" => Some(6),
        "Mod5" => Some(7),
        _ => None,
    }
}

/// Every `modifier_map <name> { <members> };` in an xkb keymap, in order.
///
/// A deliberately small reading of a format that has a proper parser in
/// libxkbcommon: enough to say which real modifier a lock key is bound to in
/// the keymap the server actually sent, and not enough to be mistaken for one.
fn modifier_maps(keymap: &str) -> Vec<(String, Vec<String>)> {
    let mut maps = Vec::new();
    for fragment in keymap.split("modifier_map").skip(1) {
        let Some((name, rest)) = fragment.trim_start().split_once('{') else {
            continue;
        };
        let Some((members, _)) = rest.split_once('}') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        maps.push((
            name.to_string(),
            members
                .split(',')
                .map(|member| member.trim().to_string())
                .filter(|member| !member.is_empty())
                .collect(),
        ));
    }
    maps
}

/// The real modifier one of `keys` is bound to, if the keymap binds any.
///
/// `modifier_map` lists key names, not keysyms, which is why the keysym has to
/// be resolved to its keys first.
fn modifier_for(maps: &[(String, Vec<String>)], keys: &[String]) -> Option<String> {
    maps.iter()
        .find(|(_, members)| {
            members
                .iter()
                .any(|member| keys.iter().any(|key| key == member))
        })
        .map(|(name, _)| name.clone())
}

/// The key names an xkb keymap binds a keysym to, written as `<CAPS>`.
///
/// `modifier_map Lock { <CAPS> };` names keys, and `key <CAPS> { [ Caps_Lock
/// ] };` is what ties a key to a keysym, so answering "which modifier does
/// Caps_Lock feed" takes both statements. Keysyms are matched whole, or
/// `Num_Lock` would be found inside a key bound to `Pointer_EnableKeys`.
fn key_names_for_keysym(keymap: &str, keysym: &str) -> Vec<String> {
    let mut names = Vec::new();
    for fragment in keymap.split("key <").skip(1) {
        let Some((name, rest)) = fragment.split_once('>') else {
            continue;
        };
        let Some((body, _)) = rest.split_once('}') else {
            continue;
        };
        if !mentions_keysym(body, keysym) {
            continue;
        }
        let name = format!("<{name}>");
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// Whether `body` names `keysym` rather than merely containing its letters.
fn mentions_keysym(body: &str, keysym: &str) -> bool {
    let separate = |character: Option<char>| {
        character.is_none_or(|character| !character.is_ascii_alphanumeric() && character != '_')
    };
    body.match_indices(keysym).any(|(at, _)| {
        separate(body[..at].chars().next_back())
            && separate(body[at + keysym.len()..].chars().next())
    })
}

/// Which lock keys a modifier mask says are on, given the keymap's bindings.
fn decode_locks(mask: u32, keymap: Option<&KeymapFacts>) -> Option<Locks> {
    let keymap = keymap?;
    let bit = |binding: &Option<ModifierBinding>| {
        binding
            .as_ref()
            .and_then(|binding| binding.bit)
            .map(|bit| mask & (1 << bit) != 0)
    };
    Some(Locks {
        caps: bit(&keymap.caps),
        num: bit(&keymap.num),
        scroll: bit(&keymap.scroll),
    })
}

/// Which lock keys a mask says are on under the bindings a stock keymap uses,
/// reported beside the keymap's own answer so a reader can see whether the
/// convention held on this desktop.
fn decode_locks_by_convention(mask: u32) -> Locks {
    Locks {
        caps: Some(mask & (1 << 1) != 0),
        num: Some(mask & (1 << 4) != 0),
        scroll: Some(mask & (1 << 5) != 0),
    }
}

#[derive(Serialize)]
pub struct InputReport {
    pub spike: &'static str,
    pub subcommand: &'static str,
    pub recorded_at: String,
    pub environment: Environment,
    pub portal: PortalFacts,
    pub eis: EisFacts,
    pub injection: Injection,
    pub lock_state: LockStateReadback,
    pub notes: Notes,
    pub trace: Vec<String>,
}

#[derive(Serialize)]
pub struct PortalFacts {
    pub remote_desktop_version: u32,
    pub selected_devices: String,
    pub available_device_types: String,
    pub screen_cast_half: bool,
}

#[derive(Serialize)]
pub struct EisFacts {
    pub connected: bool,
    pub context_type: &'static str,
    pub negotiated_interfaces: BTreeMap<String, u32>,
    pub serial_after_handshake: u32,
    pub seats: Vec<SeatFacts>,
    pub devices: Vec<DeviceFacts>,
    pub resumed_devices: usize,
    pub disconnected: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct SeatFacts {
    pub name: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct DeviceFacts {
    pub name: Option<String>,
    pub device_type: String,
    pub capabilities: Vec<String>,
    pub dimensions: Option<(u32, u32)>,
    pub regions: Vec<[i64; 4]>,
    pub has_keymap: bool,
}

#[derive(Serialize)]
pub struct Injection {
    pub key_code: u32,
    pub key_code_encoding: &'static str,
    pub key_injected: bool,
    pub key_device: Option<String>,
    pub pointer_relative: (f32, f32),
    pub pointer_injected: bool,
    pub pointer_device: Option<String>,
}

/// The answer to the question the phase needs: can a libei backend read the
/// desktop's lock-key state back?
#[derive(Serialize)]
pub struct LockStateReadback {
    /// The API that reads it, named so a later phase can find it.
    pub api: &'static str,
    /// Whether libei offers a call that returns the state, as
    /// `InputSink::lock_state` does. It does not: the state arrives as an
    /// event, so a backend has to hold the last one it saw.
    pub synchronous_getter: bool,
    pub modifier_events_seen: u64,
    pub last: Option<Modifiers>,
    pub keymap: Option<KeymapFacts>,
    pub decoded_from_keymap: Option<Locks>,
    pub decoded_by_convention: Option<Locks>,
    pub toggle: Option<ToggleProbe>,
}

#[derive(Clone, Serialize)]
pub struct Modifiers {
    pub serial: u32,
    pub depressed: u32,
    pub latched: u32,
    pub locked: u32,
    pub group: u32,
}

#[derive(Serialize)]
pub struct KeymapFacts {
    pub kind: String,
    pub size_bytes: u32,
    pub bytes_read: usize,
    pub read_error: Option<String>,
    pub parses_as_text: bool,
    pub written_to: Option<String>,
    pub modifier_maps: Vec<(String, Vec<String>)>,
    pub caps: Option<ModifierBinding>,
    pub num: Option<ModifierBinding>,
    pub scroll: Option<ModifierBinding>,
}

#[derive(Serialize)]
pub struct ModifierBinding {
    pub modifier: String,
    pub bit: Option<u32>,
    /// The keys the keysym resolved to, which is what `modifier_map` names.
    pub keys: Vec<String>,
}

#[derive(Clone, Copy, Serialize)]
pub struct Locks {
    pub caps: Option<bool>,
    pub num: Option<bool>,
    pub scroll: Option<bool>,
}

#[derive(Serialize)]
pub struct ToggleProbe {
    pub key: String,
    pub evdev_code: u32,
    pub keysym: &'static str,
    pub locked_before: Option<u32>,
    pub locked_while_toggled: Option<u32>,
    pub locked_after: Option<u32>,
    /// Whether a modifiers event arrived after the first tap, which is the
    /// whole of the read-back question. An event from before the tap does not
    /// count.
    pub observed: bool,
    /// Modifiers events that arrived across both taps.
    pub modifier_events_after_key: u64,
}

#[derive(Serialize)]
pub struct Notes {
    pub read_path: &'static str,
    pub quiet_server: &'static str,
    pub keymap: &'static str,
    pub scancodes: &'static str,
}

impl Notes {
    const fn new() -> Self {
        Self {
            read_path: "libei reports the desktop's modifier state through the ei_keyboard \
                        modifiers event, which reis 0.7 surfaces as \
                        reis::event::EiEvent::KeyboardModifiers with depressed, latched, locked \
                        and group fields. There is no call that returns the state: a client \
                        learns it when the server sends it, so a backend implementing a \
                        synchronous read has to cache the last event. The protocol says a sender \
                        client may send ei_connection.sync and wait for the matching \
                        ei_callback.done to be sure every key request it has sent has been \
                        processed, but warns that an indirect state change -- a shortcut outside \
                        the keymap, say -- can still be reported after that.",
            quiet_server: "A server sends the modifiers event when there is state to report: \
                           after a device resumes if any modifier is on, and whenever the state \
                           changes. On a desktop with no lock key on, a run that injects nothing \
                           affecting the locks may legitimately see no event at all, which is \
                           why --toggle exists: it presses a lock key, reads the state back, and \
                           presses it again to leave the desktop as it was.",
            keymap: "The event carries masks, not the three booleans andris wants. Bit positions \
                     belong to the keymap the server sends on ei_keyboard.keymap, as an xkb \
                     keymap on a file descriptor; only the keymap says which real modifier \
                     Num_Lock and Scroll_Lock are bound to. The reading done here is a text scan \
                     for modifier_map entries, which is enough to report the bindings on this \
                     desktop and is not a keymap parser: a backend would use libxkbcommon.",
            scancodes: "The key code is an evdev code, as linux/input-event-codes.h defines it \
                        and as the ei_keyboard.key request requires. andris's inputs channel has \
                        already decoded the client's PC set-1 scancodes to evdev codes before the \
                        platform seam, so no further translation table is needed on this path.",
        }
    }
}

impl InputReport {
    fn build(
        session: &OpenSession,
        request: &InputRequest,
        state: State,
        toggle: Option<ToggleProbe>,
        keymap: Option<KeymapFacts>,
    ) -> Self {
        let locked = state.last_modifiers.as_ref().map(|m| m.locked);
        Self {
            spike: "wayland-spike",
            subcommand: "input",
            recorded_at: timestamp(),
            environment: Environment::read(),
            portal: PortalFacts {
                remote_desktop_version: session.remote_desktop_version,
                selected_devices: format!("{:?}", session.devices),
                available_device_types: format!("{:?}", session.available_device_types),
                screen_cast_half: session.pipewire_fd.is_some(),
            },
            injection: Injection {
                key_code: request.key,
                key_code_encoding: "evdev (linux/input-event-codes.h)",
                key_injected: state.key_injected,
                key_device: state.key_device.clone(),
                pointer_relative: (request.dx, request.dy),
                pointer_injected: state.pointer_injected,
                pointer_device: state.pointer_device.clone(),
            },
            lock_state: LockStateReadback {
                api: "ei_keyboard.modifiers, as reis::event::EiEvent::KeyboardModifiers",
                synchronous_getter: false,
                modifier_events_seen: state.modifier_events,
                decoded_from_keymap: locked.and_then(|mask| decode_locks(mask, keymap.as_ref())),
                decoded_by_convention: locked.map(decode_locks_by_convention),
                last: state.last_modifiers.clone(),
                keymap,
                toggle,
            },
            eis: EisFacts {
                connected: true,
                context_type: "sender",
                negotiated_interfaces: state.negotiated_interfaces,
                serial_after_handshake: state.serial_after_handshake,
                seats: state.seats,
                devices: state.devices,
                resumed_devices: state.resumed.len(),
                disconnected: state.disconnected,
            },
            notes: Notes::new(),
            trace: state.trace,
        }
    }
}

/// Write the human summary, leading with the lock-state answer.
pub fn summarise(report: &InputReport, out: &mut impl Write) -> Result<()> {
    writeln!(out, "wayland-spike input, {}", report.recorded_at)?;
    writeln!(
        out,
        "  portal        RemoteDesktop v{}, devices {}",
        report.portal.remote_desktop_version, report.portal.selected_devices
    )?;
    writeln!(
        out,
        "  eis           {} seat(s), {} device(s), {} resumed",
        report.eis.seats.len(),
        report.eis.devices.len(),
        report.eis.resumed_devices
    )?;
    for device in &report.eis.devices {
        writeln!(
            out,
            "                {} ({}): {}{}",
            device.name.as_deref().unwrap_or("?"),
            device.device_type,
            device.capabilities.join(", "),
            if device.has_keymap { ", keymap" } else { "" }
        )?;
    }
    writeln!(
        out,
        "  injection     key {} {}, pointer motion {}",
        report.injection.key_code,
        if report.injection.key_injected {
            "sent"
        } else {
            "NOT sent"
        },
        if report.injection.pointer_injected {
            "sent"
        } else {
            "NOT sent"
        }
    )?;
    writeln!(out, "  lock readback via {}", report.lock_state.api)?;
    writeln!(
        out,
        "                no synchronous getter: the state arrives as an event, {} seen",
        report.lock_state.modifier_events_seen
    )?;
    match &report.lock_state.last {
        Some(last) => writeln!(
            out,
            "                last: depressed 0x{:x}, latched 0x{:x}, locked 0x{:x}, group {}",
            last.depressed, last.latched, last.locked, last.group
        )?,
        None => writeln!(
            out,
            "                no modifiers event arrived, which on a desktop with no lock key on \
             is allowed; use --toggle to force one"
        )?,
    }
    if let Some(keymap) = &report.lock_state.keymap {
        writeln!(
            out,
            "                keymap: {} {} bytes, {} read, {} modifier_map entries",
            keymap.kind,
            keymap.size_bytes,
            keymap.bytes_read,
            keymap.modifier_maps.len()
        )?;
        for (what, binding) in [
            ("caps", &keymap.caps),
            ("num", &keymap.num),
            ("scroll", &keymap.scroll),
        ] {
            match binding {
                Some(binding) => writeln!(
                    out,
                    "                  {what}: {} (bit {}) through {}",
                    binding.modifier,
                    binding
                        .bit
                        .map_or_else(|| "unknown".to_string(), |bit| bit.to_string()),
                    binding.keys.join(", ")
                )?,
                None => writeln!(out, "                  {what}: not bound in the keymap")?,
            }
        }
    }
    if let Some(toggle) = &report.lock_state.toggle {
        writeln!(
            out,
            "  toggle        {} (evdev {}): locked {} before, {} while on, {} after; {}",
            toggle.key,
            toggle.evdev_code,
            mask_or_none(toggle.locked_before),
            mask_or_none(toggle.locked_while_toggled),
            mask_or_none(toggle.locked_after),
            if toggle.observed {
                "the change was read back"
            } else {
                "NO modifiers event followed the key, so the state was not read back"
            }
        )?;
    }
    if let Some(reason) = &report.eis.disconnected {
        writeln!(out, "  DISCONNECTED: {reason}")?;
    }
    Ok(())
}

/// A locked mask in hex, or a plain statement that no modifiers event ever
/// carried one, which is not the same thing as a mask of zero.
fn mask_or_none(mask: Option<u32>) -> String {
    mask.map_or_else(
        || "(no modifiers event)".to_string(),
        |mask| format!("0x{mask:x}"),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_lock_mask_prints_in_hex_and_a_missing_one_is_not_zero() {
        assert_eq!(super::mask_or_none(Some(16)), "0x10");
        assert_eq!(super::mask_or_none(Some(0)), "0x0");
        assert_ne!(super::mask_or_none(None), super::mask_or_none(Some(0)));
    }

    use super::*;

    // Shaped like the keymap a GNOME session sends: `modifier_map` names
    // keys, and a separate `key` statement ties each key to its keysym. An
    // earlier fixture put keysyms straight into `modifier_map`, which xkb
    // never does, and a parser written against it found no lock key at all on
    // a real keymap.
    const KEYMAP: &str = r#"xkb_keymap {
xkb_symbols "pc+us+inet(evdev)" {
    key <LFSH>               {	[       Shift_L ] };
    key <RTSH>               {	[       Shift_R ] };
    key <CAPS>               {	[     Caps_Lock ] };
    key <NMLK>               {	[      Num_Lock ] };
    key <SCLK>               {	[   Scroll_Lock ] };
    key <I219>               {	[ Pointer_EnableKeys ] };
    modifier_map Shift { <LFSH>, <RTSH> };
    modifier_map Lock { <CAPS> };
    modifier_map Control { <LCTL>, <RCTL> };
    modifier_map Mod2 { <NMLK> };
    modifier_map Mod3 { <SCLK> };
};
};"#;

    #[test]
    fn a_keysym_resolves_to_the_keys_a_modifier_map_can_name() {
        assert_eq!(key_names_for_keysym(KEYMAP, "Caps_Lock"), ["<CAPS>"]);
        assert_eq!(
            key_names_for_keysym(KEYMAP, "Shift_L"),
            ["<LFSH>".to_string()]
        );
        assert!(key_names_for_keysym(KEYMAP, "Hyper_L").is_empty());
    }

    #[test]
    fn a_keysym_is_matched_whole_and_not_inside_a_longer_one() {
        // Pointer_EnableKeys is bound in the fixture and does not end the
        // search for a key bound to Enable.
        assert!(key_names_for_keysym(KEYMAP, "Enable").is_empty());
        assert_eq!(
            key_names_for_keysym(KEYMAP, "Pointer_EnableKeys"),
            ["<I219>".to_string()]
        );
    }

    #[test]
    fn a_keysym_bound_to_no_key_is_bound_to_no_modifier() {
        let maps = modifier_maps(KEYMAP);
        assert_eq!(modifier_for(&maps, &[]), None);
    }

    #[test]
    fn modifier_maps_are_read_out_of_a_keymap() {
        let maps = modifier_maps(KEYMAP);
        assert_eq!(maps.len(), 5);
        assert_eq!(
            maps[0],
            (
                "Shift".to_string(),
                vec!["<LFSH>".to_string(), "<RTSH>".to_string()]
            )
        );
        let modifier = |keysym: &str| modifier_for(&maps, &key_names_for_keysym(KEYMAP, keysym));
        assert_eq!(modifier("Caps_Lock").as_deref(), Some("Lock"));
        assert_eq!(modifier("Num_Lock").as_deref(), Some("Mod2"));
        assert_eq!(modifier("Scroll_Lock").as_deref(), Some("Mod3"));
        assert_eq!(modifier("Hyper_L"), None);
    }

    #[test]
    fn a_keymap_without_modifier_maps_yields_none() {
        assert!(modifier_maps("xkb_keymap { };").is_empty());
        assert!(modifier_maps("modifier_map Lock Caps_Lock").is_empty());
    }

    #[test]
    fn the_eight_real_modifiers_have_their_fixed_indices() {
        assert_eq!(real_modifier_bit("Shift"), Some(0));
        assert_eq!(real_modifier_bit("Lock"), Some(1));
        assert_eq!(real_modifier_bit("Mod5"), Some(7));
        assert_eq!(real_modifier_bit("NumLock"), None);
    }

    #[test]
    fn a_locked_mask_is_decoded_through_the_keymaps_own_bindings() {
        let maps = modifier_maps(KEYMAP);
        let binding = |keysym: &str| {
            let keys = key_names_for_keysym(KEYMAP, keysym);
            modifier_for(&maps, &keys).map(|name| ModifierBinding {
                bit: real_modifier_bit(&name),
                modifier: name,
                keys,
            })
        };
        let keymap = KeymapFacts {
            kind: "Xkb".to_string(),
            size_bytes: 0,
            bytes_read: 0,
            read_error: None,
            parses_as_text: true,
            written_to: None,
            modifier_maps: maps.clone(),
            caps: binding("Caps_Lock"),
            num: binding("Num_Lock"),
            scroll: binding("Scroll_Lock"),
        };

        let locks = decode_locks(1 << 1, Some(&keymap)).expect("a decode");
        assert_eq!(
            (locks.caps, locks.num, locks.scroll),
            (Some(true), Some(false), Some(false))
        );
        let locks = decode_locks((1 << 4) | (1 << 5), Some(&keymap)).expect("a decode");
        assert_eq!(
            (locks.caps, locks.num, locks.scroll),
            (Some(false), Some(true), Some(true))
        );
        assert!(decode_locks(0, None).is_none());
    }

    #[test]
    fn the_conventional_decode_matches_a_stock_keymaps_bits() {
        let locks = decode_locks_by_convention((1 << 1) | (1 << 4));
        assert_eq!(
            (locks.caps, locks.num, locks.scroll),
            (Some(true), Some(true), Some(false))
        );
    }

    #[test]
    fn lock_keys_carry_their_evdev_codes_and_keysyms() {
        assert_eq!(LockKey::Caps.evdev_code(), 58);
        assert_eq!(LockKey::Num.evdev_code(), 69);
        assert_eq!(LockKey::Scroll.evdev_code(), 70);
        assert_eq!(LockKey::Caps.keysym(), "Caps_Lock");
    }
}
