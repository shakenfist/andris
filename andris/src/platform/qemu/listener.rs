//! The display listener andris registers with qemu: the D-Bus objects
//! qemu calls with each change to the guest's screen.
//!
//! Two interfaces sit at `/org/qemu/Display1/Listener`:
//!
//! - [`Listener`], `org.qemu.Display1.Listener`, whose `Scanout` and
//!   `Update` carry the pixels in the message. qemu uses them when the
//!   screen cannot be shared, as for std-vga, whose screen is VRAM.
//! - [`MapListener`], `org.qemu.Display1.Listener.Unix.Map`, whose
//!   `ScanoutMap` hands over a memfd holding the whole screen, after which
//!   `UpdateMap` carries only rectangles. qemu uses it when the screen is
//!   shareable, as virtio-gpu's 2D resources are, and only for a listener
//!   whose `Interfaces` property names it.
//!
//! Both are served before qemu sees the connection: qemu calls
//! `ScanoutMap` as soon as the listener registers, and a listener that
//! cannot answer then is never offered the map again.
//!
//! Every handler copies what changed into the platform's [`Framebuffer`]
//! and reports the rectangle to the [`DamageHub`]. qemu expects no reply
//! to anything but `ScanoutMap`, which it waits for with its main loop
//! held, so a slow `ScanoutMap` stalls the guest.
//!
//! The cursor comes on the same interface: `CursorDefine` gives a shape
//! in ARGB words, and `MouseSet` shows or hides it. A guest that draws
//! its own pointer into the screen, as one on std-vga does, sends
//! neither. `MouseSet` also carries the pointer's position, which
//! andris has no use for: its clients draw the pointer where their own
//! mouse is.
//!
//! Each update is logged at debug level with the wall-clock time it
//! arrived, in microseconds since the epoch, and how long the copy took,
//! so that a trace can be lined up with qemu's own trace log, which
//! stamps events with the same clock.
//!
//! # Falling behind
//!
//! The interfaces are served with `spawn = false`, so one handler runs at
//! a time and a slow copy leaves the next message in the socket, which is
//! what makes falling behind possible at all. What qemu does about it,
//! how the handlers' copies are weighed against the clock, and what may
//! be concluded from each verdict are [`super::lag`]'s; [`Shared::behind`]
//! and [`Shared::stuck`] read that record for the platform's watchdog,
//! [`super::watch_lag`].
//!
//! # One registration at a time
//!
//! A re-registration leaves qemu with two listeners for an instant, and
//! the one being replaced goes on draining the queue qemu built for it:
//! those messages describe the screen as it was, and the fresh listener's
//! first message describes it as it is. So every listener carries the
//! [`Registration`] it was built for, and [`Shared`] applies the writes
//! of one registration only -- the one it is serving. A write from any
//! other is dropped, under whichever lock the write takes, and a copy
//! from any other is [`Lag::stuck`]'s business rather than
//! [`Lag::behind`]'s.
//!
//! Without that, a `Scanout` the old listener began after the fresh one
//! had shared a screen would take that screen away
//! ([`Listener::scanout`] replaces any shared screen with its own
//! pixels), and every `UpdateMap` after it would fail for want of one:
//! the picture would freeze until the guest changed mode, with the
//! watchdog seeing a listener that was keeping up perfectly well.

use std::os::fd::AsFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_bytes::ByteBuf;
use tokio::sync::watch;
use tracing::{debug, warn};
use zbus::Fd;
use zbus::fdo;

use super::framebuffer::{Framebuffer, PatchUpdate, PixelFormat, Source};
use super::lag::{Lag, Lagging};
use super::shm::Mapping;
use crate::platform::{CursorReceiver, CursorShape, DamageHub, Rectangle, Size};

/// Where qemu expects the listener's objects.
pub const LISTENER_PATH: &str = "/org/qemu/Display1/Listener";

/// The shared-memory interface, as the listener names it to qemu.
pub const MAP_INTERFACE: &str = "org.qemu.Display1.Listener.Unix.Map";

/// One registration of the listener with qemu, as the module's "One
/// registration at a time" section describes. Issued by
/// [`Shared::serve_next`], and carried by the [`Listener`] and
/// [`MapListener`] that registration built.
pub type Registration = u64;

/// What the listener shares with the platform's seams.
pub struct Shared {
    /// The copy of the screen; `None` until qemu sends the first one.
    screen: Mutex<Option<Framebuffer>>,
    /// Signalled when the first screen arrives.
    first_screen: Condvar,
    /// The screen qemu shared, while it shares one. Taken before
    /// `screen` when both are held.
    mapping: Mutex<Option<SharedScreen>>,
    /// The last copy that failed, so that a run of the same failure is
    /// logged once.
    last_failure: Mutex<Option<String>>,
    /// How many registrations have been issued, so that each gets a
    /// number of its own. Never reused, even by a registration that
    /// replaces a failed one.
    issued: AtomicU64,
    /// The registration whose writes are applied; `0` until the first
    /// one. An atomic rather than a field of [`Lag`], because a write
    /// checks it while holding `screen`, `mapping` or `cursor`, and
    /// `lag` must never be taken under one of those.
    served: AtomicU64,
    pub damage: DamageHub,
    /// What the screen handlers have been doing lately, for the lag
    /// watchdog. Always taken on its own, never while `screen` or
    /// `mapping` is held, so that the watchdog can read it while a
    /// handler is stalled on one of those -- which is the case it is
    /// there to notice.
    lag: Mutex<Lag>,
    /// The guest's cursor as qemu last described it.
    cursor: Mutex<Cursor>,
    /// The cursor as the platform reports it: the shape while qemu shows
    /// it, otherwise `None`.
    cursor_shapes: watch::Sender<Option<Arc<CursorShape>>>,
}

