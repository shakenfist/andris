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

/// How long ending andris's side of a cancelled channel's stream may
/// take. Over TLS this write is the close-notify, so a client that gets
/// it reports an orderly close rather than a truncated stream; a client
/// that is gone, or whose socket will not drain, is not worth waiting
/// for. Within [`CANCEL_CLOSE_GRACE`].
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

impl ChannelContext {
    /// Return once the session has been cancelled. Cancel-safe. A handler
    /// need not watch for this: [`ChannelConn::recv`] reports the channel
    /// closed when it happens, and [`drive`] drops a handler that has not
    /// returned within [`CANCEL_CLOSE_GRACE`] of it.
    pub async fn cancelled(&self) {
        self.session.cancelled().await
    }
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
    /// The client closed the channel or sent `DISCONNECTING`.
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

    /// The next message for the handler, or `None` once the client has
    /// closed the channel or sent `DISCONNECTING`.
    ///
    /// `PONG`, `ACK_SYNC`, `ACK` and `DISCONNECTING` are handled here and
    /// never returned. Everything else is, including opcodes andris does
    /// not know; pass those to [`ChannelConn::ignore`].
    ///
    /// Cancel-safe: a message is either returned or left buffered.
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
    /// not wait for the client to close its side: andris is shutting the
    /// session down, so there is nothing further to read and nothing
    /// left to lose to a reset, and a departing client must not be able
    /// to hold the shutdown open.
    ///
    /// Failing to end the stream is logged and not returned. The session
    /// is over either way, and a client that has already gone is the
    /// usual reason.
    async fn send_close_notify(&mut self) {
        let channel = O::CHANNEL.name();
        let outcome = tokio::time::timeout(CLOSE_NOTIFY_TIMEOUT, self.stream.shutdown()).await;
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
    /// the caller is done.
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
mod tests {
    use std::num::NonZeroUsize;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context as TaskContext, Poll};

    use super::*;
    use crate::platform::Size;
    use crate::platform::synthetic::SyntheticPlatform;
    use crate::server::opcodes::{
        AckedOpcode, CursorOpcode, DisplayOpcode, InputsOpcode, MainOpcode,
    };
    use crate::server::session::SessionRegistry;
    use shakenfist_spice_protocol::display_client;
    use shakenfist_spice_protocol::messages::{MessageHeader, SetAck};
    use tokio::io::{DuplexStream, ReadBuf};

    const WAIT: Duration = Duration::from_secs(5);

    fn session() -> Arc<Session> {
        SessionRegistry::new(NonZeroUsize::new(1).unwrap())
            .begin("192.0.2.1:5900".parse().unwrap())
            .unwrap()
    }

    fn pair<O: ServerOpcode>() -> (ChannelConn<O>, DuplexStream) {
        let (server, client) = tokio::io::duplex(1 << 20);
        (ChannelConn::new(server, session()), client)
    }

    /// A stream that records whether andris ended its side. Over TLS that
    /// write is the close-notify, and a duplex pipe cannot tell an
    /// orderly close from a dropped socket -- both read as end of file --
    /// so the flag is what the shutdown tests assert on.
    struct RecordsShutdown {
        inner: DuplexStream,
        shut_down: Arc<AtomicBool>,
        polled: AtomicBool,
    }

    impl AsyncRead for RecordsShutdown {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for RecordsShutdown {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<std::io::Result<()>> {
            // Pending once, because a duplex pipe shuts down on the first
            // poll and a TLS stream does not: it has a close-notify to
            // write and flush. Without this a grace that only polls the
            // close would look like one that lets it finish.
            if !self.polled.swap(true, Ordering::SeqCst) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            let done = Pin::new(&mut self.inner).poll_shutdown(cx);
            // Recorded on completion, so the flag means the stream was
            // ended, not merely that ending it was begun.
            if matches!(done, Poll::Ready(Ok(()))) {
                self.shut_down.store(true, Ordering::SeqCst);
            }
            done
        }
    }

    /// A channel whose stream records its shutdown, with the session it
    /// belongs to so that a test can cancel it.
    fn pair_recording<O: ServerOpcode>()
    -> (ChannelConn<O>, DuplexStream, Arc<Session>, Arc<AtomicBool>) {
        let (server, client) = tokio::io::duplex(1 << 20);
        let shut_down = Arc::new(AtomicBool::new(false));
        let session = session();
        let stream = RecordsShutdown {
            inner: server,
            shut_down: shut_down.clone(),
            polled: AtomicBool::new(false),
        };
        (
            ChannelConn::new(stream, session.clone()),
            client,
            session,
            shut_down,
        )
    }

    fn context(session: Arc<Session>) -> ChannelContext {
        let platform = SyntheticPlatform::new(Size {
            width: 16,
            height: 16,
        })
        .unwrap();
        ChannelContext {
            session,
            platform: platform.platform(),
            caps: ClientCaps::default(),
            channel_id: 0,
            display: DisplayOptions::default(),
            registry: Arc::new(SessionRegistry::new(NonZeroUsize::new(1).unwrap())),
        }
    }

    /// Send empty `op` messages until `unacked` of them are
    /// unacknowledged, counting `SET_ACK` and anything already sent.
    async fn send_until_unacked<O: AckedOpcode>(conn: &mut ChannelConn<O>, op: O, unacked: u64) {
        while conn.unacked() < unacked {
            conn.send(op, &[]).await.unwrap();
        }
        assert_eq!(conn.unacked(), unacked);
    }

    async fn client_send(client: &mut DuplexStream, opcode: u16, body: &[u8]) {
        client.write_all(&make_message(opcode, body)).await.unwrap();
    }

    async fn client_send_msg<T: WireType>(client: &mut DuplexStream, opcode: u16, message: &T) {
        let mut body = Vec::new();
        message.write(&mut body);
        client_send(client, opcode, &body).await;
    }

    /// Read one framed message the server sent.
    async fn client_recv(client: &mut DuplexStream) -> (u16, Vec<u8>) {
        let mut header = [0u8; MessageHeader::SIZE];
        client.read_exact(&mut header).await.unwrap();
        let header = MessageHeader::read(&header).unwrap();
        let mut body = vec![0; header.message_size as usize];
        client.read_exact(&mut body).await.unwrap();
        (header.message_type, body)
    }

    /// `close` ends andris's side at once, so the client reads what was
    /// sent and then end of file. It discards what the client sends
    /// meanwhile, even a message too large to accept, and returns only
    /// once the client closes its side.
    #[tokio::test]
    async fn close_waits_for_the_client_to_close() {
        let (mut conn, mut client) = pair::<MainOpcode>();
        conn.send(MainOpcode::Ping, b"last").await.unwrap();
        let closing = tokio::spawn(async move { conn.close().await });

        assert_eq!(
            client_recv(&mut client).await,
            (MainOpcode::Ping.code(), b"last".to_vec())
        );
        let mut rest = [0u8; 1];
        let read = tokio::time::timeout(WAIT, client.read(&mut rest))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(read, 0, "andris's side is not closed");

        client_send(&mut client, 999, b"discarded").await;
        client_send(&mut client, 999, &vec![0; MainOpcode::MAX_CLIENT_BODY + 1]).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !closing.is_finished(),
            "close returned before the client closed"
        );

        drop(client);
        tokio::time::timeout(WAIT, closing)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    /// A session cancelled while a channel waits for its client ends
    /// andris's side of the stream before the channel reports itself
    /// closed, so that a client sees an orderly close.
    #[tokio::test]
    async fn a_cancelled_session_closes_its_stream_in_an_orderly_way() {
        let (mut conn, _client, session, shut_down) = pair_recording::<MainOpcode>();
        let waiting = tokio::spawn(async move { conn.recv().await });
        // Let the channel reach the read it is cancelled out of.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !shut_down.load(Ordering::SeqCst),
            "closed before cancelling"
        );

        session.cancel();

        let message = tokio::time::timeout(WAIT, waiting)
            .await
            .expect("the channel did not notice the cancellation")
            .unwrap()
            .unwrap();
        assert!(message.is_none(), "the channel reports itself closed");
        assert!(
            shut_down.load(Ordering::SeqCst),
            "andris ended its side of the stream"
        );
    }

    /// A stream whose shutdown never completes, as a client's socket that
    /// will not drain.
    struct StuckShutdown(DuplexStream);

    impl AsyncRead for StuckShutdown {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for StuckShutdown {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<std::io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }

        fn poll_shutdown(
            self: Pin<&mut Self>,
            _cx: &mut TaskContext<'_>,
        ) -> Poll<std::io::Result<()>> {
            Poll::Pending
        }
    }

    /// A shutdown that never finishes is abandoned after
    /// `CLOSE_NOTIFY_TIMEOUT`, and the channel still reports itself
    /// closed rather than holding the session open.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_that_never_finishes_is_abandoned() {
        let (server, _client) = tokio::io::duplex(1 << 20);
        let session = session();
        let mut conn = ChannelConn::<MainOpcode>::new(StuckShutdown(server), session.clone());
        session.cancel();

        let started = tokio::time::Instant::now();
        let message = tokio::time::timeout(CANCEL_CLOSE_GRACE, conn.recv())
            .await
            .expect("recv hung on a shutdown that never finishes")
            .unwrap();
        assert!(message.is_none(), "the channel reports itself closed");
        assert!(started.elapsed() >= CLOSE_NOTIFY_TIMEOUT);
    }

