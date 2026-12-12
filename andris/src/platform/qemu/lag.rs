//! The display listener's lag record: what its screen handlers have been
//! doing lately, and the verdict the platform's watchdog draws from it.
//! The record is [`Lag`], kept by [`super::listener::Shared`] and read
//! through its `behind` and `stuck`.
//!
//! The listener's interfaces are served with `spawn = false`, so one
//! handler runs at a time and a slow copy leaves the next message in the
//! socket. qemu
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
//! Because it is a share of a window rather than proof, a saturated
//! window is not acted on where a stalled copy is. [`Corroboration`]
//! holds the first such verdict, says so in the log, and calls for a
//! re-registration only once a second window, weighed over time the
//! first does not cover, is saturated too. A guest that wobbles about
//! [`BEHIND_PERCENT`] therefore pays no stall at all, and one that
//! stays above it pays one a window after the first saturated window.
//! A guest holding qemu's queue steady at exactly andris's drain rate
//! still re-registers in the end: nothing measurable from inside andris
//! separates it from one whose queue is growing, and the trade this
//! module makes is a bounded, logged stall rather than unbounded growth
//! in another process.

use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, Instant};

use super::listener::Registration;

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

/// Why the listener looks behind. The two verdicts differ in what may be
/// concluded from them, which is why the watchdog is told which it has
/// rather than handed a sentence; `Display` writes the sentence the log
/// carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Lagging {
    /// One copy has been running for at least [`STALLED`], for this
    /// long: the listener is plainly not draining, whatever the rate
    /// behind it.
    Stalled(Duration),
    /// Copies filled this share, in percent, of [`BEHIND_WINDOW`], and
    /// so at least [`BEHIND_PERCENT`] of it: andris is the bottleneck,
    /// which is not by itself proof that qemu's queue grew.
    Saturated(u128),
}

impl fmt::Display for Lagging {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Stalled(took) => {
                write!(f, "a copy has been running for {}ms", took.as_millis())
            }
            Self::Saturated(percent) => write!(
                f,
                "copies filled {percent}% of the last {}ms",
                BEHIND_WINDOW.as_millis()
            ),
        }
    }
}

/// What the watchdog does about a verdict, as [`Corroboration::judge`]
/// decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Act {
    /// Nothing, and nothing to say: either the listener is keeping up,
    /// or a saturated window is waiting for its second and has been
    /// reported already -- in this window, or in one not long enough
    /// ago to report again.
    Nothing,
    /// Nothing yet: this is the first saturated window, and it is worth
    /// a line in the log before a second window decides.
    FirstWindow(Lagging),
    /// Re-register the listener now.
    Reregister(Lagging),
}

/// What the watchdog remembers between checks: the saturated window it
/// has seen and not acted on, if there is one, and when it last said so.
#[derive(Debug, Default)]
pub(super) struct Corroboration {
    /// When the saturated verdict waiting for a second window was read.
    first: Option<Instant>,
    /// When a first window was last reported, so that the line is not
    /// repeated more often than [`super::REREGISTER_INTERVAL`].
    reported: Option<Instant>,
}

