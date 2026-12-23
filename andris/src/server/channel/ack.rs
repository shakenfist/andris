//! SPICE's ack window for one channel.
//!
//! The window is how often the client reports what it has received;
//! [`MAX_UNACKED_MESSAGES`] is how far ahead of those reports andris
//! will run. A channel chooses the two separately, so a channel whose
//! messages are large can ask for frequent reports without being held
//! to a short queue.
//!
//! The waits that enforce the ceiling live here too, on
//! [`ChannelConn`], because what they wait for is an `ACK`: a handler
//! that has filled the window calls [`ChannelConn::wait_for_room`] and
//! is given the room back when one arrives.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use shakenfist_spice_protocol::messages::SetAck;
use tracing::debug;

use super::{ChannelConn, Event, MAX_PENDING};
use crate::server::opcodes::AckedOpcode;

/// The ack window the cursor channel asks for, as spice-server does. The
/// display channel asks for a smaller one
/// ([`DISPLAY_ACK_WINDOW`][crate::server::display::DISPLAY_ACK_WINDOW]), because
/// its byte budget needs frequent reports.
pub const ACK_WINDOW: u32 = 20;

/// The most messages a channel may have unacknowledged, whatever ack
/// window it asked for. The window says how often the client reports;
/// this says how far ahead of those reports andris will run, so that a
/// channel can choose the two separately.
pub const MAX_UNACKED_MESSAGES: u64 = 41;

/// SPICE's ack window for one channel, as the server keeps it.
///
/// The server counts the messages it sends from `SET_ACK` on, as ryll
/// counts what it receives. Each `ACK` from the client says it has
/// received another window's worth, once its `ACK_SYNC` has named the
/// current generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AckWindow {
    generation: u32,
    window: u32,
    synced: bool,
    unacked: u64,
    /// Messages sent since `SET_ACK`.
    total_sent: u64,
    /// When each message that completed a window was sent, for the
    /// `ACK`s still to come.
    window_ends: VecDeque<Instant>,
    /// The framed length of every message sent and not yet
    /// acknowledged, oldest first, so that an `ACK` retires the bytes
    /// of the window it acknowledges rather than an average of them.
    unacked_lengths: VecDeque<u32>,
    /// The sum of [`AckWindow::unacked_lengths`]: the bytes andris has
    /// written that the client has not reported receiving.
    unacked_bytes: u64,
}

impl AckWindow {
    fn new(generation: u32, window: u32) -> Self {
        Self {
            generation,
            window,
            synced: false,
            unacked: 0,
            total_sent: 0,
            window_ends: VecDeque::new(),
            unacked_lengths: VecDeque::new(),
            unacked_bytes: 0,
        }
    }

    /// Account for a message of `bytes` framed length.
    pub(super) fn sent(&mut self, bytes: u32) {
        self.unacked = self.unacked.saturating_add(1);
        self.total_sent = self.total_sent.saturating_add(1);
        self.unacked_lengths.push_back(bytes);
        self.unacked_bytes = self.unacked_bytes.saturating_add(u64::from(bytes));
        if self.window != 0 && self.total_sent.is_multiple_of(u64::from(self.window)) {
            self.window_ends.push_back(Instant::now());
        }
    }

    pub(super) fn ack_sync(&mut self, generation: u32) {
        if generation == self.generation {
            self.synced = true;
        } else {
            debug!(
                got = generation,
                want = self.generation,
                "ACK_SYNC names another generation; ignored"
            );
        }
    }

    /// Account for an `ACK`. Returns how long ago the message that
    /// completed the window it acknowledges was sent.
    pub(super) fn ack(&mut self) -> Option<Duration> {
        if !self.synced {
            return None;
        }
        self.unacked = self.unacked.saturating_sub(u64::from(self.window));
        // One `ACK` retires one window of messages, or everything
        // outstanding if more `ACK`s arrive than windows were sent, so
        // that the lengths left are exactly the messages still counted
        // in `unacked`. A window of zero acknowledges nothing and
        // retires nothing.
        let retired = usize::try_from(self.window)
            .unwrap_or(usize::MAX)
            .min(self.unacked_lengths.len());
        let bytes: u64 = self.unacked_lengths.drain(..retired).map(u64::from).sum();
        self.unacked_bytes = self.unacked_bytes.saturating_sub(bytes);
        self.window_ends.pop_front().map(|sent| sent.elapsed())
    }

    /// False once [`MAX_UNACKED_MESSAGES`] are unacknowledged.
    pub(super) fn may_send(&self) -> bool {
        self.unacked < MAX_UNACKED_MESSAGES
    }

