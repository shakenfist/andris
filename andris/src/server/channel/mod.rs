//! One linked channel: its socket, message framing, and the messages
//! every channel handles alike. SPICE's ack window, and the waits that
//! hold a handler to it, are in [`ack`].
//!
//! # The task model
//!
//! Each channel runs in one task, which owns its [`ChannelConn`] and so
//! the whole socket. A handler loops on `tokio::select!` over
//! [`ChannelConn::recv`] (which is cancel-safe) and its own timers or
//! watch receivers, and sends from the select arms. Nothing else writes
//! to the socket: the messages handled for every channel here (`PONG`,
//! `ACK_SYNC`, `ACK`, `DISCONNECTING`) need no reply.
//!
//! [`drive`] races the handler against its session's cancellation. A
//! cancelled session's handler is given [`CANCEL_CLOSE_GRACE`] to return
//! on its own, which [`ChannelConn::next_event`] arranges by reporting
//! the channel closed; only then is its future dropped. The handler owns
//! the socket, so that grace is the only chance to end the stream in an
//! orderly way rather than truncating it. It is a grace and not a
//! guarantee -- a handler waiting on something other than the client
//! cannot notice -- so cleanup a handler owes the desktop (releasing
//! held keys, say) still belongs in a `Drop` guard: that runs on every
//! exit path.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use shakenfist_spice_protocol::main_client;
use shakenfist_spice_protocol::messages::{
    AckSync, Disconnecting, Pong, ReceiveBuffer, ReceivedMessage, WireType, make_message,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tracing::{debug, info, warn};

use super::display::DisplayOptions;
use super::opcodes::ServerOpcode;
use super::session::{ClosedFirst, Session, SessionRegistry};
use crate::platform::Platform;

pub mod ack;

// Re-exported so that a channel asking for the usual window, and the
// documentation that points at it, need not name the submodule.
pub use ack::{ACK_WINDOW, AckWindow, MAX_UNACKED_MESSAGES};

/// How long one message may take to write before the channel is given
/// up as stalled.
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long [`drive`] lets a cancelled session's handler return on its
/// own before dropping its future. Long enough for a handler blocked in
/// [`ChannelConn::next_event`] to end its stream in an orderly way
/// ([`CLOSE_NOTIFY_TIMEOUT`] fits inside it), and short enough to stay
/// inside both bounds on shutdown: [`GONE_GRACE`][crate::GONE_GRACE]
/// (one second, the tighter) when the desktop has gone, and
/// [`STOP_GRACE`][super::STOP_GRACE] for a signal. Channels do this in
/// parallel, so the bound does not grow with their number. The grace is
/// spent before the stop confirms that released keys reached the
/// desktop, not alongside it, so a channel that cannot notice
/// cancellation leaves `GONE_GRACE` about half a second for that.
pub const CANCEL_CLOSE_GRACE: Duration = Duration::from_millis(500);

/// How long one attempt at ending andris's side of a cancelled
/// channel's stream may take. Over TLS this write is the close-notify,
/// so a client that gets it reports an orderly close rather than a
/// truncated stream; a client that is gone, or whose socket will not
/// drain, is not worth waiting for. A handler whose `select!` drops
/// the call part way through resumes the shutdown with a fresh budget,
/// so what bounds the total is [`CANCEL_CLOSE_GRACE`], inside which
/// this fits.
pub const CLOSE_NOTIFY_TIMEOUT: Duration = Duration::from_millis(300);

/// The most client messages [`ChannelConn::wait_for_room`] holds for the
/// handler while it waits for `ACK`s. A client that sends more than this
/// while withholding `ACK`s is misbehaving, and the channel closes.
pub const MAX_PENDING: usize = 64;

/// How much the receive buffer grows by for each read.
const READ_CHUNK: usize = 16 * 1024;

/// The longest `PING` round trip recorded. The round trip is taken from
/// the timestamp the client echoes, so a longer one, like one from a
/// timestamp in the future, says only that the client sent a timestamp
/// andris never did, and is discarded rather than skewing the metrics.
pub const MAX_PLAUSIBLE_RTT: Duration = Duration::from_secs(60);

/// The round trip of a `PING` stamped `sent_ns` whose `PONG` arrived at
/// `now_ns`, both on the session clock, or `None` if it is implausible:
/// sent in the future, or longer than [`MAX_PLAUSIBLE_RTT`].
fn round_trip(now_ns: u64, sent_ns: u64) -> Option<Duration> {
    let rtt = Duration::from_nanos(now_ns.checked_sub(sent_ns)?);
    (rtt <= MAX_PLAUSIBLE_RTT).then_some(rtt)
}

/// A byte stream a channel runs over: TCP, TLS, or an in-memory pipe in
/// tests.
pub trait ChannelStream: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> ChannelStream for T {}

/// The capability words a client advertised in its link message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientCaps {
    pub common: Vec<u32>,
    pub channel: Vec<u32>,
}

