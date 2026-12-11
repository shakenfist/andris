//! The qemu platform: a guest's screen, taken from qemu's D-Bus display.
//!
//! qemu runs with `-display dbus,p2p=on`, which serves its display
//! interfaces to peers rather than on a bus, and a QMP socket. Andris
//! attaches in three steps:
//!
//! 1. Over QMP it passes qemu one end of a socket pair (`getfd`) and makes
//!    it a D-Bus display client (`add_client`, protocol `@dbus-display`).
//!    Andris holds the other end as a peer-to-peer D-Bus connection, and
//!    closes QMP: it gives full control of qemu, which a process parsing
//!    what network clients send should not keep.
//! 2. On that connection it calls `RegisterListener` on the first
//!    console, handing over one end of a second socket pair.
//! 3. On the second pair it serves the listener ([`listener`]), which
//!    qemu calls with each change to the screen.
//!
//! The listener copies each change into a framebuffer of the platform's
//! own ([`framebuffer`]) and reports it to a [`DamageHub`]; captures read
//! from that copy. A screen qemu shares is mapped, and rows copied out of
//! it, by [`shm`], one of the crate's three `unsafe` modules. qemu
//! reports exactly the rectangles the guest's device reports: what a
//! virtio-gpu guest flushes, and for std-vga whole scanlines of what
//! changed, polled every 30 ms. The listener also takes the guest's
//! cursor shape, when the guest has one.
//!
//! Keyboard and mouse input goes back on the display connection, to the
//! console's `Keyboard` and `Mouse` ([`input`]).
//!
//! The platform refuses to resize the guest, and has no clipboard and no
//! sound. It shows qemu's first console, and does not take GPU (`gl=on`)
//! scanouts.
//!
//! qemu's D-Bus calls run on zbus's own executor thread. A thread of the
//! platform's waits for qemu to close the display connection, which it
//! does when it exits, and then sets the [`GoneSignal`]; another sends
//! input. If attaching fails or times out, or the platform is dropped,
//! that thread lets the connections go, so qemu drops the client. A third,
//! the lag watchdog ([`watch_lag`]), replaces the listener's connection
//! when the listener falls behind, as the listener module's "Falling
//! behind" section describes; it is the only thing that changes a
//! connection after attaching.

mod framebuffer;
mod input;
mod lag;
mod listener;
mod qmp;
mod qnums;
// Unsafe code, as only this, the X11 platform's MIT-SHM mapping and the
// libpulse bindings are: the mapping of the screen qemu shares. See the
// module's documentation for why it is sound.
#[allow(unsafe_code)]
mod shm;
#[cfg(test)]
mod tests;

// pixman formats describe a pixel as a native-endian word, which the
// framebuffer reads as little-endian bytes.
#[cfg(not(target_endian = "little"))]
compile_error!("the qemu platform reads qemu's pixel formats as little-endian");

use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use qemu_display::{ConsoleProxy, KeyboardProxy, MouseProxy};
use tracing::{debug, info, warn};
use zbus::Fd;
use zbus::proxy::CacheProperties;

use super::{
    Capture, CursorReceiver, CursorSource, DamageHub, DamageSubscription, DisplayControl,
    DisplayGeometry, GoneSignal, INPUT_QUEUE_LIMIT, InputEvent, InputSink, LockState, Platform,
    RELEASE_RESERVE, Rectangle, Resize, ScreenSource, Size,
};
pub use framebuffer::{A8R8G8B8, Framebuffer, PixelFormat, Source, X8R8G8B8};
use input::{Devices, InputQueue};
use lag::{Act, Corroboration};
use listener::{LISTENER_PATH, Listener, MapListener, Shared};
use qmp::Qmp;

/// How long each step of attaching may take: a QMP reply, the D-Bus
/// handshakes, and qemu's first picture of the screen.
pub const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);

/// How long andris waits for qemu to answer a call on the display
/// connection, such as a key press: a stalled qemu would otherwise hold
/// the input thread for ever.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// How often the lag watchdog asks whether the listener is behind. Well
/// inside `BEHIND_WINDOW`, so that a window the listener spent saturated
/// is noticed within a fraction of it, and cheap: it reads one mutex.
const LAG_CHECK_INTERVAL: Duration = Duration::from_millis(250);

/// The least time between two re-registrations of the listener. Each
/// costs the guest a stall, so a listener that goes on falling behind
/// pays one stall an interval rather than one a check.
const REREGISTER_INTERVAL: Duration = Duration::from_secs(10);

