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
//! a time and a slow copy leaves the next message in the socket. qemu
//! does not wait for it: it queues display messages to a listener that is
//! not draining them, in its own memory and **without bound**, at 184 to
//! 262 MiB/s for a page-flipping guest. None of andris's limits apply to
//! that memory, and it is not andris that the host kills for it.
//!
//! So [`Lag`] watches what the handlers do, and the platform's watchdog
//! re-registers the listener when they fall behind; see
//! [`super::watch_lag`]. The measure is the share of recent wall-clock
//! time the listener spent copying, counting a copy still running:
//!
//! - A single copy running for [`STALLED`] means the listener is plainly
//!   not draining, whatever the rate behind it.
//! - Copies filling at least [`BEHIND_PERCENT`] of [`BEHIND_WINDOW`] mean
//!   it never once caught up over that window, so qemu had another
//!   message waiting at every instant in it.
//!
//! Saturation is not by itself proof that qemu's queue grew: a guest
//! producing at exactly the rate andris drains holds it steady. What it
//! does establish is that andris is the bottleneck, and therefore that
//! anything more the guest produces can only queue. That is the signal
//! available from inside andris -- qemu's messages carry no timestamp of
//! their own, and the queue is on qemu's side of the socket -- and it is
//! why [`BEHIND_PERCENT`] is set near saturation rather than at a level
//! that merely means busy.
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

use std::collections::VecDeque;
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

use super::framebuffer::{Framebuffer, PixelFormat, Source};
use super::shm::Mapping;
use crate::platform::{CursorReceiver, CursorShape, DamageHub, Rectangle, Size};

/// Where qemu expects the listener's objects.
pub const LISTENER_PATH: &str = "/org/qemu/Display1/Listener";

/// The shared-memory interface, as the listener names it to qemu.
pub const MAP_INTERFACE: &str = "org.qemu.Display1.Listener.Unix.Map";

/// How long one copy may run before the listener is taken as behind. A
/// copy of a whole 4K screen is a few milliseconds, so a second is three
/// orders of magnitude clear of the work itself: this is a lock andris is
/// waiting on, or a host that has taken the thread away, not a big screen.
pub const STALLED: Duration = Duration::from_secs(1);

/// Over how long the listener's copies are weighed against the clock.
/// Long enough that a burst -- a mode change, a window opening -- passes
/// without tripping it.
pub const BEHIND_WINDOW: Duration = Duration::from_secs(2);

/// The share of [`BEHIND_WINDOW`], in percent, that copies must fill for
/// the listener to be taken as behind. At 98 the listener has been idle
/// for at most 40 ms of the two seconds, barely more than the 30 ms
/// between std-vga's polls: it did not catch up even once.
pub const BEHIND_PERCENT: u128 = 98;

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

/// What the listener's screen handlers have been doing lately: the copies
/// running now, and the ones that finished within [`BEHIND_WINDOW`].
///
/// Only the four screen handlers are counted. `CursorDefine` and
/// `MouseSet` also occupy the connection, but they copy at most a
/// pointer's worth of pixels, so counting them would change no verdict
/// and would let a guest whose pointer moves a great deal look like a
/// guest andris cannot keep up with.
#[derive(Debug)]
struct Lag {
    /// The registration this record judges: the one [`Shared`] serves.
    /// Only its copies count towards [`Lag::behind`]; a copy of any
    /// other registration is [`Lag::stuck`]'s business.
    registration: Registration,
    /// When this record began: the registration it judges took over.
    /// Only copies started since count towards [`Lag::behind`], and the
    /// saturation test waits a whole [`BEHIND_WINDOW`] after it; a copy
    /// stalled for [`STALLED`] is behind whatever the record's age.
    since: Instant,
    /// Each copy running now, and the registration it belongs to. One
    /// connection runs one copy at a time, but for an instant after a
    /// re-registration two are served, and a copy stuck for good stays
    /// here across any number of re-registrations, so this is a list
    /// rather than one slot.
    running: Vec<(Registration, Instant)>,
    /// This registration's copies that finished within
    /// [`BEHIND_WINDOW`], as when each started and how long it took,
    /// oldest first.
    finished: VecDeque<(Instant, Duration)>,
}

impl Lag {
    fn new(registration: Registration, now: Instant) -> Self {
        Self {
            registration,
            since: now,
            running: Vec::new(),
            finished: VecDeque::new(),
        }
    }