impl ClientCaps {
    fn has_bit(words: &[u32], bit: u32) -> bool {
        words
            .get((bit / 32) as usize)
            .is_some_and(|word| word & (1 << (bit % 32)) != 0)
    }

    /// Whether common capability number `bit` is set; bit 32 is bit 0 of
    /// the second word.
    pub fn has_common_cap(&self, bit: u32) -> bool {
        Self::has_bit(&self.common, bit)
    }

    /// Whether channel capability number `bit` is set; bit 32 is bit 0 of
    /// the second word.
    pub fn has_channel_cap(&self, bit: u32) -> bool {
        Self::has_bit(&self.channel, bit)
    }

    /// Whether every bit of `mask` is set in the first channel
    /// capability word, the form ryll's `capabilities` constants take.
    pub fn has_channel_mask(&self, mask: u32) -> bool {
        self.channel.first().is_some_and(|word| word & mask == mask)
    }
}

/// What a channel handler is given besides its connection.
#[derive(Clone)]
pub struct ChannelContext {
    /// The session the channel belongs to.
    pub session: Arc<Session>,
    /// The desktop.
    pub platform: Platform,
    /// What the client advertised when it linked this channel.
    pub caps: ClientCaps,
    /// The channel id the client linked; always 0 today.
    pub channel_id: u8,
    /// How a display channel paces its frames, and whether it may send
    /// JPEG.
    pub display: DisplayOptions,
    /// Every session the server holds, so that a handler can tell how
    /// many clients are connected. It is read only through
    /// [`SessionRegistry::len`]: a handler that began or ended sessions
    /// from inside a message would be deciding who is connected while
    /// serving one of them.
    pub registry: Arc<SessionRegistry>,
}

/// Run `handler` on `conn` until it returns or the session is
/// cancelled. A cancelled handler is given [`CANCEL_CLOSE_GRACE`] to
/// return on its own, and is then dropped, closing the socket. A
/// session already cancelled on entry never polls the handler.
///
/// A handler that returns ends its channel by itself, and the session
/// notes it (see [`Session::note_closed`]). The first channel of the
/// session to close is logged at warn if an error closed it and at info
/// if the client did, since at the default log level that is all that
/// says why a session went; later closes are logged at debug. A replaced
/// session's channels are not noted: the replacement is why they close.
pub async fn drive<O, F, Fut>(ctx: ChannelContext, mut conn: ChannelConn<O>, handler: F)
where
    O: ServerOpcode,
    F: FnOnce(ChannelContext, ChannelConn<O>) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let session = ctx.session.clone();
    let channel = O::CHANNEL.name();
    // A session cancelled before its channel started never opened one:
    // polling the handler now would have it introduce itself to a client
    // andris has already finished with.
    if session.is_cancelled() {
        debug!(
            session = session.id(),
            channel, "session ended before the channel opened"
        );
        // Dropping the socket would truncate the stream just as a late
        // cancellation does.
        conn.send_close_notify().await;
        return;
    }
    debug!(session = session.id(), channel, "channel open");
    let handler = handler(ctx, conn);
    tokio::pin!(handler);
    // Only the handler owns the connection, so only the handler can end
    // the stream in an orderly way. On cancellation it is given
    // CANCEL_CLOSE_GRACE to return, which it does once `next_event`
    // reports the channel closed; dropping it here instead would
    // truncate the stream, which a client reports as a fault rather than
    // an orderly close (ryll#962). The result is taken out of the select
    // so that the grace can await the handler without `&mut handler`
    // being borrowed twice.
    let mut outcome = None;
    tokio::select! {
        biased;
        () = session.cancelled() => {}
        result = &mut handler => outcome = Some(result),
    }
    let Some(result) = outcome else {
        match tokio::time::timeout(CANCEL_CLOSE_GRACE, handler).await {
            Ok(result) => debug!(
                session = session.id(),
                channel,
                error = result.err().map(|e| format!("{e:#}")),
                "session ended; the channel closed itself"
            ),
            Err(_) => debug!(
                session = session.id(),
                channel,
                grace = ?CANCEL_CLOSE_GRACE,
                "session ended; the channel did not close in time, so its stream is cut short"
            ),
        }
        return;
    };
    let error = result.err().map(|e| format!("{e:#}"));
    // A replaced session's handlers end because andris took the session
    // away, which its replaced_by already says, not because the client
    // chose to or failed.
    if session.is_replaced() {
        debug!(
            session = session.id(),
            channel, error, "the replaced session's channel closed"
        );
        return;
    }
    let first = session.note_closed(ClosedFirst {
        channel,
        error: error.clone(),
    });
    match error {
        Some(error) if first => warn!(
            session = session.id(),
            channel, error, "channel closed with an error, the first of the session's to close"
        ),
        // Usually a knock-on effect of the first close.
        Some(error) => debug!(
            session = session.id(),
            channel, error, "channel closed with an error"
        ),
        None if first => info!(
            session = session.id(),
            channel, "the client closed the channel, the first of the session's to close"
        ),
        None => debug!(
            session = session.id(),
            channel, "the client closed the channel"
        ),
    }
}