    /// Whether an `ACK` is still owed: whether a whole window has been
    /// sent, and synced, without the `ACK` for it having arrived. False
    /// means nothing the channel has already sent can retire, so a
    /// caller pacing itself on what is outstanding has to send rather
    /// than wait.
    fn ack_owed(&self) -> bool {
        self.synced && self.window != 0 && self.unacked >= u64::from(self.window)
    }

    /// Whether an `ACK` arriving now would retire a window nobody
    /// completed. Unsynced or windowless channels do not count windows,
    /// so none of their `ACK`s is unearned.
    pub(super) fn ack_unearned(&self) -> bool {
        self.synced && self.window != 0 && !self.ack_owed()
    }
}

impl<O: AckedOpcode> ChannelConn<O> {
    /// Send `SET_ACK` with `window`, starting a new ack generation. From
    /// here every message sent counts against the window.
    pub async fn start_acks(&mut self, window: u32) -> Result<()> {
        let generation = self
            .ack
            .as_ref()
            .map_or(1, |ack| ack.generation.wrapping_add(1));
        self.ack = Some(AckWindow::new(generation, window));
        // A new generation starts with nothing unacknowledged, so any
        // wait in progress is over without an `ACK` and is not charged to
        // the new window.
        self.waiting_since = None;
        self.budget_since = None;
        self.send_msg(O::SET_ACK, &SetAck { generation, window })
            .await
    }

    /// False once [`MAX_UNACKED_MESSAGES`] are unacknowledged. Always
    /// true before [`ChannelConn::start_acks`].
    pub fn may_send(&self) -> bool {
        self.ack.as_ref().is_none_or(AckWindow::may_send)
    }

    /// The messages sent and not yet acknowledged.
    pub fn unacked(&self) -> u64 {
        self.ack.as_ref().map_or(0, |ack| ack.unacked)
    }

    /// The framed bytes of the messages sent and not yet acknowledged.
    /// Zero before [`ChannelConn::start_acks`].
    pub fn unacked_bytes(&self) -> u64 {
        self.ack.as_ref().map_or(0, |ack| ack.unacked_bytes)
    }

    /// Whether the client owes an `ACK`: whether a whole window has
    /// gone out, and been synced, with its `ACK` still to come. False
    /// before [`ChannelConn::start_acks`].
    ///
    /// A client earns an `ACK` only by receiving a whole window, so a
    /// handler that pauses while nothing is owed will see nothing
    /// retire until it sends again. Anything pacing itself on what is
    /// outstanding has to let a message through in that state, and must
    /// not wait with [`ChannelConn::wait_for_ack`].
    pub fn ack_owed(&self) -> bool {
        self.ack.as_ref().is_some_and(AckWindow::ack_owed)
    }

    /// Read from the client until [`ChannelConn::may_send`] is true.
    /// Channel messages that arrive meanwhile are kept, up to
    /// [`MAX_PENDING`], for [`ChannelConn::recv`] to return in order.
    ///
    /// A wait that blocks is marked here and recorded as one
    /// `window_wait` by the `ACK` that ends it, so every wait the ack
    /// window imposes is counted wherever it is taken and a new call
    /// site cannot forget to count it. A wait the client never ends --
    /// it disconnects, or withholds `ACK`s past [`MAX_PENDING`] -- is
    /// not recorded at all: the session is over, and a partial wait
    /// charged at the moment the channel failed would say the window
    /// held andris up for time it was never going to get back.
    ///
    /// The count is therefore times the window was found full, not times
    /// andris was held up for a measurable time: a call that finds the
    /// window full with an `ACK` already buffered records an episode of
    /// about zero, which is one for the count and nothing for the total.
    /// The two are not the same kind of quantity.
    ///
    /// Cancel-safe: a message read is kept, with no await in between, so
    /// a dropped call loses nothing. A cancelled wait keeps its start,
    /// and the `ACK` records it whether this call or a later read sees
    /// it.
    pub async fn wait_for_room(&mut self) -> Result<()> {
        while !self.may_send() {
            self.waiting_since.get_or_insert_with(Instant::now);
            self.read_while_waiting().await?;
        }
        Ok(())
    }