    /// Whether a copy of `registration` that started at `started` is
    /// this record's own. Anything else is a copy of a registration that
    /// has been replaced, or one that was already running when this
    /// record began, and either way only [`Lag::stuck`] sees it:
    /// whatever such a copy stalled on would otherwise condemn the
    /// listener that replaced it, and re-register for ever.
    fn ours(&self, registration: Registration, started: Instant) -> bool {
        registration == self.registration && started >= self.since
    }

    /// Note that a copy of `registration` started at `now`.
    fn started(&mut self, registration: Registration, now: Instant) {
        self.running.push((registration, now));
    }

    /// Note that `registration`'s copy that started at `started`
    /// finished at `now`, and forget the copies that have left
    /// [`BEHIND_WINDOW`].
    fn finished(&mut self, registration: Registration, started: Instant, now: Instant) {
        if let Some(at) = self
            .running
            .iter()
            .position(|&copy| copy == (registration, started))
        {
            self.running.swap_remove(at);
        }
        if !self.ours(registration, started) {
            return;
        }
        self.finished
            .push_back((started, now.saturating_duration_since(started)));
        // Nothing to forget until the process has run for a window.
        let Some(cutoff) = now.checked_sub(BEHIND_WINDOW) else {
            return;
        };
        // Every copy that has left the window, not just the ones at the
        // front: they are ordered by when they started, so a long one
        // would otherwise pin the shorter ones behind it.
        self.finished
            .retain(|&(started, took)| started + took >= cutoff);
    }

    /// Begin the record for `registration` at `now`, which from here on
    /// is the one judged: a fresh listener must not inherit the verdict
    /// of the one it replaced, nor of a registration that failed and
    /// left the old one serving.
    ///
    /// The copies running now are kept, since [`Lag::stuck`] reports the
    /// ones that outlive their registration.
    fn begin(&mut self, registration: Registration, now: Instant) {
        self.registration = registration;
        self.since = now;
        self.finished.clear();
    }

    /// Why the listener is behind at `now`, or `None` if it is keeping
    /// up. The module documents what each test means.
    fn behind(&self, now: Instant) -> Option<String> {
        let running = || {
            self.running
                .iter()
                .filter(|&&(registration, started)| self.ours(registration, started))
                .map(|&(_, started)| started)
        };
        if let Some(oldest) = running().min() {
            let took = now.saturating_duration_since(oldest);
            if took >= STALLED {
                return Some(format!(
                    "a copy has been running for {}ms",
                    took.as_millis()
                ));
            }
        }
        // The window is always [now - BEHIND_WINDOW, now], and each copy
        // counts for the part of it that falls inside. Taking the window
        // from the oldest copy still remembered instead would make this
        // test weaker the longer the listener stalled, since a stall
        // records nothing and so trims nothing: the span would grow
        // while the busy time stood still. That is backwards.
        let window = now.checked_sub(BEHIND_WINDOW)?;
        if self.since > window {
            return None;
        }
        let within =
            |from: Instant, to: Instant| to.min(now).saturating_duration_since(from.max(window));
        // One registration's handlers run one at a time, so its copies
        // should not overlap and the sum should not pass the window. The
        // clamp is there so that a share over 100% cannot be logged if
        // they ever do: the verdict would be the same, the number not.
        let busy: Duration = (self
            .finished
            .iter()
            .map(|&(started, took)| within(started, started + took))
            .sum::<Duration>()
            + running().map(|s| within(s, now)).sum::<Duration>())
        .min(BEHIND_WINDOW);
        (busy.as_micros() * 100 >= BEHIND_WINDOW.as_micros() * BEHIND_PERCENT).then(|| {
            format!(
                "copies filled {}% of the last {}ms",
                busy.as_micros() * 100 / BEHIND_WINDOW.as_micros(),
                BEHIND_WINDOW.as_millis()
            )
        })
    }