/// A screen qemu shared with `ScanoutMap`, and how it described it.
struct SharedScreen {
    mapping: Mapping,
    size: Size,
    format: u32,
}

/// What a scanout did to the platform's screen, and so what the damage
/// hub is told once the screen's lock is free.
enum Scanout {
    /// A full-screen update of the screen already held, carrying the
    /// tiles of it whose pixels differed.
    Updated(Vec<Rectangle>),
    /// A screen of a size the platform did not hold, or the first one.
    /// There are no old pixels to compare against, and nothing on the
    /// old grid worth keeping.
    Fresh,
}

/// Marks the listener busy for as long as it lives: one screen handler's
/// work, from its start to the end of its scope.
///
/// A guard rather than a pair of calls because a handler can leave early
/// -- `Update` does, for a rectangle wholly off the screen -- and a
/// listener left marked busy for ever would re-register on the next
/// watchdog tick.
struct Busy<'a> {
    shared: &'a Shared,
    registration: Registration,
    started: Instant,
}

impl Busy<'_> {
    /// How long this copy has been running.
    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        if let Ok(mut lag) = self.shared.lag.lock() {
            lag.finished(self.registration, self.started, Instant::now());
        }
    }
}

/// The guest's cursor: the shape qemu last defined, and whether qemu
/// shows it. Shown until qemu says otherwise.
struct Cursor {
    shape: Option<Arc<CursorShape>>,
    visible: bool,
}

impl Shared {
    pub fn new() -> Self {
        Self {
            screen: Mutex::new(None),
            first_screen: Condvar::new(),
            mapping: Mutex::new(None),
            last_failure: Mutex::new(None),
            // The hub learns the real size with the first screen, before
            // anything can subscribe.
            damage: DamageHub::new(Size {
                width: 1,
                height: 1,
            }),
            // No registration yet, and none is ever numbered 0, so
            // nothing can write until `serve_next` issues the first.
            issued: AtomicU64::new(0),
            served: AtomicU64::new(0),
            lag: Mutex::new(Lag::new(0, Instant::now())),
            cursor: Mutex::new(Cursor {
                shape: None,
                visible: true,
            }),
            cursor_shapes: watch::channel(None).0,
        }
    }