    /// A `recv` dropped part way through ending the stream, as a
    /// `select!` whose timer arm won would drop it, must not leave the
    /// stream unended: the next call finishes the shutdown.
    #[tokio::test]
    async fn a_dropped_recv_leaves_the_close_notify_to_the_next() {
        let (mut conn, _client, session, shut_down) = pair_recording::<MainOpcode>();
        session.cancel();
        // The first poll of the shutdown is Pending, so one poll of recv
        // is inside it when the future is dropped.
        tokio::select! {
            biased;
            _ = conn.recv() => panic!("the shutdown finished on its first poll"),
            () = std::future::ready(()) => {}
        }
        assert!(!shut_down.load(Ordering::SeqCst));

        let message = tokio::time::timeout(WAIT, conn.recv())
            .await
            .expect("the next recv did not finish")
            .unwrap();
        assert!(message.is_none());
        assert!(shut_down.load(Ordering::SeqCst), "the shutdown finished");
    }

    /// `drive` waits for a cancelled session's handler to return, so the
    /// handler -- which owns the socket -- gets to close it. Dropping the
    /// handler at once would truncate the stream instead.
    #[tokio::test]
    async fn drive_lets_a_cancelled_channel_close_itself() {
        let (conn, _client, session, shut_down) = pair_recording::<MainOpcode>();
        let returned = Arc::new(AtomicBool::new(false));
        let handler_returned = returned.clone();
        let driving = tokio::spawn(drive(
            context(session.clone()),
            conn,
            |_ctx, mut conn| async move {
                while conn.recv().await?.is_some() {}
                handler_returned.store(true, Ordering::SeqCst);
                Ok(())
            },
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;

        session.cancel();
        tokio::time::timeout(WAIT, driving).await.unwrap().unwrap();

        assert!(
            returned.load(Ordering::SeqCst),
            "the handler returned rather than being dropped"
        );
        assert!(
            shut_down.load(Ordering::SeqCst),
            "andris ended its side of the stream"
        );
    }

    /// A handler that cannot notice the cancellation is dropped once the
    /// grace is over, so one stuck channel cannot hold up the shutdown.
    #[tokio::test(start_paused = true)]
    async fn drive_drops_a_handler_that_does_not_close_in_time() {
        let (conn, _client, session, shut_down) = pair_recording::<MainOpcode>();
        let driving = tokio::spawn(drive(context(session.clone()), conn, |_ctx, _conn| async {
            std::future::pending::<()>().await;
            Ok(())
        }));
        tokio::task::yield_now().await;

        session.cancel();
        tokio::time::timeout(WAIT, driving).await.unwrap().unwrap();

        assert!(
            !shut_down.load(Ordering::SeqCst),
            "a handler that never reaches a read cannot close its stream"
        );
    }

    /// A session cancelled before its channel starts never opens one: the
    /// handler is not polled, so nothing introduces itself to a client
    /// andris has finished with.
    #[tokio::test]
    async fn drive_does_not_open_a_channel_for_an_already_cancelled_session() {
        let (conn, _client, session, shut_down) = pair_recording::<MainOpcode>();
        session.cancel();
        let polled = Arc::new(AtomicBool::new(false));
        let handler_polled = polled.clone();

        drive(context(session.clone()), conn, |_ctx, _conn| async move {
            handler_polled.store(true, Ordering::SeqCst);
            Ok(())
        })
        .await;

        assert!(!polled.load(Ordering::SeqCst), "the handler was not polled");
        assert!(
            shut_down.load(Ordering::SeqCst),
            "the stream was still ended in an orderly way"
        );
    }

    #[test]
    fn implausible_round_trips_are_discarded() {
        let second = 1_000_000_000;
        assert_eq!(
            round_trip(5 * second, 4 * second),
            Some(Duration::from_secs(1))
        );
        assert_eq!(round_trip(5, 5), Some(Duration::ZERO));
        assert_eq!(round_trip(4 * second, 5 * second), None, "the future");
        assert_eq!(
            round_trip(61 * second, second),
            Some(MAX_PLAUSIBLE_RTT),
            "exactly the limit"
        );
        assert_eq!(round_trip(62 * second, second), None, "over a minute");
        assert_eq!(round_trip(u64::MAX, 0), None);
    }

    #[tokio::test]
    async fn only_plausible_pongs_are_recorded() {
        let (mut conn, mut client) = pair::<DisplayOpcode>();
        for (id, timestamp) in [(1, u64::MAX), (2, 0)] {
            client_send_msg(&mut client, main_client::PONG, &Pong { id, timestamp }).await;
        }
        client_send(&mut client, display_client::INIT, &[0; 14]).await;
        let message = tokio::time::timeout(WAIT, conn.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(message.header.message_type, display_client::INIT);
        // Only the second: the session began moments ago.
        assert_eq!(conn.session().stats().ping.count, 1);
    }

    /// Anything the client sends says it is still there, so a message
    /// received stamps the session -- including a `PONG`, which is
    /// handled here and never reaches a handler, and is all a client
    /// watching an unchanging desktop sends.
    #[tokio::test(start_paused = true)]
    async fn a_message_received_stamps_the_session() {
        let quiet = Duration::from_secs(30);
        let (mut conn, mut client) = pair::<DisplayOpcode>();
        tokio::time::advance(quiet).await;
        assert_eq!(conn.session().quiet_for(), quiet, "nothing heard yet");

        let pong = Pong {
            id: 1,
            timestamp: 0,
        };
        client_send_msg(&mut client, main_client::PONG, &pong).await;
        let event = tokio::time::timeout(WAIT, conn.next_event())
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(event, Event::Common),
            "a PONG is handled here, not returned"
        );
        assert_eq!(conn.session().quiet_for(), Duration::ZERO);

        tokio::time::advance(quiet).await;
        client_send(&mut client, display_client::INIT, &[0; 14]).await;
        let message = tokio::time::timeout(WAIT, conn.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(message.header.message_type, display_client::INIT);
        assert_eq!(conn.session().quiet_for(), Duration::ZERO);
    }

    #[test]
    fn client_caps_bits() {
        let caps = ClientCaps {
            common: vec![0b1011],
            channel: vec![1 << 5, 1 << 1],
        };
        assert!(caps.has_common_cap(0));
        assert!(!caps.has_common_cap(2));
        assert!(caps.has_common_cap(3));
        assert!(!caps.has_common_cap(64));
        assert!(caps.has_channel_cap(5));
        assert!(caps.has_channel_cap(33));
        assert!(!caps.has_channel_cap(32));
        assert!(caps.has_channel_mask(1 << 5));
        assert!(!caps.has_channel_mask((1 << 5) | 1));
    }

    #[tokio::test]
    async fn send_frames_with_the_opcode() {
        let (mut conn, mut client) = pair::<InputsOpcode>();
        conn.send(InputsOpcode::MouseMotionAck, &[]).await.unwrap();
        conn.send(InputsOpcode::Init, &[1, 2, 3, 4]).await.unwrap();
        assert_eq!(
            client_recv(&mut client).await,
            (InputsOpcode::MouseMotionAck.code(), vec![])
        );
        assert_eq!(
            client_recv(&mut client).await,
            (InputsOpcode::Init.code(), vec![1, 2, 3, 4])
        );
    }

    #[tokio::test]
    async fn recv_handles_common_messages_and_returns_the_rest() {
        let (mut conn, mut client) = pair::<DisplayOpcode>();
        client_send_msg(
            &mut client,
            main_client::PONG,
            &Pong {
                id: 1,
                timestamp: 0,
            },
        )
        .await;
        client_send(&mut client, main_client::ACK, &[]).await;
        client_send_msg(
            &mut client,
            main_client::ACK_SYNC,
            &AckSync { generation: 1 },
        )
        .await;
        client_send(&mut client, display_client::INIT, &[9; 14]).await;
        client_send(&mut client, 999, &[]).await;

        let message = tokio::time::timeout(WAIT, conn.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(message.header.message_type, display_client::INIT);
        assert_eq!(message.payload(), &[9; 14]);
        let message = tokio::time::timeout(WAIT, conn.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(message.header.message_type, 999);
        conn.ignore(&message);

        drop(client);
        assert!(conn.recv().await.unwrap().is_none(), "EOF closes");
    }

    #[tokio::test]
    async fn disconnecting_closes_the_channel() {
        let (mut conn, mut client) = pair::<InputsOpcode>();
        client_send_msg(
            &mut client,
            main_client::DISCONNECTING,
            &Disconnecting {
                timestamp: 0,
                reason: 0,
            },
        )
        .await;
        client_send(&mut client, 101, &[]).await;
        assert!(conn.recv().await.unwrap().is_none());
        assert!(conn.recv().await.unwrap().is_none(), "stays closed");
    }

    #[tokio::test]
    async fn an_oversized_message_is_an_error() {
        let (mut conn, mut client) = pair::<CursorOpcode>();
        // Only the header: the limit is checked before the body arrives.
        let mut header = Vec::new();
        MessageHeader {
            message_type: 101,
            message_size: 4 * 1024 + 1,
        }
        .write(&mut header)
        .unwrap();
        client.write_all(&header).await.unwrap();
        assert!(conn.recv().await.is_err());
    }

    #[tokio::test]
    async fn recv_is_cancel_safe() {
        let (mut conn, mut client) = pair::<InputsOpcode>();
        // Half a message, then a cancelled recv, then the rest.
        let message = make_message(101, &[1, 2, 3]);
        client.write_all(&message[..4]).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), conn.recv())
                .await
                .is_err()
        );
        client.write_all(&message[4..]).await.unwrap();
        let got = tokio::time::timeout(WAIT, conn.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(got.payload(), &[1, 2, 3]);
    }

    /// What `send` charges the window is the framed length it wrote,
    /// `SET_ACK`'s own included, and the total returns to zero once the
    /// client has acknowledged every window.
    #[tokio::test]
    async fn unacked_bytes_counts_framed_lengths_and_returns_to_zero() {
        let header = MessageHeader::SIZE as u64;
        let (mut conn, mut client) = pair::<CursorOpcode>();
        assert_eq!(conn.unacked_bytes(), 0, "nothing counts before SET_ACK");
        conn.start_acks(2).await.unwrap();
        assert_eq!(conn.unacked_bytes(), header + SetAck::SIZE as u64);

        // Two windows of mixed sizes: a draw-sized message, a small one
        // and an empty one.
        for body in [vec![0; 200_000], vec![0; 300], Vec::new()] {
            conn.send(CursorOpcode::Set, &body).await.unwrap();
        }
        assert_eq!(conn.unacked(), 4);
        assert_eq!(
            conn.unacked_bytes(),
            4 * header + SetAck::SIZE as u64 + 200_000 + 300
        );

        // Both windows acknowledged, read by one recv.
        client_send_msg(
            &mut client,
            main_client::ACK_SYNC,
            &AckSync { generation: 1 },
        )
        .await;
        for _ in 0..2 {
            client_send(&mut client, main_client::ACK, &[]).await;
        }
        client_send(&mut client, 101, &[7]).await;
        let kept = tokio::time::timeout(WAIT, conn.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(kept.payload(), &[7]);
        assert_eq!(conn.unacked(), 0);
        assert_eq!(conn.unacked_bytes(), 0);
    }

    #[tokio::test]
    async fn wait_for_room_waits_for_acks_and_keeps_messages() {
        let (mut conn, mut client) = pair::<CursorOpcode>();
        conn.start_acks(2).await.unwrap();
        let (opcode, body) = client_recv(&mut client).await;
        assert_eq!(opcode, CursorOpcode::SetAck.code());
        assert_eq!(
            SetAck::decode(&body).unwrap(),
            SetAck {
                generation: 1,
                window: 2
            }
        );
        // SET_ACK counts towards the ceiling, so it is one of the
        // messages this fills to it.
        send_until_unacked(&mut conn, CursorOpcode::Set, MAX_UNACKED_MESSAGES).await;
        assert!(!conn.may_send());

        // A channel message, then the ACK_SYNC and an ACK, arrive while
        // the server waits.
        let waiter = tokio::spawn(async move {
            conn.wait_for_room().await.unwrap();
            conn
        });
        client_send(&mut client, 101, &[7]).await;
        client_send_msg(
            &mut client,
            main_client::ACK_SYNC,
            &AckSync { generation: 1 },
        )
        .await;
        client_send(&mut client, main_client::ACK, &[]).await;
        let mut conn = tokio::time::timeout(WAIT, waiter).await.unwrap().unwrap();
        assert!(conn.may_send());
        assert_eq!(
            conn.unacked(),
            MAX_UNACKED_MESSAGES - 2,
            "one ACK retired the window of two"
        );
        let kept = conn.recv().await.unwrap().unwrap();
        assert_eq!(kept.payload(), &[7], "the message that arrived is kept");
        let waits = conn.session().stats().window_wait;
        assert_eq!(waits.count, 1, "the wait was recorded");
        assert!(waits.total > Duration::ZERO);
    }

    /// One wait is one episode however many times it is cancelled and
    /// resumed, however many `ACK`s arrive before the window opens, and
    /// whoever reads the `ACK` that opens it -- which is why its start is
    /// kept on the connection rather than in `wait_for_room`'s frame, and
    /// why it is the `ACK` that records it.
    #[tokio::test]
    async fn a_wait_is_one_episode_ended_by_the_ack_that_opens_the_window() {
        let (mut conn, mut client) = pair::<CursorOpcode>();
        conn.start_acks(1).await.unwrap();
        client_recv(&mut client).await;
        // Two over the ceiling, so that the first two ACKs each retire
        // one message and leave the window full.
        send_until_unacked(&mut conn, CursorOpcode::Set, MAX_UNACKED_MESSAGES + 2).await;
        assert!(!conn.may_send());
        client_send_msg(
            &mut client,
            main_client::ACK_SYNC,
            &AckSync { generation: 1 },
        )
        .await;

        // A wait that blocks with nothing to read, cancelled. Then two
        // more, each reading an ACK that frees one message and leaves
        // the window full, so neither ends the wait.
        let slice = Duration::from_millis(50);
        let mut slices = 1;
        assert!(
            tokio::time::timeout(slice, conn.wait_for_room())
                .await
                .is_err()
        );
        for expect in [MAX_UNACKED_MESSAGES + 1, MAX_UNACKED_MESSAGES] {
            client_send(&mut client, main_client::ACK, &[]).await;
            assert!(
                tokio::time::timeout(slice, conn.wait_for_room())
                    .await
                    .is_err(),
                "{expect} unacked is still at the ceiling"
            );
            slices += 1;
            assert_eq!(conn.unacked(), expect, "the ACK was read");
            assert_eq!(
                conn.session().stats().window_wait.count,
                0,
                "the window has not opened, so nothing is recorded yet"
            );
        }
        client_send(&mut client, main_client::ACK, &[]).await;

        // The ACK that does open it is read by recv, not wait_for_room,
        // and records the whole wait even so.
        client_send(&mut client, 101, &[7]).await;
        let kept = tokio::time::timeout(WAIT, conn.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(kept.payload(), &[7]);
        assert_eq!(conn.unacked(), MAX_UNACKED_MESSAGES - 1);
        assert!(conn.may_send());
        let waits = conn.session().stats().window_wait;
        assert_eq!(waits.count, 1, "one episode, not none and not three");
        assert!(
            waits.total >= slice * slices,
            "every cancelled slice counts: {:?}",
            waits.total
        );

        // A later wait that never blocks records nothing more.
        conn.wait_for_room().await.unwrap();
        assert_eq!(conn.session().stats().window_wait.count, 1);
    }

    #[tokio::test]
    async fn wait_for_room_caps_what_it_keeps() {
        let (mut conn, mut client) = pair::<CursorOpcode>();
        conn.start_acks(0).await.unwrap();
        send_until_unacked(&mut conn, CursorOpcode::Set, MAX_UNACKED_MESSAGES).await;
        assert!(
            !conn.may_send(),
            "a zero window never retires what it sends"
        );
        for _ in 0..=MAX_PENDING {
            client_send(&mut client, 101, &[]).await;
        }
        let result = tokio::time::timeout(WAIT, conn.wait_for_room())
            .await
            .unwrap();
        assert!(result.is_err());
        assert_eq!(
            conn.session().stats().window_wait.count,
            0,
            "a wait the client never ends is not recorded"
        );
    }

    /// A display channel waiting for acks when the session ends fails
    /// with the session-ended message, and ends its stream.
    #[tokio::test]
    async fn wait_for_room_ends_the_stream_when_the_session_is_cancelled() {
        let (mut conn, _client, session, shut_down) = pair_recording::<DisplayOpcode>();
        conn.start_acks(0).await.unwrap();
        send_until_unacked(&mut conn, DisplayOpcode::Mark, MAX_UNACKED_MESSAGES).await;
        session.cancel();
        let error = conn.wait_for_room().await.unwrap_err();
        assert!(
            format!("{error:#}").contains("session"),
            "names the session ending: {error:#}"
        );
        assert!(shut_down.load(Ordering::SeqCst), "the stream was ended");
    }

    #[tokio::test]
    async fn wait_for_room_fails_if_the_client_leaves() {
        let (mut conn, client) = pair::<DisplayOpcode>();
        conn.start_acks(0).await.unwrap();
        send_until_unacked(&mut conn, DisplayOpcode::Mark, MAX_UNACKED_MESSAGES).await;
        drop(client);
        assert!(conn.wait_for_room().await.is_err());
        assert_eq!(
            conn.session().stats().window_wait.count,
            0,
            "a wait the client never ends is not recorded"
        );
    }

    /// A new generation starts with nothing unacknowledged, so a wait in
    /// progress is over without an `ACK` -- and must not be charged to
    /// the new window by the first `ACK` that happens to arrive under it.
    #[tokio::test]
    async fn start_acks_discards_a_wait_in_progress() {
        let (mut conn, mut client) = pair::<CursorOpcode>();
        conn.start_acks(1).await.unwrap();
        client_recv(&mut client).await;
        send_until_unacked(&mut conn, CursorOpcode::Set, MAX_UNACKED_MESSAGES).await;
        assert!(!conn.may_send());

        // A wait that blocks with nothing to read, then cancelled, so a
        // start is marked and no ACK has ended it.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), conn.wait_for_room())
                .await
                .is_err()
        );

        // The new generation clears it. Its SET_ACK is the only message
        // unacknowledged, so there is room and nothing waits.
        conn.start_acks(1).await.unwrap();
        client_recv(&mut client).await;
        assert!(conn.may_send());
        client_send_msg(
            &mut client,
            main_client::ACK_SYNC,
            &AckSync { generation: 2 },
        )
        .await;
        client_send(&mut client, main_client::ACK, &[]).await;
        client_send(&mut client, 101, &[7]).await;
        let kept = tokio::time::timeout(WAIT, conn.recv())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(kept.payload(), &[7], "the ACK before it was read");
        assert_eq!(
            conn.session().stats().window_wait.count,
            0,
            "the discarded wait was not charged to the new window"
        );
    }
}