/// The name the display socket is passed to qemu under.
const DISPLAY_FD_NAME: &str = "andris-dbus-display";

/// The console andris shows: qemu's first.
const CONSOLE_PATH: &str = "/org/qemu/Display1/Console_0";

/// A guest's screen, from qemu's D-Bus display.
pub struct QemuPlatform {
    shared: Arc<Shared>,
    gone_signal: GoneSignal,
    input: InputQueue,
    /// Held open for as long as the platform is.
    _connections: Connections,
    /// Keeps the platform's thread waiting on the display connection;
    /// see [`QemuPlatform::start`].
    _keep: tokio::sync::oneshot::Sender<()>,
    /// Keeps the lag watchdog running; see [`watch_lag`].
    _watchdog: Sender<()>,
}

impl QemuPlatform {
    /// Attach to the qemu whose QMP socket is at `qmp`, and wait for its
    /// first picture of the screen. Fails if qemu does not answer within
    /// [`ATTACH_TIMEOUT`] at any step, or refuses a D-Bus display client.
    pub fn connect(qmp: &Path) -> Result<Arc<Self>> {
        let path = qmp.to_path_buf();
        Self::start(move || {
            let mut qmp = Qmp::connect(&path, ATTACH_TIMEOUT)?;
            let (display, theirs) = UnixStream::pair().context("making the display socket")?;
            qmp.getfd(DISPLAY_FD_NAME, theirs.as_fd())?;
            qmp.add_dbus_display_client(DISPLAY_FD_NAME)?;
            debug!("qemu took the display socket; closing QMP");
            Ok(display)
        })
    }

    /// Attach through `display`, a socket qemu already serves its D-Bus
    /// display on, as [`QemuPlatform::connect`] does once QMP has handed
    /// qemu the other end.
    #[cfg(test)]
    fn from_display(display: UnixStream) -> Result<Arc<Self>> {
        Self::start(move || Ok(display))
    }

    /// Attach through the display socket `open` returns.
    fn start(open: impl FnOnce() -> Result<UnixStream> + Send + 'static) -> Result<Arc<Self>> {
        let shared = Arc::new(Shared::new());
        let (gone, gone_signal) = GoneSignal::new();
        let (attached_sender, attached) = std::sync::mpsc::channel();
        // Held by the platform: dropped, as it is when attaching fails
        // after the thread has handed over the connections, it tells the
        // thread to let go of its own.
        let (keep, kept) = tokio::sync::oneshot::channel::<()>();
        let thread_shared = shared.clone();
        std::thread::Builder::new()
            .name("andris-qemu".to_string())
            .spawn(
                move || match open().and_then(|display| attach(display, &thread_shared)) {
                    Err(error) => {
                        let _ = attached_sender.send(Err(error));
                    }
                    Ok(attachment) => {
                        let display = attachment.0.display.clone();
                        // Nobody waits any more: attaching timed out.
                        if attached_sender.send(Ok(attachment)).is_err() {
                            return;
                        }
                        let closed = zbus::block_on(async {
                            tokio::select! {
                                () = display.closed() => true,
                                _ = kept => false,
                            }
                        });
                        if closed {
                            // The damage hub first, so that whoever sees
                            // the signal set finds the hub gone too.
                            let why = "qemu closed its D-Bus display connection".to_string();
                            let _ = thread_shared.damage.gone(why.clone());
                            gone.set(why);
                        }
                    }
                },
            )
            .context("starting the qemu platform's thread")?;
        // Every step of attaching is bounded but the display connection's
        // D-Bus handshake, which a qemu that stops answering could hold for
        // ever.
        let (connections, devices) = match attached.recv_timeout(ATTACH_TIMEOUT * 3) {
            Ok(result) => result?,
            Err(_) => bail!(
                "qemu did not take andris's display listener within {}s",
                (ATTACH_TIMEOUT * 3).as_secs()
            ),
        };
        let size = shared.wait_for_screen(ATTACH_TIMEOUT)?;
        let input = InputQueue::start(devices, shared.clone())?;
        let (watchdog, stop) = std::sync::mpsc::channel();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("starting the qemu platform's lag watchdog's runtime")?;
        let display = connections.display.clone();
        let watched = shared.clone();
        let listener = connections.listener.clone();
        std::thread::Builder::new()
            .name("andris-qemu-lag".to_string())
            .spawn(move || watch_lag(&runtime, &display, &watched, &listener, &stop))
            .context("starting the qemu platform's lag watchdog")?;
        info!("attached to qemu's D-Bus display; the guest's screen is {size}");
        Ok(Arc::new(Self {
            shared,
            gone_signal,
            input,
            _connections: connections,
            _keep: keep,
            _watchdog: watchdog,
        }))
    }