impl Corroboration {
    /// What to do about `verdict`, read at `now`.
    ///
    /// A window that clears forgets a verdict waiting for its second,
    /// which is what spares a guest wobbling about [`BEHIND_PERCENT`].
    /// The second window must come a whole [`BEHIND_WINDOW`] after the
    /// first, so that the two are weighed over windows that do not
    /// overlap: the watchdog checks eight times a window
    /// ([`super::LAG_CHECK_INTERVAL`] into [`BEHIND_WINDOW`]), and seven
    /// of those eight would otherwise corroborate a verdict with most
    /// of the evidence that produced it.
    ///
    /// A first window is reported at most once every
    /// [`super::REREGISTER_INTERVAL`], the interval the re-registration
    /// warning keeps. A guest wobbling about [`BEHIND_PERCENT`] forgets
    /// and takes a first window every few checks, and reporting each
    /// would fill the log several times a second with the paragraph
    /// that explains the wait.
    pub(super) fn judge(&mut self, verdict: Option<Lagging>, now: Instant) -> Act {
        match verdict {
            None => {
                self.first = None;
                Act::Nothing
            }
            Some(stalled @ Lagging::Stalled(_)) => {
                self.first = None;
                Act::Reregister(stalled)
            }
            Some(saturated @ Lagging::Saturated(_)) => match self.first {
                None => {
                    self.first = Some(now);
                    let due = self.reported.is_none_or(|reported| {
                        now.saturating_duration_since(reported) >= super::REREGISTER_INTERVAL
                    });
                    if !due {
                        return Act::Nothing;
                    }
                    self.reported = Some(now);
                    Act::FirstWindow(saturated)
                }
                Some(first) if now.saturating_duration_since(first) >= BEHIND_WINDOW => {
                    self.first = None;
                    Act::Reregister(saturated)
                }
                Some(_) => Act::Nothing,
            },
        }
    }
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
pub(super) struct Lag {
    /// The registration this record judges: the one
    /// [`super::listener::Shared`] serves. Only its copies count towards
    /// [`Lag::behind`]; a copy of any other registration is
    /// [`Lag::stuck`]'s business.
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
    pub(super) fn new(registration: Registration, now: Instant) -> Self {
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
    pub(super) fn started(&mut self, registration: Registration, now: Instant) {
        self.running.push((registration, now));
    }

    /// Note that `registration`'s copy that started at `started`
    /// finished at `now`, and forget the copies that have left
    /// [`BEHIND_WINDOW`].
    pub(super) fn finished(&mut self, registration: Registration, started: Instant, now: Instant) {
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
    pub(super) fn begin(&mut self, registration: Registration, now: Instant) {
        self.registration = registration;
        self.since = now;
        self.finished.clear();
    }

    /// Why the listener is behind at `now`, or `None` if it is keeping
    /// up. The module documents what each test means.
    pub(super) fn behind(&self, now: Instant) -> Option<Lagging> {
        let running = || {
            self.running
                .iter()
                .filter(|&&(registration, started)| self.ours(registration, started))
                .map(|&(_, started)| started)
        };
        if let Some(oldest) = running().min() {
            let took = now.saturating_duration_since(oldest);
            if took >= STALLED {
                return Some(Lagging::Stalled(took));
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
        (busy.as_micros() * 100 >= BEHIND_WINDOW.as_micros() * BEHIND_PERCENT)
            .then(|| Lagging::Saturated(busy.as_micros() * 100 / BEHIND_WINDOW.as_micros()))
    }

    /// How long the oldest copy that is not this record's own has been
    /// running, if it has run for [`STALLED`]: a copy that outlived the
    /// re-registration its stall caused. Another re-registration would
    /// not mend it, since a fresh listener waits on whatever it waits on,
    /// but the operator should go on hearing that it is there.
    pub(super) fn stuck(&self, now: Instant) -> Option<Duration> {
        self.running
            .iter()
            .filter(|&&(registration, started)| !self.ours(registration, started))
            .map(|&(_, started)| started)
            .min()
            .map(|oldest| now.saturating_duration_since(oldest))
            .filter(|&took| took >= STALLED)
    }
}

#[cfg(test)]
mod tests {
    use super::super::REREGISTER_INTERVAL;
    use super::*;

    /// The first registration of the listener, as
    /// [`super::listener::Shared::serve_next`] numbers them, and the two
    /// that replace it.
    const FIRST: Registration = 1;
    const SECOND: Registration = 2;
    const THIRD: Registration = 3;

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
        assert!(why.to_string().contains("has been running"), "{why}");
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
        assert!(why.to_string().contains("copies filled 100%"), "{why}");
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
        assert!(why.to_string().contains("copies filled 100%"), "{why}");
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
        assert!(why.to_string().contains("has been running"), "{why}");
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
        assert!(why.to_string().contains("filled 100%"), "{why}");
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
        assert!(
            why.to_string().contains("has been running for 1000ms"),
            "{why}"
        );
        // And the later one ending first leaves it marked.
        lag.finished(FIRST, base + STALLED / 4, base + STALLED / 2);
        let why = lag.behind(base + STALLED).expect("still stalled");
        assert!(
            why.to_string().contains("has been running for 1000ms"),
            "{why}"
        );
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
        assert!(why.to_string().contains("copies filled 98%"), "{why}");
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
        assert!(why.to_string().contains("copies filled 100%"), "{why}");
    }

    /// The watchdog's own check interval, taken from the watchdog rather
    /// than from a fraction of the window, so these are the checks it
    /// really makes: eight to a [`BEHIND_WINDOW`], seven of them inside
    /// the first one.
    const CHECK: Duration = super::super::LAG_CHECK_INTERVAL;

    const SATURATED: Option<Lagging> = Some(Lagging::Saturated(100));

    #[test]
    fn one_saturated_window_waits_for_a_second_one() {
        let base = Instant::now();
        let mut corroboration = Corroboration::default();
        assert_eq!(
            corroboration.judge(SATURATED, base),
            Act::FirstWindow(Lagging::Saturated(100)),
            "the first window is reported, not acted on"
        );
        // The checks inside that first window read mostly the copies
        // that produced it, so they corroborate nothing.
        for check in 1..8 {
            assert_eq!(
                corroboration.judge(SATURATED, base + CHECK * check),
                Act::Nothing,
                "the check {check} eighths in shares the first window"
            );
        }
        assert_eq!(
            corroboration.judge(SATURATED, base + BEHIND_WINDOW),
            Act::Reregister(Lagging::Saturated(100)),
            "a whole window later is evidence of its own"
        );
        assert_eq!(
            corroboration.judge(SATURATED, base + BEHIND_WINDOW + REREGISTER_INTERVAL),
            Act::FirstWindow(Lagging::Saturated(100)),
            "acting on a verdict leaves none behind"
        );
    }

    #[test]
    fn a_window_that_clears_forgets_the_first() {
        let base = Instant::now();
        let mut corroboration = Corroboration::default();
        assert_eq!(
            corroboration.judge(SATURATED, base),
            Act::FirstWindow(Lagging::Saturated(100))
        );
        // The guest this is for: one that wobbles about the threshold,
        // whose queue is not growing, and which pays no stall at all.
        assert_eq!(corroboration.judge(None, base + CHECK), Act::Nothing);
        // The window after it is a first window again rather than a
        // second one, so nothing is acted on until a whole window after
        // *it*. The line that says so is held back here only because
        // one was logged within the interval.
        assert_eq!(
            corroboration.judge(SATURATED, base + BEHIND_WINDOW),
            Act::Nothing,
            "a window that cleared in between is not a second window"
        );
        assert_eq!(
            corroboration.judge(SATURATED, base + BEHIND_WINDOW * 2),
            Act::Reregister(Lagging::Saturated(100)),
            "the wait began again at the window that did not clear"
        );
    }

    #[test]
    fn a_wobbling_guest_is_not_reported_every_check() {
        // A guest hovering at the threshold takes a fresh first window
        // every time one clears, which is every other check. Each is
        // waited out as before; the paragraph explaining the wait goes
        // in the log at most once an interval, as the re-registration
        // warning does.
        let base = Instant::now();
        let mut corroboration = Corroboration::default();
        let mut reported = 0;
        let mut at = base;
        while at < base + REREGISTER_INTERVAL * 2 {
            if let Act::FirstWindow(_) = corroboration.judge(SATURATED, at) {
                reported += 1;
            }
            at += CHECK;
            assert_eq!(corroboration.judge(None, at), Act::Nothing);
            at += CHECK;
        }
        assert_eq!(reported, 2, "two intervals, two lines");
    }

    #[test]
    fn a_stalled_copy_is_acted_on_at_once() {
        let base = Instant::now();
        let mut corroboration = Corroboration::default();
        let stalled = Some(Lagging::Stalled(STALLED));
        assert_eq!(
            corroboration.judge(stalled, base),
            Act::Reregister(Lagging::Stalled(STALLED)),
            "a stall is proof, not a share of a window"
        );
        // Including from inside a wait for a second window, which it
        // then clears: the fresh listener's windows are its own.
        assert_eq!(
            corroboration.judge(SATURATED, base + BEHIND_WINDOW),
            Act::FirstWindow(Lagging::Saturated(100))
        );
        assert_eq!(
            corroboration.judge(stalled, base + BEHIND_WINDOW + CHECK),
            Act::Reregister(Lagging::Stalled(STALLED))
        );
        assert_eq!(
            corroboration.judge(SATURATED, base + BEHIND_WINDOW + REREGISTER_INTERVAL),
            Act::FirstWindow(Lagging::Saturated(100)),
            "the stall left no window waiting"
        );
    }

    #[test]
    fn the_verdicts_write_the_sentences_the_log_carries() {
        assert_eq!(
            Lagging::Stalled(Duration::from_millis(1234)).to_string(),
            "a copy has been running for 1234ms"
        );
        assert_eq!(
            Lagging::Saturated(98).to_string(),
            "copies filled 98% of the last 2000ms"
        );
    }
}