/// One message read from the client.
enum Event {
    /// A message for the channel's handler.
    Channel(ReceivedMessage),
    /// A common message, already handled.
    Common,
    /// The channel is closed: the client closed it or sent
    /// `DISCONNECTING`, or the session was cancelled.
    Closed,
}

/// What [`ChannelConn::handle_common`] did with a message.
enum Common {
    /// It was a common message, now handled.
    Handled,
    /// The client is disconnecting.
    Close,
    /// It is the channel's own message.
    Channel,
}

/// A linked, authenticated channel: its socket, receive buffer and ack
/// window. `O` is the channel's opcode enum, so it can send only that
/// channel's messages.
pub struct ChannelConn<O: ServerOpcode> {
    stream: Box<dyn ChannelStream>,
    buf: ReceiveBuffer,
    pending: VecDeque<ReceivedMessage>,
    ack: Option<AckWindow>,
    /// When the wait for the ack window in progress began, if there is
    /// one. Held here rather than in [`ChannelConn::wait_for_room`]'s own
    /// frame so that a wait a `select!` arm cancelled, and the next pass
    /// round resumed, stays one episode instead of losing the time
    /// already waited.
    waiting_since: Option<Instant>,
    /// When the wait in progress for a handler's own pacing began, if
    /// there is one, as `waiting_since` holds the ack window's. Held
    /// here for the same reason, and ended by
    /// [`ChannelConn::budget_wait_over`] rather than by an `ACK`,
    /// because what the handler waits for is the handler's own.
    budget_since: Option<Instant>,
    /// The framed bytes of every message sent on this channel, from
    /// which a handler sizes a run of its own messages: the display
    /// loop takes the difference across a frame.
    sent_bytes: u64,
    /// How many `ACK`s the client has sent, so that a handler waiting
    /// for one can tell it has arrived.
    acks: u64,
    session: Arc<Session>,
    closed: bool,
    /// Set when the session's cancellation closed the channel, and
    /// cleared once the stream's shutdown has finished, failed or timed
    /// out. `next_event` is cancel-safe, so a call dropped inside the
    /// shutdown leaves it set for the next call to finish.
    notify_owed: bool,
    /// Whether `closed` is andris ending the session rather than the
    /// client ending the channel. Recorded where the two are told
    /// apart, because by the time a caller reports a closed channel the
    /// session is usually cancelled either way: the client's own
    /// disconnect ends the session through its main channel.
    closed_by_cancel: bool,
    ignored: HashSet<u16>,
    _opcode: PhantomData<O>,
}

impl<O: ServerOpcode> ChannelConn<O> {
    pub fn new(stream: impl ChannelStream + 'static, session: Arc<Session>) -> Self {
        Self {
            stream: Box::new(stream),
            buf: ReceiveBuffer::new(),
            pending: VecDeque::new(),
            ack: None,
            waiting_since: None,
            budget_since: None,
            sent_bytes: 0,
            acks: 0,
            session,
            closed: false,
            notify_owed: false,
            closed_by_cancel: false,
            ignored: HashSet::new(),
            _opcode: PhantomData,
        }
    }