    /// The platform's seams, sharing this attachment.
    pub fn platform(self: &Arc<Self>) -> Platform {
        Platform {
            geometry: self.clone(),
            screen: self.clone(),
            input: self.clone(),
            cursor: self.clone(),
            display_control: self.clone(),
            // No clipboard rather than one that takes text and
            // drops it: a client that is offered the capability would
            // appear to share its clipboard and never do so.
            clipboard: None,
            audio: None,
            gone: self.gone_signal.clone(),
        }
    }

    fn damage(&self) -> &DamageHub {
        &self.shared.damage
    }
}

/// The two D-Bus connections an attachment holds open: to qemu's display,
/// and the listener's.
struct Connections {
    display: zbus::Connection,
    /// The listener's connection, in a slot so that [`watch_lag`] can put
    /// a fresh one in it. The attachment holds the slot, so dropping the
    /// platform still drops whichever connection is in it, and qemu lets
    /// the listener go.
    listener: ListenerSlot,
}

/// Where the listener's connection lives: shared between the attachment
/// that holds it open and the watchdog that replaces it.
type ListenerSlot = Arc<Mutex<Option<zbus::Connection>>>;

/// Register a listener feeding `shared` with the first console on
/// `display`, and serve it. Gives up after [`ATTACH_TIMEOUT`], so it must
/// run inside a tokio runtime, for the timer.
///
/// qemu answers `RegisterListener` before it opens the listener's
/// connection, and then waits, main loop held, for the handshake that
/// building the connection makes; both interfaces are served from the
/// start, since qemu asks for the shared screen at once. Nothing bounds
/// that handshake but the timeout here, and a qemu that answered and then
/// never finished it would otherwise hold the caller for ever.
///
/// The listener is built for a fresh registration, which from here on is
/// the one whose writes `shared` applies, so that the listener being
/// replaced cannot write over the fresh one's screen. A registration
/// that fails is handed back before this returns; one that succeeds is
/// the caller's, which must [`Shared::serve_again`] what it replaced if
/// it does not put the connection in front of qemu.
async fn register(display: &zbus::Connection, shared: &Arc<Shared>) -> Result<zbus::Connection> {
    let replaced = shared.served();
    let registration = shared.serve_next();
    let registering = async {
        let console = ConsoleProxy::builder(display)
            .path(CONSOLE_PATH)
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .context("finding qemu's first console")?;
        let (listener, theirs) = UnixStream::pair().context("making the listener's socket")?;
        console
            .register_listener(Fd::from(&theirs))
            .await
            .context("registering andris's display listener with qemu")?;
        drop(theirs);
        zbus::connection::Builder::unix_stream(listener)
            .p2p()
            .serve_at(LISTENER_PATH, Listener::new(shared.clone(), registration))
            .serve_at(
                LISTENER_PATH,
                MapListener::new(shared.clone(), registration),
            )
            .build()
            .await
            .context("serving andris's display listener to qemu")
    };
    let registered = tokio::time::timeout(ATTACH_TIMEOUT, registering)
        .await
        .with_context(|| {
            format!(
                "qemu did not take andris's display listener within {}s",
                ATTACH_TIMEOUT.as_secs()
            )
        })
        .and_then(|registered| registered);
    if registered.is_err() {
        // Nothing was ever built for this registration, so the listener
        // it would have replaced is still the one qemu has: its writes
        // must be applied again, or the picture freezes.
        shared.serve_again(replaced);
    }
    registered
}