    /// How long the oldest copy that is not this record's own has been
    /// running, if it has run for [`STALLED`]: a copy that outlived the
    /// re-registration its stall caused. Another re-registration would
    /// not mend it, since a fresh listener waits on whatever it waits on,
    /// but the operator should go on hearing that it is there.
    fn stuck(&self, now: Instant) -> Option<Duration> {
        self.running
            .iter()
            .filter(|&&(registration, started)| !self.ours(registration, started))
            .map(|&(_, started)| started)
            .min()
            .map(|oldest| now.saturating_duration_since(oldest))
            .filter(|&took| took >= STALLED)
    }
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
    pub fn behind(&self) -> Option<String> {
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

    /// Make the screen `size`, from `source`, and report it all damaged:
    /// as a resize if the size changed. A screen from a registration
    /// that has been replaced is dropped, as every other write is.
    fn replace(&self, registration: Registration, size: Size, source: Source<'_>) -> Result<()> {
        let resized = {
            let mut screen = self.screen()?;
            if !self.serves(registration) {
                return Ok(());
            }
            let resized = screen.as_ref().map(Framebuffer::size) != Some(size);
            match screen.as_mut() {
                Some(screen) => screen.replace(size, source)?,
                None => {
                    *screen = Some(Framebuffer::from_source(size, source)?);
                    self.first_screen.notify_all();
                }
            }
            resized
        };
        if resized {
            self.damage.resize(size)
        } else {
            self.damage.damage(&[Rectangle::full(size)])
        }
    }

    /// Copy `rect` with `copy`, and report what of it lies on the screen
    /// as damage. An update from a registration that has been replaced
    /// is dropped, as every other write is.
    fn update(
        &self,
        registration: Registration,
        rect: Rectangle,
        copy: impl FnOnce(&mut Framebuffer) -> Result<Option<Rectangle>>,
    ) -> Result<()> {
        let damaged = {
            let mut screen = self.screen()?;
            if !self.serves(registration) {
                return Ok(());
            }
            let Some(screen) = screen.as_mut() else {
                bail!("qemu sent an update of {rect} before any screen");
            };
            copy(screen)?
        };
        match damaged {
            Some(rect) => self.damage.damage(&[rect]),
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

    /// The first registration of the listener, as [`Shared::serve_next`]
    /// numbers them, and the two that replace it.
    const FIRST: Registration = 1;
    const SECOND: Registration = 2;
    const THIRD: Registration = 3;

    /// The screen the listener tests share: small, and wide enough for a
    /// pixel's x to be told from its y.
    const SCREEN: Size = Size {
        width: 4,
        height: 2,
    };

    /// A [`Lag`] holding `count` copies of `took` each, laid out from
    /// `base` one every `every`, and the time the last one finished.
    /// `every` equal to `took` makes them back to back.
    fn copies(base: Instant, count: u32, took: Duration, every: Duration) -> (Lag, Instant) {
        let mut lag = Lag::new(FIRST, base);
        let mut at = base;
        for _ in 0..count {
            lag.started(FIRST, at);
            lag.finished(FIRST, at, at + took);
            at += every;
        }
        (lag, base + every * (count - 1) + took)
    }

    #[test]
    fn one_copy_running_too_long_is_behind() {
        let base = Instant::now();
        let mut lag = Lag::new(FIRST, base - BEHIND_WINDOW);
        lag.started(FIRST, base);
        // However long it has been running, until it reaches STALLED.
        assert!(lag.behind(base).is_none());
        assert!(lag.behind(base + STALLED / 2).is_none());
        let why = lag.behind(base + STALLED).expect("stalled");
        assert!(why.contains("has been running"), "{why}");
    }

    #[test]
    fn a_window_of_back_to_back_copies_is_behind() {
        let base = Instant::now();
        let (lag, now) = copies(
            base,
            40,
            Duration::from_millis(100),
            Duration::from_millis(100),
        );
        let why = lag.behind(now).expect("saturated");
        assert!(why.contains("copies filled 100%"), "{why}");
    }

    #[test]
    fn a_listener_that_keeps_up_is_not_behind() {
        let base = Instant::now();
        // Half the time copying is not falling behind, however long it
        // goes on for: qemu's queue drains as fast as it fills.
        let (lag, now) = copies(
            base,
            40,
            Duration::from_millis(50),
            Duration::from_millis(100),
        );
        assert_eq!(lag.behind(now), None);
    }

    #[test]
    fn a_short_history_is_not_judged() {
        let base = Instant::now();
        // Saturated, but only for a fraction of the window: a burst, not
        // a listener that cannot keep up.
        let (lag, now) = copies(
            base,
            5,
            Duration::from_millis(100),
            Duration::from_millis(100),
        );
        assert_eq!(lag.behind(now), None);
    }

    #[test]
    fn the_copy_running_now_counts_towards_the_window() {
        let base = Instant::now();
        // Back-to-back copies over the first three fifths of a window,
        // which on their own fill only that much of it.
        let slice = BEHIND_WINDOW / 10;
        let (mut lag, finished) = copies(base, 6, slice, slice);
        assert_eq!(lag.behind(finished), None);
        // A copy filling the other two fifths tips it over, while
        // staying well short of STALLED itself: what the window says is
        // that the listener did not catch up once across it, which is
        // the thing being measured.
        let running = BEHIND_WINDOW - (finished - base);
        assert!(
            running < STALLED,
            "the running copy must not be stalled too"
        );
        lag.started(FIRST, finished);
        let why = lag
            .behind(finished + running)
            .expect("the running copy counts");
        assert!(why.contains("copies filled 100%"), "{why}");
    }

    #[test]
    fn a_stall_that_ends_after_a_replacement_does_not_condemn_it() {
        let base = Instant::now();
        let mut lag = Lag::new(FIRST, base - BEHIND_WINDOW);
        // A copy starts and the listener stalls inside it, for far
        // longer than the watchdog waits before replacing it.
        lag.started(FIRST, base);
        let stalled_for = BEHIND_WINDOW * 5;
        let replaced = base + stalled_for;
        assert!(lag.behind(replaced).is_some());
        // The watchdog replaces the listener and the record begins on
        // the fresh registration, while that copy is still running.
        lag.begin(SECOND, replaced);
        assert_eq!(lag.behind(replaced), None);
        // The old copy finally finishes. Its whole length overlaps the
        // window completely, but it is the old registration's stall and
        // must not be charged to its replacement -- which would
        // re-register it at once, and again after that, for as long as
        // the guest kept going.
        let now = replaced + BEHIND_WINDOW / 2;
        lag.finished(FIRST, base, now);
        assert_eq!(lag.behind(now), None);
    }

    #[test]
    fn a_stall_that_outlasts_a_window_after_its_replacement_does_not_condemn_it() {
        let base = Instant::now();
        let mut lag = Lag::new(FIRST, base - BEHIND_WINDOW);
        lag.started(FIRST, base);
        let replaced = base + BEHIND_WINDOW * 5;
        lag.begin(SECOND, replaced);
        // The old copy ends long enough after the replacement that the
        // record's own grace has run out, and alone it would cover the
        // whole window.
        let now = replaced + BEHIND_WINDOW * 2;
        lag.finished(FIRST, base, now);
        assert_eq!(lag.behind(now), None);
    }

    #[test]
    fn an_old_copy_ending_leaves_the_running_one_marked() {
        let base = Instant::now();
        let mut lag = Lag::new(FIRST, base - BEHIND_WINDOW);
        lag.started(FIRST, base);
        let replaced = base + STALLED;
        lag.begin(SECOND, replaced);
        // The replacement starts a copy before the old one ends, and
        // then stalls in it.
        let fresh = replaced + STALLED / 4;
        lag.started(SECOND, fresh);
        lag.finished(FIRST, base, fresh + STALLED / 4);
        let why = lag.behind(fresh + STALLED).expect("still stalled");
        assert!(why.contains("has been running"), "{why}");
    }

    #[test]
    fn catching_up_forgets_the_verdict() {
        let base = Instant::now();
        let (mut lag, now) = copies(
            base,
            40,
            Duration::from_millis(100),
            Duration::from_millis(100),
        );
        assert!(lag.behind(now).is_some());
        lag.begin(SECOND, now);
        assert_eq!(lag.behind(now), None);
        // And the saturation test stays quiet until a fresh window has
        // passed, so a replacement is not condemned for the moments
        // after it is registered.
        assert_eq!(lag.behind(now + BEHIND_WINDOW / 2), None);
        // But the record is the fresh registration's from here on, not
        // muted: its own copies fill its own window, and it is behind in
        // turn. Without that, a replacement could never be replaced.
        let took = Duration::from_millis(100);
        let mut at = now;
        for _ in 0..40 {
            lag.started(SECOND, at);
            lag.finished(SECOND, at, at + took);
            at += took;
        }
        let why = lag
            .behind(at)
            .expect("the fresh registration's own copies count");
        assert!(why.contains("filled 100%"), "{why}");
    }

    #[test]
    fn a_new_copy_ending_leaves_the_old_one_marked() {
        let base = Instant::now();
        let mut lag = Lag::new(FIRST, base - BEHIND_WINDOW);
        // Two copies of one registration, which one handler at a time
        // should not produce: the older one is the stall, and it is the
        // one to report whichever order they are remembered in.
        lag.started(FIRST, base);
        lag.started(FIRST, base + STALLED / 4);
        let why = lag.behind(base + STALLED).expect("stalled");
        assert!(why.contains("has been running for 1000ms"), "{why}");
        // And the later one ending first leaves it marked.
        lag.finished(FIRST, base + STALLED / 4, base + STALLED / 2);
        let why = lag.behind(base + STALLED).expect("still stalled");
        assert!(why.contains("has been running for 1000ms"), "{why}");
    }

    #[test]
    fn a_copy_stuck_across_replacements_goes_on_being_reported() {
        let base = Instant::now();
        let mut lag = Lag::new(FIRST, base - BEHIND_WINDOW);
        lag.started(FIRST, base);
        // Replaced, and replaced again, while the copy never ends: no
        // re-registration verdict, but once it has run for STALLED it is
        // there to report.
        let replaced = base + STALLED / 2;
        lag.begin(SECOND, replaced);
        assert_eq!(lag.stuck(replaced), None);
        assert_eq!(lag.stuck(base + STALLED), Some(STALLED));
        assert_eq!(lag.behind(replaced + BEHIND_WINDOW * 2), None);
        let again = replaced + BEHIND_WINDOW * 5;
        lag.begin(THIRD, again);
        assert_eq!(lag.stuck(again), Some(again - base));
        // A copy the replacement starts is judged as its own, and does
        // not hide the stuck one.
        lag.started(THIRD, again);
        lag.finished(THIRD, again, again + STALLED / 2);
        assert!(lag.stuck(again + STALLED).is_some());
        // Once it ends, there is nothing more to say.
        lag.finished(FIRST, base, again + STALLED);
        assert_eq!(lag.stuck(again + STALLED), None);
        assert_eq!(lag.behind(again + STALLED), None);
    }

    #[test]
    fn a_replaced_registrations_copy_is_not_the_records_own() {
        let base = Instant::now();
        let mut lag = Lag::new(SECOND, base);
        // The listener that was replaced goes on draining the queue qemu
        // built for it, so a copy of its can start after the fresh
        // record began. When it started cannot tell it from the fresh
        // registration's copies; which registration it belongs to can.
        let old = base + STALLED / 4;
        lag.started(FIRST, old);
        let now = base + BEHIND_WINDOW;
        assert_eq!(lag.behind(now), None);
        assert_eq!(lag.stuck(now), Some(now - old));
        // Nor does it fill the fresh registration's window once it ends,
        // however much of it that copy covered.
        lag.finished(FIRST, old, now);
        assert_eq!(lag.behind(now), None);
        assert_eq!(lag.stuck(now), None);
    }

    #[test]
    fn a_registration_handed_back_is_judged_from_then_on() {
        let base = Instant::now();
        let mut lag = Lag::new(FIRST, base - BEHIND_WINDOW);
        lag.started(FIRST, base);
        let failed = base + STALLED;
        assert!(lag.behind(failed).is_some());
        // Registering a replacement failed, so the listener it would
        // have replaced is served again and judged from here. Its stall
        // is still reported, but not acted on: a fresh listener would
        // wait on whatever that copy waits on.
        lag.begin(FIRST, failed);
        assert_eq!(lag.behind(failed + BEHIND_WINDOW * 2), None);
        assert_eq!(lag.stuck(failed + STALLED), Some(failed + STALLED - base));
    }

    #[test]
    fn a_copy_that_started_in_the_record_is_not_stuck() {
        let base = Instant::now();
        let mut lag = Lag::new(FIRST, base - BEHIND_WINDOW);
        lag.started(FIRST, base);
        // Stalled, which is for behind() to report and act on.
        assert!(lag.behind(base + STALLED * 2).is_some());
        assert_eq!(lag.stuck(base + STALLED * 2), None);
    }

    #[test]
    fn just_under_the_threshold_is_not_behind() {
        let base = Instant::now();
        let every = Duration::from_millis(100);
        // 97 of every 100ms, which is idle for 60ms of the window.
        let (lag, now) = copies(base, 40, Duration::from_millis(97), every);
        assert_eq!(lag.behind(now), None);
        let (lag, now) = copies(base, 40, Duration::from_millis(98), every);
        let why = lag.behind(now).expect("at the threshold");
        assert!(why.contains("copies filled 98%"), "{why}");
    }

    #[test]
    fn overlapping_copies_fill_no_more_than_the_window() {
        let base = Instant::now();
        let mut lag = Lag::new(FIRST, base);
        let took = Duration::from_millis(100);
        // Copies of one registration that overlap, which one handler at
        // a time should not produce: the share must still not pass 100%.
        let mut at = base;
        for _ in 0..40 {
            lag.started(FIRST, at);
            lag.started(FIRST, at);
            lag.finished(FIRST, at, at + took);
            lag.finished(FIRST, at, at + took);
            at += took;
        }
        let why = lag.behind(at).expect("saturated");
        assert!(why.contains("copies filled 100%"), "{why}");
    }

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