    /// Frame `body` as an `op` message and write it. Not cancel-safe: a
    /// partial write leaves the stream mid-message, so call it from a
    /// select arm's body, not as a branch. Once the session is cancelled
    /// [`ChannelConn::recv`] ends the stream, and a write after that is
    /// expected to fail.
    pub async fn send(&mut self, op: O, body: &[u8]) -> Result<()> {
        ensure!(
            u32::try_from(body.len()).is_ok(),
            "a {op:?} body of {} bytes is too long to frame",
            body.len()
        );
        let message = make_message(op.code(), body);
        let stream = &mut self.stream;
        tokio::time::timeout(WRITE_TIMEOUT, async {
            stream.write_all(&message).await?;
            stream.flush().await
        })
        .await
        .with_context(|| format!("writing {op:?} timed out"))?
        .with_context(|| format!("writing {op:?}"))?;
        if let Some(ack) = &mut self.ack {
            ack.sent(u32::try_from(message.len()).unwrap_or(u32::MAX));
        }
        let framed = message.len() as u64;
        self.sent_bytes = self.sent_bytes.saturating_add(framed);
        self.session.counters().bytes_sent(O::CHANNEL, framed);
        Ok(())
    }

    /// Write `message` as an `op` message.
    pub async fn send_msg<T: WireType>(&mut self, op: O, message: &T) -> Result<()> {
        let mut body = Vec::new();
        message.write(&mut body);
        self.send(op, &body).await
    }

    /// The next message for the handler, or `None` once the channel is
    /// closed: the client has closed it or sent `DISCONNECTING`, or the
    /// session has been cancelled. Cancellation is how a handler is
    /// told to return, so `None` is not only the client's doing, and
    /// for it this call ends andris's side of the stream before
    /// returning -- up to [`CLOSE_NOTIFY_TIMEOUT`], which is the one
    /// case where it does not return promptly.
    ///
    /// `PONG`, `ACK_SYNC`, `ACK` and `DISCONNECTING` are handled here and
    /// never returned. Everything else is, including opcodes andris does
    /// not know; pass those to [`ChannelConn::ignore`].
    ///
    /// Cancel-safe: a message is either returned or left buffered, and a
    /// call dropped during that shutdown leaves it for the next.
    pub async fn recv(&mut self) -> Result<Option<ReceivedMessage>> {
        if let Some(message) = self.pending.pop_front() {
            return Ok(Some(message));
        }
        loop {
            match self.next_event().await? {
                Event::Channel(message) => return Ok(Some(message)),
                Event::Common => {}
                Event::Closed => return Ok(None),
            }
        }
    }

    /// Close the channel in an orderly way: end andris's side of the
    /// stream, then read and discard whatever the client sends until it
    /// closes its side. Dropping a socket with unread data in it resets
    /// the connection, and a reset can discard what andris last sent
    /// before the client has read it. Not cancel-safe, and it waits as
    /// long as the client keeps the channel open, so the caller bounds it.
    ///
    /// What the client sends meanwhile is thrown away unparsed, so even a
    /// malformed message cannot make the close an error, and an error
    /// reading means only that the client has gone.
    pub async fn close(&mut self) -> Result<()> {
        self.stream
            .shutdown()
            .await
            .with_context(|| format!("closing the {} channel", O::CHANNEL.name()))?;
        let mut discard = [0u8; 4096];
        loop {
            match self.stream.read(&mut discard).await {
                Ok(0) | Err(_) => return Ok(()),
                Ok(_) => {}
            }
        }
    }