/// Re-register the listener whenever it falls behind, so that qemu lets
/// go of the display messages it queued for a listener that was not
/// draining them. Runs on a thread of its own until the platform is
/// dropped.
///
/// Registering before dropping leaves qemu with two listeners for an
/// instant rather than none, and the one being replaced goes on draining
/// the queue qemu built for it. Both feed the same `Shared`, so which of
/// them it applies the writes of is decided by registration, as the
/// listener module's "One registration at a time" describes: only the
/// fresh one's. The old connection going then takes its queue with it,
/// and the new registration brings a fresh `ScanoutMap` or `Scanout`, so
/// a copy the old listener was cancelled part way through does not leave
/// the screen half old: it is replaced whole.
///
/// Dropping the old registration's writes costs the client nothing it
/// does not get back: it is the fresh registration's whole screen that
/// replaces them, and if registering fails the old one is served again.
/// Each write asks whether its registration is the served one while
/// holding the lock it writes under, which is a lock the fresh
/// registration's first screen takes too. A write that gets past that
/// question asked it before the answer changed, and so before the fresh
/// listener existed; the fresh screen therefore lands after it and
/// replaces it whole. Nothing of a replaced registration can land on
/// top of the fresh one's screen.
///
/// A re-registration costs the guest a stall, since qemu holds its main
/// loop for that `ScanoutMap`, so [`REREGISTER_INTERVAL`] bounds how
/// often one can happen. A guest that andris simply cannot keep up with
/// therefore pays a stall every interval, for as long as it keeps that
/// up, and says so in the log each time. That is the trade this makes: a
/// brief, bounded and visible cost to andris's own client, against
/// unbounded growth in another process that no limit of andris's reaches.
///
/// A saturated window is not acted on the first time it is seen. It says
/// andris is the bottleneck, not that qemu's queue grew, so
/// [`Corroboration`] waits for a second window before re-registering:
/// that costs one more window of queueing, up to about 500 MiB on the
/// worst trace the spike measured, and spares a guest wobbling about
/// [`lag::BEHIND_PERCENT`] a stall every interval for nothing. A stalled
/// copy is acted on at once, being proof rather than a share.
///
/// A listener stuck inside one copy holds up the fresh registration too, so it is replaced only
/// once that copy ends, or not at all if it outlasts [`ATTACH_TIMEOUT`],
/// and qemu's queue grows meanwhile. Worse, if the stall is inside
/// `ScanoutMap` or `UpdateMap` it holds the mapping the fresh listener's
/// own `ScanoutMap` needs, and qemu waits for that one with its main
/// loop held: the guest is stopped, not merely queuing, until the stall
/// ends. That case is a lock andris is waiting on or a thread the host
/// took away, and the warning is there to point at it rather than at a
/// slow screen. A copy that outlives the re-registration is not
/// re-registered for again, since the next fresh listener would wait on
/// the same thing, but is warned about once an interval for as long as
/// it lasts.
fn watch_lag(
    runtime: &tokio::runtime::Runtime,
    display: &zbus::Connection,
    shared: &Arc<Shared>,
    listener: &ListenerSlot,
    stop: &Receiver<()>,
) {
    // `stop` is never sent on: it carries no message, only the platform's
    // lifetime. Its timeout is the poll interval, and its disconnection
    // -- the platform dropping the sender -- ends the watchdog at the
    // next check. A registration in flight is not interrupted by it, so
    // a platform dropped during one holds the connections, and qemu the
    // client, until it finishes or ATTACH_TIMEOUT ends it.
    let mut corroboration = Corroboration::default();
    while stop.recv_timeout(LAG_CHECK_INTERVAL) == Err(RecvTimeoutError::Timeout) {
        let verdict = shared.behind();
        let why = match corroboration.judge(verdict, Instant::now()) {
            Act::Nothing => {
                // Only a listener that is keeping up is asked whether a
                // copy of a registration since replaced is stuck in it.
                // A saturated window waiting for its second is not that,
                // and would report the stall every check rather than
                // once an interval.
                if verdict.is_none()
                    && let Some(stuck) = shared.stuck()
                {
                    warn!(
                        "andris's display listener is still stuck in one copy, after {}ms; \
                         re-registering again cannot help until it ends",
                        stuck.as_millis()
                    );
                    if stop.recv_timeout(REREGISTER_INTERVAL) != Err(RecvTimeoutError::Timeout) {
                        return;
                    }
                }
                continue;
            }
            Act::FirstWindow(why) => {
                info!(
                    "andris filled a whole window of qemu's display updates ({why}); \
                     waiting for a second window before re-registering the listener, since a \
                     guest producing at exactly the rate andris drains fills one without \
                     qemu's queue growing"
                );
                continue;
            }
            Act::Reregister(why) => why,
        };
        warn!(
            "andris is not keeping up with qemu's display updates ({why}); re-registering the \
             listener so that qemu drops what it has queued for the old one"
        );
        let replaced = shared.served();
        let registered = runtime.block_on(register(display, shared));
        // Registering can take up to ATTACH_TIMEOUT, and a platform
        // dropped meanwhile must not have a listener put back.
        if stop.try_recv() == Err(TryRecvError::Disconnected) {
            return;
        }
        match registered {
            // Putting the fresh connection in the slot drops the old one,
            // which is what frees qemu's queue. The fresh registration is
            // already the one whose writes are applied.
            Ok(fresh) => match listener.lock() {
                Ok(mut held) => {
                    *held = Some(fresh);
                    info!("re-registered andris's display listener with qemu");
                }
                Err(_) => {
                    // The fresh connection is dropped with `fresh`, so
                    // the listener in the slot is qemu's only one and
                    // must be the one written from again.
                    shared.serve_again(replaced);
                    warn!(
                        "cannot replace andris's display listener, as its slot's lock is poisoned, \
                         so qemu's queue stays"
                    );
                }
            },
            // `register` has already handed the old registration back.
            Err(error) => warn!(
                "cannot re-register andris's display listener, so qemu's queue stays: {error:#}"
            ),
        }
        // Whichever listener is serving, it is judged from the moment it
        // took over and not on the stall that brought us here, which
        // `register` or `serve_again` has just seen to. Wait out the
        // interval, so that a guest andris cannot keep up with pays one
        // stall an interval rather than one a check.
        if stop.recv_timeout(REREGISTER_INTERVAL) != Err(RecvTimeoutError::Timeout) {
            return;
        }
    }
}