    /// Mark the listener busy with one screen handler's copy until the
    /// guard is dropped.
    fn busy(&self, registration: Registration) -> Busy<'_> {
        let started = Instant::now();
        if let Ok(mut lag) = self.lag.lock() {
            lag.started(registration, started);
        }
        Busy {
            shared: self,
            registration,
            started,
        }
    }

    /// Serve a fresh registration: give it a number of its own, make its
    /// writes the ones that are applied, and start [`Lag`]'s record
    /// afresh so that it is judged on its own copies alone.
    ///
    /// Called while the fresh listener is being built, so before qemu
    /// can call it: nothing of the registration being replaced can be
    /// taken for the fresh one's, and nothing of the fresh one's for the
    /// replaced one's. The replaced registration goes on running until
    /// its connection is dropped, with its writes dropped meanwhile; if
    /// registering fails, [`Shared::serve_again`] puts it back, since it
    /// is then still the only listener qemu has.
    pub fn serve_next(&self) -> Registration {
        let next = self.issued.fetch_add(1, Ordering::Relaxed) + 1;
        self.serve_again(next);
        next
    }

    /// Apply `registration`'s writes again, and judge the listener from
    /// here on: for a registration that has been issued but could not be
    /// put in front of qemu.
    pub fn serve_again(&self, registration: Registration) {
        self.served.store(registration, Ordering::Release);
        if let Ok(mut lag) = self.lag.lock() {
            lag.begin(registration, Instant::now());
        }
    }

    /// The registration whose writes are applied.
    pub fn served(&self) -> Registration {
        self.served.load(Ordering::Acquire)
    }

    /// Whether `registration`'s writes are still applied. Each write
    /// asks under the lock it takes, so that one from a registration
    /// that has been replaced cannot land between the fresh one's; see
    /// the module's "One registration at a time".
    fn serves(&self, registration: Registration) -> bool {
        self.served() == registration
    }

    /// Why the listener is behind, or `None` if it is keeping up. See
    /// [`Lag::behind`]; a poisoned lock reads as keeping up, since a
    /// re-registration would not mend it.
    pub fn behind(&self) -> Option<Lagging> {
        self.lag.lock().ok()?.behind(Instant::now())
    }

    /// How long a copy of a registration that has been replaced has been
    /// stuck, if one has. See [`Lag::stuck`]; a poisoned lock reads as
    /// none.
    pub fn stuck(&self) -> Option<Duration> {
        self.lag.lock().ok()?.stuck(Instant::now())
    }

    /// The screen's size. Fails if qemu has sent no screen yet.
    pub fn size(&self) -> Result<Size> {
        self.screen()?
            .as_ref()
            .map(Framebuffer::size)
            .ok_or_else(|| anyhow!("qemu has sent no screen"))
    }

    /// A receiver of the cursor as the platform reports it.
    pub fn subscribe_cursor(&self) -> CursorReceiver {
        self.cursor_shapes.subscribe()
    }

    /// Change the cursor with `change`, and report the result if what
    /// clients should see changed. A change from a registration that has
    /// been replaced is dropped, as every other write is.
    fn set_cursor(
        &self,
        registration: Registration,
        change: impl FnOnce(&mut Cursor),
    ) -> Result<()> {
        let mut cursor = self
            .cursor
            .lock()
            .map_err(|_| anyhow!("the qemu cursor's lock is poisoned"))?;
        if !self.serves(registration) {
            return Ok(());
        }
        change(&mut cursor);
        let shown = cursor.shape.clone().filter(|_| cursor.visible);
        // MouseSet comes with every move of the guest's pointer, so the
        // shape is compared by identity, not pixel by pixel; a define
        // makes a new one.
        self.cursor_shapes
            .send_if_modified(|reported| match (reported.as_ref(), shown.as_ref()) {
                (None, None) => false,
                (Some(old), Some(new)) if Arc::ptr_eq(old, new) => false,
                _ => {
                    *reported = shown;
                    true
                }
            });
        Ok(())
    }

    /// The screen, locked.
    pub fn screen(&self) -> Result<MutexGuard<'_, Option<Framebuffer>>> {
        self.screen
            .lock()
            .map_err(|_| anyhow!("the qemu screen's lock is poisoned"))
    }

    /// Wait up to `timeout` for qemu's first screen, and return its size.
    pub fn wait_for_screen(&self, timeout: Duration) -> Result<Size> {
        let screen = self.screen()?;
        let (screen, _) = self
            .first_screen
            .wait_timeout_while(screen, timeout, |screen| screen.is_none())
            .map_err(|_| anyhow!("the qemu screen's lock is poisoned"))?;
        match screen.as_ref() {
            Some(screen) => Ok(screen.size()),
            None => bail!(
                "qemu sent no picture of the guest's screen within {}s of andris registering",
                timeout.as_secs()
            ),
        }
    }

    fn mapping(&self) -> Result<MutexGuard<'_, Option<SharedScreen>>> {
        self.mapping
            .lock()
            .map_err(|_| anyhow!("the qemu mapping's lock is poisoned"))
    }

    /// Stop reading from the screen qemu shared, which `Scanout`'s
    /// pixels in the message replace.
    ///
    /// Asked under the mapping's lock, so that a `Scanout` of a
    /// registration that has been replaced cannot take the screen the
    /// fresh registration shared: that would leave every `UpdateMap`
    /// after it with no screen to read, and the picture frozen.
    fn unshare(&self, registration: Registration) -> Result<()> {
        let mut mapping = self.mapping()?;
        if self.serves(registration) {
            *mapping = None;
        }
        Ok(())
    }

    /// Make the screen `size`, from `source`, and report it all damaged.
    ///
    /// A scanout of the size the screen already is is a full-screen
    /// patch of it, so it goes through the copy that diffs: qemu pushes
    /// the whole surface this way whenever it cannot share the screen,
    /// and a guest doing that over a picture that stands still would
    /// otherwise count every tile as changing at the rate it pushes. A
    /// scanout that resizes, and the first one of all, replace the
    /// screen instead: there is nothing to compare them against, and
    /// nothing counts as change -- a desktop arriving has not changed,
    /// any more than a fresh subscription's pending damage has.
    ///
    /// A screen from a registration that has been replaced is dropped,
    /// as every other write is.
    fn replace(&self, registration: Registration, size: Size, source: Source<'_>) -> Result<()> {
        let scanout = {
            let mut screen = self.screen()?;
            if !self.serves(registration) {
                return Ok(());
            }
            match screen.as_mut() {
                Some(held) if held.size() == size => {
                    // The whole screen, so its top left pixel is the
                    // source's own.
                    let update = held.update_from_patch(Rectangle::full(size), source, (0, 0))?;
                    Scanout::Updated(update.map(|update| update.changed).unwrap_or_default())
                }
                Some(held) => {
                    held.replace(size, source)?;
                    Scanout::Fresh
                }
                None => {
                    *screen = Some(Framebuffer::from_source(size, source)?);
                    self.first_screen.notify_all();
                    Scanout::Fresh
                }
            }
        };
        match scanout {
            Scanout::Updated(changed) => self
                .damage
                .damage_with_changed(&[Rectangle::full(size)], &changed),
            // Which also tells the hub the size, so a first screen must
            // come this way however small the hub started.
            Scanout::Fresh => self.damage.resize(size),
        }
    }

    /// Copy `rect` with `copy`, and report what of it lies on the screen
    /// as damage, counting as change only the tiles of it whose pixels
    /// the copy found different. An update from a registration that has
    /// been replaced is dropped, as every other write is.
    fn update(
        &self,
        registration: Registration,
        rect: Rectangle,
        copy: impl FnOnce(&mut Framebuffer) -> Result<Option<PatchUpdate>>,
    ) -> Result<()> {
        let updated = {
            let mut screen = self.screen()?;
            if !self.serves(registration) {
                return Ok(());
            }
            let Some(screen) = screen.as_mut() else {
                bail!("qemu sent an update of {rect} before any screen");
            };
            copy(screen)?
        };
        match updated {
            // The whole rectangle is damaged however little of it
            // changed. Narrowing that to the diff would put the diff on
            // the path that decides whether pixels reach a client, where
            // a mistake leaves a stale picture with nothing to correct
            // it; here it can only mis-count how busy the desktop is.
            Some(update) => self
                .damage
                .damage_with_changed(&[update.damaged], &update.changed),
            None => Ok(()),
        }
    }

    /// Log `result`'s failure as a warning, unless it is the one logged
    /// last; a success clears that.
    fn report(&self, what: &str, result: Result<()>) {
        let Ok(mut last) = self.last_failure.lock() else {
            return;
        };
        match result {
            Ok(()) => *last = None,
            Err(error) => {
                let message = format!("{error:#}");
                if last.as_deref() != Some(message.as_str()) {
                    warn!("cannot apply qemu's {what}, so the picture may be stale: {message}");
                    *last = Some(message);
                }
            }
        }
    }
}