    /// End andris's side of the stream and go, for a channel whose
    /// session has been cancelled. Unlike [`ChannelConn::close`] it does
    /// not wait for the client to close its side, so a departing client
    /// cannot hold the shutdown open. That makes it best-effort: the
    /// socket is dropped next, and one dropped with unread data resets
    /// the connection (see [`ChannelConn::close`]), which can discard the
    /// close-notify before a slow client has read it. So after the
    /// shutdown it discards what the client sends until the client closes
    /// its side, all within [`CLOSE_NOTIFY_TIMEOUT`], to drop the socket
    /// with an empty receive queue.
    ///
    /// Failing to end the stream is logged and not returned. The session
    /// is over either way, and a client that has already gone is the
    /// usual reason.
    async fn send_close_notify(&mut self) {
        let channel = O::CHANNEL.name();
        let stream = &mut self.stream;
        let outcome = tokio::time::timeout(CLOSE_NOTIFY_TIMEOUT, async {
            stream.shutdown().await?;
            let mut discard = [0u8; 4096];
            while let Ok(n) = stream.read(&mut discard).await {
                if n == 0 {
                    break;
                }
            }
            Ok::<(), std::io::Error>(())
        })
        .await;
        self.notify_owed = false;
        match outcome {
            Ok(Ok(())) => debug!(
                session = self.session.id(),
                channel, "the channel's stream was closed in an orderly way"
            ),
            Ok(Err(e)) => debug!(
                session = self.session.id(),
                channel,
                error = %e,
                "could not close the channel's stream in an orderly way"
            ),
            Err(_) => debug!(
                session = self.session.id(),
                channel,
                timeout = ?CLOSE_NOTIFY_TIMEOUT,
                "closing the channel's stream in an orderly way timed out"
            ),
        }
    }

    /// Log, once per opcode, that a message was read and ignored.
    pub fn ignore(&mut self, message: &ReceivedMessage) {
        let code = message.header.message_type;
        if self.ignored.insert(code) {
            debug!(
                session = self.session.id(),
                channel = O::CHANNEL.name(),
                opcode = code,
                name = O::ryll_client_name(code),
                size = message.header.message_size,
                "ignoring a client message (logged once per opcode)"
            );
        }
    }