/// Open qemu's D-Bus display on `display`, as the module describes, and
/// register a listener feeding `shared`. Returns the connections and the
/// console's keyboard and mouse.
fn attach(display: UnixStream, shared: &Arc<Shared>) -> Result<(Connections, Devices)> {
    // zbus brings its own executor; this runtime only drives the
    // handshakes to completion on this thread.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("starting the qemu platform's runtime")?;
    runtime.block_on(async {
        let display = zbus::connection::Builder::unix_stream(display)
            .p2p()
            .method_timeout(CALL_TIMEOUT)
            .build()
            .await
            .context("opening qemu's D-Bus display")?;
        let devices = Devices {
            keyboard: KeyboardProxy::builder(&display)
                .path(CONSOLE_PATH)
                .cache_properties(CacheProperties::No)
                .build()
                .await
                .context("finding the first console's keyboard")?,
            mouse: MouseProxy::builder(&display)
                .path(CONSOLE_PATH)
                .cache_properties(CacheProperties::No)
                .build()
                .await
                .context("finding the first console's mouse")?,
        };

        let listener = register(&display, shared).await?;
        let connections = Connections {
            display,
            listener: Arc::new(Mutex::new(Some(listener))),
        };
        anyhow::Ok((connections, devices))
    })
}

impl DisplayGeometry for QemuPlatform {
    fn size(&self) -> Result<Size> {
        self.shared.size()
    }
}

impl ScreenSource for QemuPlatform {
    fn subscribe_damage(&self) -> Result<DamageSubscription> {
        self.damage().subscribe()
    }

    fn capture(&self, rects: &[Rectangle]) -> Result<Capture> {
        match self.shared.screen()?.as_ref() {
            Some(screen) => screen.capture(rects),
            None => bail!("qemu has sent no screen"),
        }
    }

    fn capture_all(&self) -> Result<Capture> {
        match self.shared.screen()?.as_ref() {
            Some(screen) => screen.capture_all(),
            None => bail!("qemu has sent no screen"),
        }
    }
}

impl InputSink for QemuPlatform {
    fn inject(&self, event: InputEvent) -> Result<()> {
        self.input.push(event, INPUT_QUEUE_LIMIT)
    }

    fn inject_release(&self, event: InputEvent) -> Result<()> {
        self.input.push(event, INPUT_QUEUE_LIMIT + RELEASE_RESERVE)
    }

    /// The keyboard's `Modifiers`, as qemu reports them.
    fn lock_state(&self) -> Result<LockState> {
        self.input.lock_state()
    }
}

impl CursorSource for QemuPlatform {
    /// The shape from qemu's `CursorDefine` while `MouseSet` shows it.
    fn subscribe(&self) -> CursorReceiver {
        self.shared.subscribe_cursor()
    }
}

impl DisplayControl for QemuPlatform {
    fn set_size(&self, _size: Size) -> Result<Resize> {
        Ok(Resize::Refused(
            "the qemu platform does not resize the guest's screen".to_string(),
        ))
    }
}