/// A rectangle from qemu's signed coordinates, or `None` if it has no
/// pixels at non-negative coordinates. Negative parts are cut off.
fn rectangle(x: i32, y: i32, w: i32, h: i32) -> Option<Rectangle> {
    let (right, bottom) = (i64::from(x) + i64::from(w), i64::from(y) + i64::from(h));
    let (x, y) = (x.max(0), y.max(0));
    if right <= i64::from(x) || bottom <= i64::from(y) {
        return None;
    }
    let width = u32::try_from(right - i64::from(x)).ok()?;
    let height = u32::try_from(bottom - i64::from(y)).ok()?;
    Some(Rectangle::new(x as u32, y as u32, width, height))
}

/// The cursor qemu's `CursorDefine` describes: `width` x `height` with
/// its hot spot at (`hot_x`, `hot_y`), and `data` holding each pixel as a
/// 32-bit ARGB word in qemu's byte order, which is this host's.
fn cursor_shape(
    width: i32,
    height: i32,
    hot_x: i32,
    hot_y: i32,
    data: &[u8],
) -> Result<CursorShape> {
    let side = |value: i32, what: &str| {
        u16::try_from(value).with_context(|| format!("qemu sent a cursor {what} of {value}"))
    };
    let (width, height) = (side(width, "width")?, side(height, "height")?);
    let (hot_x, hot_y) = (side(hot_x, "hot spot x")?, side(hot_y, "hot spot y")?);
    let pixels = usize::from(width) * usize::from(height);
    ensure!(
        data.len() == pixels * 4,
        "qemu sent {} bytes for a {width}x{height} cursor, not {}",
        data.len(),
        pixels * 4
    );
    let argb = data
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| u32::from_ne_bytes(*word))
        .collect();
    CursorShape::new(width, height, hot_x, hot_y, argb)
}

/// Now, on the wall clock, in microseconds since the epoch: the clock
/// qemu's trace log stamps events with.
fn wall_clock_us() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_micros())
}

/// `org.qemu.Display1.Listener`: pixels in the message.
pub struct Listener {
    shared: Arc<Shared>,
    /// The registration this listener was built for; see the module's
    /// "One registration at a time".
    registration: Registration,
}

impl Listener {
    pub fn new(shared: Arc<Shared>, registration: Registration) -> Self {
        Self {
            shared,
            registration,
        }
    }
}

#[zbus::interface(name = "org.qemu.Display1.Listener", spawn = false)]
impl Listener {
    /// The whole screen, which replaces any screen qemu shared.
    async fn scanout(&mut self, width: u32, height: u32, stride: u32, format: u32, data: ByteBuf) {
        let received = wall_clock_us();
        let busy = self.shared.busy(self.registration);
        let result = self.shared.unshare(self.registration).and_then(|()| {
            self.shared.replace(
                self.registration,
                Size { width, height },
                Source {
                    data: &data,
                    stride: stride as usize,
                    format,
                },
            )
        });
        debug!(
            kind = "Scanout",
            width,
            height,
            stride,
            format = format_args!("{format:#010x}"),
            received_us = received,
            copy_us = busy.elapsed().as_micros(),
            "qemu screen"
        );
        self.shared.report("Scanout", result);
    }