    /// Read the client until another `ACK` arrives, for a handler that
    /// paces itself on [`ChannelConn::unacked_bytes`] and so wakes when
    /// bytes retire rather than when the window has room for another
    /// message. Channel messages that arrive meanwhile are kept, as
    /// [`ChannelConn::wait_for_room`] keeps them.
    ///
    /// Only call it while [`ChannelConn::ack_owed`]: an `ACK` nothing
    /// has earned never comes, and this would wait for the whole
    /// session.
    ///
    /// The wait is not marked here. A handler marks it with
    /// [`ChannelConn::budget_wait_begin`] when it decides to wait, and
    /// [`ChannelConn::budget_wait_over`] records it as one
    /// `budget_wait`, never as a `window_wait`: that counter is what
    /// the ack window's message ceiling costs a handler, and a handler
    /// pacing itself has not been held up by the ceiling. A wait a
    /// `select!` arm cancels and the next pass resumes stays one
    /// episode, as the window's does.
    ///
    /// Cancel-safe, as [`ChannelConn::wait_for_room`] is: a message
    /// read is kept, the wait keeps its start, and an `ACK` read is
    /// counted whether this call or a later read sees it.
    pub async fn wait_for_ack(&mut self) -> Result<()> {
        let until = self.acks.saturating_add(1);
        while self.acks < until {
            self.read_while_waiting().await?;
        }
        Ok(())
    }

    /// Mark the start of a wait for the handler's own pacing, if none is
    /// in progress; a second call while one is leaves its start where it
    /// was, so a wait the handler decides on again each pass round stays
    /// one episode.
    ///
    /// Called where the handler decides to wait, and not inside
    /// [`ChannelConn::wait_for_ack`], because a `select!` returns as
    /// soon as any one of its branches is ready and need never poll the
    /// branch holding that call: a scrub tick or a timer that came due
    /// in the same pass would then end the pass with the handler held up
    /// and nothing marking it, and the `ACK` that freed it would be
    /// charged nothing at all. The decision is reached every pass, so
    /// marking it there cannot be skipped.
    pub fn budget_wait_begin(&mut self) {
        self.budget_since.get_or_insert_with(Instant::now);
    }

    /// End a wait marked by [`ChannelConn::budget_wait_begin`],
    /// recording it as one `budget_wait`; do nothing if none is in
    /// progress.
    ///
    /// Called by the handler once what it was pacing on has room again,
    /// rather than by the `ACK` handler as a window wait is: the
    /// condition is the handler's own, so this is the only place that
    /// can see the wait end, as its start is the only place that can
    /// see the wait begin. An `ACK` that retires bytes without
    /// leaving room for a frame therefore continues one episode instead
    /// of closing it.
    pub fn budget_wait_over(&mut self) {
        if let Some(since) = self.budget_since.take() {
            self.session.counters().budget_wait(since.elapsed());
        }
    }