    /// Read one message and ignore it, for a channel with nothing to
    /// say back to its client. `false` once the channel has closed, when
    /// the caller is done -- on any of the grounds
    /// [`ChannelConn::recv`] returns `None` for, cancellation included.
    ///
    /// The cursor and playback channels both sit in a `select!` whose
    /// other arm does the channel's real work, and both treat everything
    /// the client sends the same way: this is that arm, so the policy is
    /// in one place rather than written out beside each of them.
    pub async fn recv_and_ignore(&mut self) -> Result<bool> {
        match self.recv().await? {
            Some(message) => {
                self.ignore(&message);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Whether the client has sent anything this connection has read but
    /// [`ChannelConn::recv`] has not yet returned or handled: a message,
    /// or part of one. False once andris has caught up with everything
    /// read from the socket, though more may be waiting in it.
    pub fn has_unread(&self) -> bool {
        !self.pending.is_empty() || !self.buf.is_empty()
    }

    /// The framed bytes of everything sent on this channel so far,
    /// headers included. It only ever grows, so a handler measures what
    /// a run of its own messages cost by the difference across it.
    pub fn sent_bytes(&self) -> u64 {
        self.sent_bytes
    }

    /// The session this channel belongs to.
    pub fn session(&self) -> &Arc<Session> {
        &self.session
    }

    /// Read the next message, handling it here if it is a common one.
    ///
    /// Cancel-safe: there is no await between taking a message off the
    /// buffer and returning it.
    async fn next_event(&mut self) -> Result<Event> {
        if self.closed {
            // A cancel-safe caller may have dropped the previous call
            // part way through ending the stream; finish it, since the
            // shutdown resumes where it stopped.
            if self.notify_owed {
                self.send_close_notify().await;
            }
            return Ok(Event::Closed);
        }
        loop {
            if let Some(message) = self
                .buf
                .take_message(O::MAX_CLIENT_BODY)
                .with_context(|| format!("reading the {} channel", O::CHANNEL.name()))?
            {
                // Every message on every channel of the session passes
                // here, so this is the one place that sees a client
                // still talking. It is stamped before the message is
                // classified because the common ones are handled below
                // and never returned: stamping where a handler receives
                // a message would miss every `PONG`, which is all an
                // idle client sends.
                self.session.heard();
                return Ok(match self.handle_common(&message)? {
                    Common::Handled => Event::Common,
                    Common::Close => {
                        self.closed = true;
                        self.notify_owed = true;
                        self.send_close_notify().await;
                        Event::Closed
                    }
                    Common::Channel => Event::Channel(message),
                });
            }
            let mut chunk = [0u8; READ_CHUNK];
            // The handler owns the socket, so a session cancelled while
            // the channel waits for its client is reported here as a
            // close rather than left for `drive` to cut short: that
            // returns the handler, which lets this end the stream in an
            // orderly way. The arm yields no borrow of its own, because
            // the read arm holds `self.stream` until the select is over.
            let read = tokio::select! {
                biased;
                () = self.session.cancelled() => None,
                read = self.stream.read(&mut chunk) => Some(
                    read.with_context(|| format!("reading the {} channel", O::CHANNEL.name()))?,
                ),
            };
            let Some(read) = read else {
                self.closed = true;
                self.closed_by_cancel = true;
                self.notify_owed = true;
                self.send_close_notify().await;
                return Ok(Event::Closed);
            };
            self.buf.extend_from_slice(&chunk[..read]);
            if read == 0 {
                if !self.buf.is_empty() {
                    debug!(
                        channel = O::CHANNEL.name(),
                        bytes = self.buf.len(),
                        "the client closed the channel mid-message"
                    );
                }
                self.closed = true;
                return Ok(Event::Closed);
            }
        }
    }

    /// Handle the messages every channel shares.
    fn handle_common(&mut self, message: &ReceivedMessage) -> Result<Common> {
        let channel = O::CHANNEL.name();
        match message.header.message_type {
            main_client::PONG => {
                let pong = Pong::decode(message.payload()).context("a malformed PONG")?;
                match round_trip(self.session.clock_ns(), pong.timestamp) {
                    Some(rtt) => {
                        self.session.counters().ping_round_trip(rtt);
                        debug!(
                            channel,
                            id = pong.id,
                            rtt_us = rtt.as_micros(),
                            "PONG round trip"
                        );
                    }
                    None => debug!(
                        channel,
                        id = pong.id,
                        timestamp = pong.timestamp,
                        "a PONG with an implausible timestamp; not recorded"
                    ),
                }
                Ok(Common::Handled)
            }
            main_client::ACK_SYNC => {
                let sync = AckSync::decode(message.payload()).context("a malformed ACK_SYNC")?;
                match &mut self.ack {
                    Some(ack) => ack.ack_sync(sync.generation),
                    None => debug!(channel, "ACK_SYNC on a channel without acks; ignored"),
                }
                Ok(Common::Handled)
            }
            main_client::ACK => {
                self.acks = self.acks.saturating_add(1);
                // An unearned `ACK` opens both gates, so a client sending
                // them faster than it reads makes `server_drops` read zero
                // while the channel outruns it. It is not refused -- the
                // client only removes its own protection -- but say so.
                if self.ack.as_ref().is_some_and(AckWindow::ack_unearned) {
                    debug!(
                        session = self.session.id(),
                        "an ACK arrived with no window outstanding"
                    );
                }
                if let Some(lag) = self.ack.as_mut().and_then(AckWindow::ack) {
                    self.session.counters().ack_lag(lag);
                }
                // The only place room appears, so the `ACK` that leaves
                // room records the wait it ended, wherever that wait was
                // taken; see `wait_for_room`. Timing it here rather than
                // where the wait returns keeps a cancelled and resumed
                // wait one episode, and charges nothing for the work the
                // waiter does before it notices.
                //
                // The episode ends when the `ACK` is read, not when it
                // arrived, so time the channel spent elsewhere with an
                // `ACK` already in the socket counts as waiting. The
                // window is what sent it elsewhere, so that is the right
                // reading, and it is small: an arm that cancels a wait
                // either only sets a flag or returns at once while the
                // window is full, as `Display::scrub` does.
                if self.ack.as_ref().is_none_or(AckWindow::may_send)
                    && let Some(since) = self.waiting_since.take()
                {
                    self.session.counters().window_wait(since.elapsed());
                }
                Ok(Common::Handled)
            }
            main_client::DISCONNECTING => {
                match Disconnecting::decode(message.payload()) {
                    Ok(disconnecting) => debug!(
                        channel,
                        reason = ?disconnecting.reason_kind(),
                        "the client is disconnecting"
                    ),
                    Err(_) => debug!(channel, "the client is disconnecting"),
                }
                Ok(Common::Close)
            }
            _ => Ok(Common::Channel),
        }
    }
}

#[cfg(test)]
mod tests;