    /// One rectangle of the screen, its pixels starting at its top left.
    #[allow(clippy::too_many_arguments)]
    async fn update(
        &mut self,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        stride: u32,
        format: u32,
        data: ByteBuf,
    ) {
        let received = wall_clock_us();
        let busy = self.shared.busy(self.registration);
        let Some(rect) = rectangle(x, y, w, h) else {
            return;
        };
        // The pixels start at qemu's corner, which a negative coordinate
        // put off the screen: the first on it is this far in.
        let origin = (
            (i64::from(rect.x) - i64::from(x)) as u32,
            (i64::from(rect.y) - i64::from(y)) as u32,
        );
        let result = self.shared.update(self.registration, rect, |screen| {
            screen.update_from_patch(
                rect,
                Source {
                    data: &data,
                    stride: stride as usize,
                    format,
                },
                origin,
            )
        });
        debug!(
            kind = "Update",
            x,
            y,
            w,
            h,
            bytes = data.len(),
            received_us = received,
            copy_us = busy.elapsed().as_micros(),
            "qemu update"
        );
        self.shared.report("Update", result);
    }

    /// The guest turned its screen off. The last picture stays.
    async fn disable(&mut self) {
        debug!("qemu disabled the guest's screen; the last picture stays");
    }

    /// The guest's cursor took a new shape.
    async fn cursor_define(
        &mut self,
        width: i32,
        height: i32,
        hot_x: i32,
        hot_y: i32,
        data: ByteBuf,
    ) {
        debug!(width, height, hot_x, hot_y, "qemu cursor shape");
        let result = cursor_shape(width, height, hot_x, hot_y, &data).and_then(|shape| {
            let shape = Arc::new(shape);
            self.shared
                .set_cursor(self.registration, |cursor| cursor.shape = Some(shape))
        });
        // Only a failure is reported: a success would clear a failing
        // screen update's warning, and log it again at its next failure.
        if result.is_err() {
            self.shared.report("CursorDefine", result);
        }
    }

    /// The guest's pointer moved to (`x`, `y`), and is shown unless `on`
    /// is 0. Only whether it is shown matters to andris.
    async fn mouse_set(&mut self, _x: i32, _y: i32, on: i32) {
        let result = self
            .shared
            .set_cursor(self.registration, |cursor| cursor.visible = on != 0);
        if result.is_err() {
            self.shared.report("MouseSet", result);
        }
    }

    /// The optional interfaces this listener implements, which qemu reads
    /// once, when the listener registers.
    #[zbus(property)]
    fn interfaces(&self) -> Vec<String> {
        vec![MAP_INTERFACE.to_string()]
    }
}

/// `org.qemu.Display1.Listener.Unix.Map`: the screen in shared memory.
pub struct MapListener {
    shared: Arc<Shared>,
    /// The registration this listener was built for; see the module's
    /// "One registration at a time".
    registration: Registration,
}

impl MapListener {
    pub fn new(shared: Arc<Shared>, registration: Registration) -> Self {
        Self {
            shared,
            registration,
        }
    }
}