    /// Read one event for a handler that is waiting on the client,
    /// keeping a channel message for [`ChannelConn::recv`]. Fails if
    /// the client closes the channel, or sends more than
    /// [`MAX_PENDING`] messages while it is waited on.
    async fn read_while_waiting(&mut self) -> Result<()> {
        match self.next_event().await? {
            Event::Channel(message) => {
                if self.pending.len() >= MAX_PENDING {
                    bail!(
                        "the client sent more than {MAX_PENDING} {} messages while withholding \
                         ACKs",
                        O::CHANNEL.name()
                    );
                }
                self.pending.push_back(message);
            }
            Event::Common => {}
            // Cancellation is andris ending the session, not the client
            // ending the channel. It must still be an error: the callers
            // loop until an ACK arrives, and a closed channel never
            // delivers one. Which of the two it was is taken from the
            // channel and not from the session, whose cancellation a
            // client's own disconnect brings about anyway.
            Event::Closed if self.closed_by_cancel => bail!(
                "the session ended while andris waited for ACKs on the {} channel",
                O::CHANNEL.name()
            ),
            Event::Closed => bail!(
                "the client closed the {} channel while andris waited for ACKs",
                O::CHANNEL.name()
            ),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The length queue holds exactly the messages `unacked` counts,
    /// and `unacked_bytes` is their sum.
    fn assert_in_step(ack: &AckWindow) {
        assert_eq!(
            ack.unacked_lengths.len() as u64,
            ack.unacked,
            "one length per unacknowledged message"
        );
        assert_eq!(
            ack.unacked_bytes,
            ack.unacked_lengths
                .iter()
                .copied()
                .map(u64::from)
                .sum::<u64>(),
            "the running total is the sum of the queue"
        );
    }

    #[test]
    fn ack_lag_is_taken_from_the_message_completing_each_window() {
        let mut ack = AckWindow::new(1, 2);
        ack.ack_sync(1);
        assert_eq!(ack.ack(), None, "nothing is outstanding");
        ack.sent(1);
        assert!(ack.window_ends.is_empty(), "a window is not yet complete");
        ack.sent(1);
        ack.sent(1);
        ack.sent(1);
        assert_eq!(ack.window_ends.len(), 2);
        assert!(ack.ack().is_some());
        assert!(ack.ack().is_some());
        assert_eq!(ack.ack(), None);

        // Before ACK_SYNC an ACK counts for nothing, lag included.
        let mut unsynced = AckWindow::new(1, 1);
        unsynced.sent(1);
        assert_eq!(unsynced.ack(), None);
        assert_eq!(unsynced.window_ends.len(), 1);
    }

    #[test]
    fn ack_window_accounting() {
        let mut ack = AckWindow::new(1, 2);
        for _ in 0..MAX_UNACKED_MESSAGES - 1 {
            ack.sent(1);
        }
        assert!(ack.may_send(), "one short of the ceiling");
        ack.sent(1);
        assert!(!ack.may_send());
        ack.ack();
        assert!(!ack.may_send(), "an ACK before ACK_SYNC does not count");
        ack.ack_sync(2);
        ack.ack();
        assert!(
            !ack.may_send(),
            "an ACK_SYNC for another generation does not count"
        );
        ack.ack_sync(1);
        ack.ack();
        assert!(ack.may_send());
        assert_eq!(ack.unacked, MAX_UNACKED_MESSAGES - 2);
        for _ in 0..MAX_UNACKED_MESSAGES {
            ack.ack();
        }
        assert_eq!(ack.unacked, 0, "acks saturate at zero");
    }

    /// The ceiling on unacknowledged messages does not move with the
    /// window: the window chooses how often the client reports, not how
    /// far ahead of those reports andris may run.
    #[test]
    fn the_message_ceiling_does_not_move_with_the_window() {
        for window in [ACK_WINDOW, 4] {
            let mut ack = AckWindow::new(1, window);
            for _ in 0..MAX_UNACKED_MESSAGES - 1 {
                ack.sent(1);
                assert!(ack.may_send(), "under the ceiling at window {window}");
            }
            ack.sent(1);
            assert_eq!(ack.unacked, MAX_UNACKED_MESSAGES);
            assert!(!ack.may_send(), "at the ceiling at window {window}");
        }
    }

    /// `unacked_bytes` is the exact sum of the framed lengths the
    /// client has not acknowledged, so a cursor-sized message and a
    /// lossless draw are not charged alike.
    #[test]
    fn unacked_bytes_is_the_exact_sum_of_what_is_unacknowledged() {
        let mut ack = AckWindow::new(1, 2);
        ack.ack_sync(1);
        for bytes in [206, 311_245, 14, 4_096] {
            ack.sent(bytes);
        }
        assert_in_step(&ack);
        assert_eq!(ack.unacked_bytes, 206 + 311_245 + 14 + 4_096);

        // Each ACK retires one window's worth, oldest first.
        assert!(ack.ack().is_some());
        assert_in_step(&ack);
        assert_eq!(ack.unacked_bytes, 14 + 4_096);
        assert!(ack.ack().is_some());
        assert_in_step(&ack);
        assert_eq!(ack.unacked, 0);
        assert_eq!(ack.unacked_bytes, 0, "every window acknowledged");
    }

    /// The length queue must not drift out of step with the message
    /// count on the paths where an `ACK` retires nothing, or less than
    /// a window.
    #[test]
    fn unacked_bytes_survives_the_acks_that_retire_nothing() {
        // An ACK before ACK_SYNC counts for nothing.
        let mut unsynced = AckWindow::new(1, 2);
        unsynced.sent(900);
        unsynced.sent(10);
        unsynced.ack();
        assert_in_step(&unsynced);
        assert_eq!(unsynced.unacked_bytes, 910);

        // A window of zero acknowledges nothing, so nothing retires.
        let mut zero = AckWindow::new(1, 0);
        zero.ack_sync(1);
        zero.sent(900);
        zero.ack();
        assert_in_step(&zero);
        assert_eq!(zero.unacked_bytes, 900);

        // More ACKs than windows sent empty the queue and stop there.
        let mut over = AckWindow::new(1, 20);
        over.ack_sync(1);
        over.sent(900);
        over.sent(10);
        over.ack();
        assert_in_step(&over);
        assert_eq!(over.unacked, 0, "acks saturate at zero");
        assert_eq!(over.unacked_bytes, 0);
        over.ack();
        assert_in_step(&over);
        assert_eq!(over.unacked_bytes, 0);
    }
}