#[zbus::interface(name = "org.qemu.Display1.Listener.Unix.Map", spawn = false)]
impl MapListener {
    /// qemu shares the screen: `fd` holds it from `offset` on. qemu waits
    /// for this to return, with its main loop held. Failing, as andris
    /// does for a screen it cannot map or refuses, makes qemu stop
    /// offering this listener the shared screen: it sends the update it
    /// was making, and every later one, as pixels in the message.
    async fn scanout_map(
        &mut self,
        fd: Fd<'_>,
        offset: u32,
        width: u32,
        height: u32,
        stride: u32,
        format: u32,
    ) -> fdo::Result<()> {
        let received = wall_clock_us();
        let busy = self.shared.busy(self.registration);
        let size = Size { width, height };
        // A screen andris refuses is not kept, so that no update is read
        // from it against another screen's geometry.
        let result = self.shared.mapping().and_then(|mut shared| {
            // A screen shared with a registration that has been replaced
            // is not the screen qemu is showing the fresh one, so it is
            // neither kept nor allowed to clear what is.
            if !self.shared.serves(self.registration) {
                return Ok(());
            }
            *shared = None;
            let fd = fd
                .as_fd()
                .try_clone_to_owned()
                .context("cannot keep the screen's fd")?;
            let mapping = Mapping::new(fd, offset, height, stride)?;
            let rows = mapping
                .rows(0, height as usize, 0, stride as usize)
                .context("the screen lies outside its mapping")?;
            self.shared.replace(
                self.registration,
                size,
                Source {
                    data: &rows,
                    stride: stride as usize,
                    format,
                },
            )?;
            *shared = Some(SharedScreen {
                mapping,
                size,
                format,
            });
            Ok(())
        });
        debug!(
            kind = "ScanoutMap",
            width,
            height,
            stride,
            offset,
            format = format_args!("{format:#010x}"),
            received_us = received,
            copy_us = busy.elapsed().as_micros(),
            "qemu screen"
        );
        let refusal = result
            .as_ref()
            .err()
            .map(|error| fdo::Error::Failed(format!("{error:#}")));
        self.shared.report("ScanoutMap", result);
        match refusal {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// A rectangle of the shared screen changed.
    async fn update_map(&mut self, x: i32, y: i32, w: i32, h: i32) -> fdo::Result<()> {
        let received = wall_clock_us();
        let busy = self.shared.busy(self.registration);
        let Some(rect) = rectangle(x, y, w, h) else {
            return Ok(());
        };
        let result = self.shared.mapping().and_then(|shared| {
            // An update of a registration that has been replaced
            // describes the screen as it was, not as the fresh
            // registration has just shared it. `Shared::update` is what
            // keeps it off the screen, under the lock it writes there
            // under; asking here as well is not that guard but an early
            // exit, so that a replaced registration does not copy a
            // screen it does not own, nor report a failure for a
            // rectangle measured against the wrong one.
            if !self.shared.serves(self.registration) {
                return Ok(());
            }
            let Some(shared) = shared.as_ref() else {
                bail!("qemu sent UpdateMap with no screen shared");
            };
            let Some(rect) = rect.clip(shared.size) else {
                return Ok(());
            };
            // Only the rectangle's span of each of its rows is copied out
            // of the shared screen, and converted from that copy.
            let bytes = PixelFormat::from_pixman(shared.format)?.bytes_per_pixel();
            let span = rect.width as usize * bytes;
            let rows = shared
                .mapping
                .rows(
                    rect.y as usize,
                    rect.height as usize,
                    rect.x as usize * bytes,
                    span,
                )
                .with_context(|| format!("{rect} lies outside the shared screen"))?;
            self.shared.update(self.registration, rect, |screen| {
                screen.update_from_patch(
                    rect,
                    Source {
                        data: &rows,
                        stride: span,
                        format: shared.format,
                    },
                    (0, 0),
                )
            })
        });
        debug!(
            kind = "UpdateMap",
            x,
            y,
            w,
            h,
            received_us = received,
            copy_us = busy.elapsed().as_micros(),
            "qemu update"
        );
        self.shared.report("UpdateMap", result);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::TILE;

    /// The screen the listener tests share: small, and wide enough for a
    /// pixel's x to be told from its y.
    const SCREEN: Size = Size {
        width: 4,
        height: 2,
    };

    /// A screen of two tiles side by side, for the tests that need a
    /// scanout's diff to tell one tile from another.
    const TILES: Size = Size {
        width: 2 * TILE,
        height: TILE,
    };

    #[test]
    fn cursors_take_qemus_argb_words() {
        let words = [0xff00_00ffu32, 0x8012_3456, 0, 0x0102_0304];
        let data: Vec<u8> = words.iter().flat_map(|word| word.to_ne_bytes()).collect();
        let shape = cursor_shape(2, 2, 1, 1, &data).unwrap();
        assert_eq!(
            (shape.width(), shape.height(), shape.hot_x(), shape.hot_y()),
            (2, 2, 1, 1)
        );
        assert_eq!(shape.argb(), words);

        let refused = |width, height, hot_x, hot_y, data: &[u8]| {
            format!(
                "{:#}",
                cursor_shape(width, height, hot_x, hot_y, data).unwrap_err()
            )
        };
        assert!(refused(2, 2, 0, 0, &data[..12]).contains("12 bytes for a 2x2 cursor, not 16"));
        assert!(refused(2, 2, 0, 0, &[data.clone(), vec![0; 4]].concat()).contains("20 bytes"));
        assert!(refused(-2, 2, 0, 0, &data).contains("width of -2"));
        assert!(refused(2, 70_000, 0, 0, &data).contains("height of 70000"));
        assert!(refused(2, 2, -1, 0, &data).contains("hot spot x of -1"));
        assert!(refused(2, 2, 0, 2, &data).contains("hot spot"));
        assert!(refused(0, 0, 0, 0, &[]).contains("no pixels"));
    }

    /// A `SCREEN`-sized screen's pixels, each one's blue byte its x, its
    /// green byte its y, and its red byte `generation`, with the unused
    /// byte set, as a real scanout's is and andris clears.
    fn painted(generation: u8) -> Vec<u8> {
        (0..SCREEN.height)
            .flat_map(|y| (0..SCREEN.width).flat_map(move |x| [x as u8, y as u8, generation, 0xee]))
            .collect()
    }

    /// Pixel (`x`, `y`) of the screen the listener keeps.
    fn pixel(shared: &Shared, x: u32, y: u32) -> [u8; 4] {
        let screen = shared.screen().unwrap();
        let whole = screen
            .as_ref()
            .expect("no screen")
            .capture_all()
            .unwrap()
            .into_whole()
            .unwrap();
        let row = whole.row(y).unwrap();
        row[x as usize * 4..x as usize * 4 + 4].try_into().unwrap()
    }

    /// What pixel (`x`, `y`) of a screen painted with `generation`
    /// should read as once andris has copied it.
    fn shows(x: u32, y: u32, generation: u8) -> [u8; 4] {
        [x as u8, y as u8, generation, 0]
    }

    /// A file holding a `SCREEN`-sized screen painted with `generation`,
    /// for qemu to share.
    fn shareable(generation: u8) -> std::fs::File {
        use std::os::unix::fs::FileExt;

        let file = tempfile::tempfile().unwrap();
        file.write_all_at(&painted(generation), 0).unwrap();
        file
    }

    /// A listener qemu has outrun goes on draining the queue qemu built
    /// for it while the fresh listener is being registered, so a handler
    /// of its can run after the fresh one has shared a screen. Nothing
    /// it writes then is applied: its `Scanout` would otherwise take the
    /// screen qemu shared with the fresh listener, leaving every
    /// `UpdateMap` after it with nothing to read and the picture frozen
    /// until the guest changed mode -- with the watchdog seeing a
    /// listener that was keeping up perfectly well.
    #[tokio::test]
    async fn a_replaced_registrations_writes_are_not_applied() {
        let shared = Arc::new(Shared::new());
        let stride = SCREEN.width * 4;
        let (w, h) = (SCREEN.width as i32, SCREEN.height as i32);

        // The first registration, and the screen qemu shares with it.
        let first = shared.serve_next();
        let mut old = Listener::new(shared.clone(), first);
        let mut old_map = MapListener::new(shared.clone(), first);
        let screen = shareable(1);
        old_map
            .scanout_map(
                Fd::from(&screen),
                0,
                SCREEN.width,
                SCREEN.height,
                stride,
                super::super::X8R8G8B8,
            )
            .await
            .unwrap();
        assert_eq!(pixel(&shared, 3, 1), shows(3, 1, 1));
        let cursor = shared.subscribe_cursor();
        assert!(cursor.borrow().is_none());

        // The watchdog registers a fresh listener, which shares a screen
        // of its own. The old connection is still there: andris drops it
        // only once the fresh one is in its slot.
        let second = shared.serve_next();
        let mut fresh = Listener::new(shared.clone(), second);
        let mut fresh_map = MapListener::new(shared.clone(), second);
        let theirs = shareable(9);
        fresh_map
            .scanout_map(
                Fd::from(&theirs),
                0,
                SCREEN.width,
                SCREEN.height,
                stride,
                super::super::X8R8G8B8,
            )
            .await
            .unwrap();
        assert_eq!(pixel(&shared, 3, 1), shows(3, 1, 9));

        // The guest draws again, so what qemu shared with the fresh
        // listener no longer matches the copy andris took from it. An
        // `UpdateMap` of the replaced registration must not be what
        // closes that gap: it describes the screen as it was, and
        // crediting it would leave the record of what andris has copied
        // and what the client has been sent disagreeing with each other.
        use std::os::unix::fs::FileExt;
        theirs.write_all_at(&painted(7), 0).unwrap();

        // Now the old registration's queue drains into its handlers: its
        // whole screen in a message, which also unshares the screen qemu
        // shared; a rectangle with its own stale pixels; an update of a
        // screen it no longer owns; a shared screen of its own; and a
        // cursor. None of them changes anything.
        old.scanout(
            SCREEN.width,
            SCREEN.height,
            stride,
            super::super::X8R8G8B8,
            ByteBuf::from(painted(5)),
        )
        .await;
        old.update(
            0,
            0,
            w,
            h,
            stride,
            super::super::X8R8G8B8,
            ByteBuf::from(painted(5)),
        )
        .await;
        old_map.update_map(0, 0, w, h).await.unwrap();
        old_map
            .scanout_map(
                Fd::from(&screen),
                0,
                SCREEN.width,
                SCREEN.height,
                stride,
                super::super::X8R8G8B8,
            )
            .await
            .unwrap();
        old.cursor_define(2, 2, 0, 0, ByteBuf::from(vec![0x11; 16]))
            .await;
        assert_eq!(pixel(&shared, 3, 1), shows(3, 1, 9));
        assert!(
            cursor.borrow().is_none(),
            "a replaced registration's cursor was taken"
        );

        // And the fresh registration still has the screen qemu shared
        // with it to read its updates from, which is what that `Scanout`
        // would have taken away, and its own `UpdateMap` is what brings
        // the new drawing in.
        fresh_map.update_map(0, 0, w, h).await.unwrap();
        assert_eq!(pixel(&shared, 3, 1), shows(3, 1, 7));
        fresh
            .cursor_define(2, 2, 0, 0, ByteBuf::from(vec![0x22; 16]))
            .await;
        assert!(cursor.borrow().is_some());
    }

    /// A `TILES`-sized screen as qemu sends it: pixel (x, y) is BGRX
    /// (x, y, 1, 0xee), with the blue byte of each of `points` bumped so
    /// that the pixel differs without moving to another tile.
    fn surface(points: &[(usize, usize)]) -> Vec<u8> {
        let mut data: Vec<u8> = (0..TILES.height)
            .flat_map(|y| (0..TILES.width).flat_map(move |x| [x as u8, y as u8, 1, 0xee]))
            .collect();
        for &(x, y) in points {
            data[y * TILES.width as usize * 4 + x * 4] ^= 0x80;
        }
        data
    }

    /// `data`, a `TILES` screen as qemu sends it, as andris holds it:
    /// the unused byte cleared. Worked out without either copy path, so
    /// that it is an expectation rather than a restatement.
    fn held(data: &[u8]) -> Vec<u8> {
        data.as_chunks::<4>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 0])
            .collect()
    }

    /// Push `data` as the whole surface, as qemu does for a guest whose
    /// screen it cannot share.
    async fn push(listener: &mut Listener, data: &[u8]) {
        listener
            .scanout(
                TILES.width,
                TILES.height,
                TILES.width * 4,
                super::super::X8R8G8B8,
                ByteBuf::from(data.to_vec()),
            )
            .await;
    }

    /// Every pixel of the screen the listener keeps.
    fn screen_bytes(shared: &Shared) -> Vec<u8> {
        let screen = shared.screen().unwrap();
        let screen = screen.as_ref().expect("no screen");
        let whole = screen.capture_all().unwrap().into_whole().unwrap();
        let mut out = Vec::new();
        for y in 0..screen.size().height {
            out.extend_from_slice(whole.row(y).unwrap());
        }
        out
    }

    /// `Scanout` carries the whole surface, and qemu uses it for every
    /// frame of a guest whose screen it cannot share. A guest pushing
    /// the same picture again must not make the desktop look busy, so a
    /// scanout that does not resize goes through the diffing copy -- and
    /// must leave the same pixels as rebuilding the screen would.
    #[tokio::test]
    async fn a_same_size_scanout_is_diffed_against_the_screen_it_replaces() {
        let shared = Arc::new(Shared::new());
        let registration = shared.serve_next();
        let mut listener = Listener::new(shared.clone(), registration);

        let first = surface(&[]);
        push(&mut listener, &first).await;
        assert_eq!(screen_bytes(&shared), held(&first), "the first screen");
        let subscription = shared.damage.subscribe().unwrap();
        subscription.take().unwrap();
        assert!(
            subscription.take_changes().unwrap().is_empty(),
            "the desktop arriving is not the desktop changing"
        );

        // qemu pushes the same surface again.
        push(&mut listener, &first).await;
        assert_eq!(
            subscription.take().unwrap().tile_count(),
            2,
            "the whole screen must still be captured"
        );
        assert!(
            subscription.take_changes().unwrap().is_empty(),
            "a repeated frame was counted as change"
        );
        assert_eq!(
            screen_bytes(&shared),
            held(&first),
            "the diffed copy left other pixels than a rebuilt screen would"
        );

        // And one that differs in its right-hand tile alone.
        let second = surface(&[(100, 10)]);
        push(&mut listener, &second).await;
        assert_eq!(subscription.take().unwrap().tile_count(), 2);
        let changes = subscription.take_changes().unwrap();
        assert_eq!(changes.len(), 1);
        assert!(
            changes[0].region.contains_tile(1, 0),
            "the tile that differs"
        );
        assert!(
            !changes[0].region.contains_tile(0, 0),
            "a tile whose pixels were pushed again unchanged"
        );
        assert_eq!(
            screen_bytes(&shared),
            held(&second),
            "the diffed copy left other pixels than a rebuilt screen would"
        );
    }

    /// What the guest's device flushed is not what the guest drew
    /// differently, so an update can hold exactly the pixels already on
    /// the screen. The rectangle is reported damaged either way, because
    /// damage is what decides whether pixels reach a client; only the
    /// count of how busy the desktop is follows the diff.
    #[tokio::test]
    async fn an_update_of_the_pixels_already_there_damages_without_changing() {
        let shared = Arc::new(Shared::new());
        let registration = shared.serve_next();
        let mut map = MapListener::new(shared.clone(), registration);
        let screen = shareable(1);
        let (w, h) = (SCREEN.width as i32, SCREEN.height as i32);
        map.scanout_map(
            Fd::from(&screen),
            0,
            SCREEN.width,
            SCREEN.height,
            SCREEN.width * 4,
            super::super::X8R8G8B8,
        )
        .await
        .unwrap();
        let subscription = shared.damage.subscribe().unwrap();
        subscription.take().unwrap();
        assert!(subscription.take_changes().unwrap().is_empty());

        // The guest flushed an area it had redrawn with the pixels
        // already in it.
        map.update_map(0, 0, w, h).await.unwrap();
        assert!(
            !subscription.take().unwrap().is_empty(),
            "the rectangle must still be captured"
        );
        assert!(
            subscription.take_changes().unwrap().is_empty(),
            "a flush that changed no pixel was counted as change"
        );

        // And the guest drawing something is counted.
        use std::os::unix::fs::FileExt;
        screen.write_all_at(&painted(2), 0).unwrap();
        map.update_map(0, 0, w, h).await.unwrap();
        assert!(!subscription.take().unwrap().is_empty());
        assert_eq!(subscription.take_changes().unwrap().len(), 1);
    }

    #[test]
    fn rectangles_lose_their_negative_parts() {
        assert_eq!(rectangle(1, 2, 3, 4), Some(Rectangle::new(1, 2, 3, 4)));
        assert_eq!(rectangle(-1, -2, 3, 4), Some(Rectangle::new(0, 0, 2, 2)));
        assert_eq!(rectangle(-3, 0, 3, 4), None);
        assert_eq!(rectangle(0, 0, 0, 4), None);
        assert_eq!(rectangle(0, 0, -5, 4), None);
        assert_eq!(
            rectangle(i32::MAX, 0, i32::MAX, 1),
            Some(Rectangle::new(i32::MAX as u32, 0, i32::MAX as u32, 1))
        );
    }
}
