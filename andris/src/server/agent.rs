//! The guest agent, which andris plays itself on the main channel.
//!
//! A SPICE server usually relays the main channel's `AGENT_DATA` to a
//! vdagent running in the guest. Andris runs inside the desktop it
//! exports, so it answers as the agent itself: [`Agent`] holds one main
//! channel's agent state, and the main channel hands it every agent
//! message. `MAIN_INIT` says the agent is connected, and it stays
//! connected for the life of the channel.
//!
//! # Flow control
//!
//! Agent data flows in chunks, each one `AGENT_DATA` of at most
//! [`MAX_CHUNK`] bytes. An agent message is a 20-byte header and a body,
//! cut into chunks as one byte stream, with the header at the start of
//! the first; a message never shares a chunk with another.
//!
//! - **Client to andris.** `MAIN_INIT` grants the client a window of
//!   [`AGENT_WINDOW`] chunks. Each `AGENT_DATA` uses one, and andris hands
//!   them back with `AGENT_TOKEN` once at least [`TOKEN_BATCH`] are owed
//!   and it has handled everything it has read from the client. A
//!   compliant client therefore always holds at least
//!   `AGENT_WINDOW - TOKEN_BATCH + 1` tokens while andris catches up, and
//!   never waits on a partial batch; a client that sends past its window
//!   in one burst is found out, because andris returns nothing until it
//!   has handled the burst.
//! - **Andris to client.** `AGENT_START` sets how many chunks the client
//!   will take, and each client `AGENT_TOKEN` adds to it. Andris sends one
//!   chunk per token and queues the rest, up to [`MAX_QUEUED`] bytes.
//!
//! A chunk with no token left, a chunk over [`MAX_CHUNK`] bytes, a header
//! with the wrong protocol, a malformed message, or a message over
//! [`MAX_AGENT_MESSAGE`] bytes closes the channel, as other malformed
//! input does. The one exception is clipboard data over the limit, which
//! is dropped with a warning: the reassembler skips its body without
//! keeping it.
//!
//! # What the agent does
//!
//! - **Capabilities.** On `AGENT_START` andris announces its
//!   capabilities and asks for the client's, and it answers a client
//!   announcement that asks for andris's. Clipboard messages wait for the
//!   client's announcement, since their layout depends on it.
//! - **Monitors config.** The first monitor's size goes to the platform's
//!   [`DisplayControl`], and the client is told with `REPLY` whether it
//!   was applied. A refusal is logged once per connection. A client may
//!   resize [`RESIZE_BURST`] times at once and once per
//!   [`RESIZE_REFILL`] after that; a size refused for arriving sooner
//!   than that is kept, replaced by each later one refused, and applied
//!   once the allowance refills, so that a client which streams
//!   configurations while its window is dragged ends at the size it
//!   settled on rather than at an intermediate one. While more
//!   than one client is connected the desktop's size is fixed: a config
//!   that would change it is refused, and the client is told why with a
//!   main-channel `NOTIFY`, once per spell of being refused. A config
//!   asking for the size the desktop already has is applied however many
//!   clients are connected, since that is all a client re-sending its
//!   configuration on a window event is asking for.
//! - **Clipboard.** The `CLIPBOARD` selection, as UTF-8 text, both ways.
//!   Andris fetches eagerly: when the client grabs with text, andris asks
//!   for it at once and puts it on the desktop; when the desktop's text
//!   changes, andris grabs on the client and answers its request from the
//!   text it holds. Text identical to the last text that crossed, in
//!   either direction, is dropped, which breaks the loop two clipboard
//!   bridges on one machine would otherwise make. The comparison has
//!   known gaps: text is recorded as crossed when it is handed to the
//!   desktop, so if the desktop then loses the race for the selection to
//!   another program, the same text copied on the client again is taken
//!   for an echo and does not cross until other text has. Text over
//!   [`MAX_CLIPBOARD_TEXT`] is dropped with a warning. A request for
//!   another selection or type is answered with an empty clipboard.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use shakenfist_spice_protocol::constants::vd_agent::{
    VD_AGENT_ANNOUNCE_CAPABILITIES, VD_AGENT_CAP_CLIPBOARD_BY_DEMAND,
    VD_AGENT_CAP_CLIPBOARD_SELECTION, VD_AGENT_CAP_GUEST_LINEEND_LF, VD_AGENT_CAP_MONITORS_CONFIG,
    VD_AGENT_CAP_REPLY, VD_AGENT_CLIPBOARD, VD_AGENT_CLIPBOARD_GRAB, VD_AGENT_CLIPBOARD_NONE,
    VD_AGENT_CLIPBOARD_RELEASE, VD_AGENT_CLIPBOARD_REQUEST, VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
    VD_AGENT_CLIPBOARD_UTF8_TEXT, VD_AGENT_ERROR, VD_AGENT_MAX_DATA_SIZE, VD_AGENT_MONITORS_CONFIG,
    VD_AGENT_REPLY, VD_AGENT_SUCCESS,
};
use shakenfist_spice_protocol::messages::agent_stream::{
    AgentMessage, AgentReassembler, AgentStreamItem,
};
use shakenfist_spice_protocol::messages::vd_agent::{
    AnnounceCapabilities, Clipboard as ClipboardData, ClipboardGrab, ClipboardRelease,
    ClipboardRequest, ClipboardWireType, MonitorsConfig, VdAgentMessageHeader, VdAgentReply,
};
use shakenfist_spice_protocol::messages::{AgentTokens, Notify, WireType};
use shakenfist_spice_protocol::{NotifySeverity, SpiceVisibility};
// The resize budget's clock, which is also the timer that waits for it
// to refill: one clock, so that a test can pause both together.
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::channel::ChannelConn;
use super::main_channel::SPICE_WARN_GENERAL;
use super::opcodes::MainOpcode;
use super::session::{Session, SessionRegistry};
use crate::platform::{
    Clipboard, ClipboardLease, ClipboardReceiver, DisplayControl, DisplayGeometry,
    MAX_CLIPBOARD_TEXT, Platform, Resize, Size, text_hash,
};

/// The agent chunks `MAIN_INIT` lets the client send before andris hands
/// any back, as spice-server grants.
pub const AGENT_WINDOW: u32 = 10;

/// How many tokens andris owes before it hands them back, as
/// spice-server batches them.
pub const TOKEN_BATCH: u32 = 5;

/// The largest `AGENT_DATA` body, in either direction: 2048 bytes,
/// including the agent message header on a message's first chunk.
pub const MAX_CHUNK: usize = VD_AGENT_MAX_DATA_SIZE as usize;

/// The largest agent message body andris accepts from the client: the
/// clipboard limit, and room for the clipboard message's own fields.
pub const MAX_AGENT_MESSAGE: usize = MAX_CLIPBOARD_TEXT + 4096;

/// The most agent data andris queues for a client that has run out of
/// tokens, in bytes: two messages of the largest size. A message that
/// would take the queue past it is dropped.
pub const MAX_QUEUED: usize = 2 * (MAX_AGENT_MESSAGE + VdAgentMessageHeader::SIZE);

/// The capabilities andris announces as the agent: `request` non-zero
/// asks the client for its own, and `clipboard` is whether a clipboard is
/// shared at all.
///
/// With no clipboard, none of the clipboard capabilities is announced, so
/// a client's "share clipboard" has nothing to act on rather than
/// appearing to work and dropping the text.
fn capabilities(request: u32, clipboard: bool) -> AnnounceCapabilities {
    let mut caps = AnnounceCapabilities {
        request,
        caps: Vec::new(),
    };
    for cap in [VD_AGENT_CAP_MONITORS_CONFIG, VD_AGENT_CAP_REPLY] {
        caps.set_capability(cap);
    }
    if clipboard {
        // Never VD_AGENT_CAP_CLIPBOARD_GRAB_SERIAL: it adds a serial to
        // every grab, which ryll's ClipboardGrab does not model, so andris
        // could neither read the client's grabs nor write its own.
        for cap in [
            VD_AGENT_CAP_CLIPBOARD_BY_DEMAND,
            VD_AGENT_CAP_CLIPBOARD_SELECTION,
            VD_AGENT_CAP_GUEST_LINEEND_LF,
        ] {
            caps.set_capability(cap);
        }
    }
    caps
}

/// Agent message `message_type` with `body`, cut into `AGENT_DATA` bodies
/// of at most [`MAX_CHUNK`] bytes, the header leading the first.
fn chunk_message(message_type: u32, body: &[u8]) -> Result<Vec<Vec<u8>>> {
    let size = u32::try_from(body.len())
        .with_context(|| format!("an agent message of {} bytes is too long", body.len()))?;
    let mut stream = Vec::with_capacity(VdAgentMessageHeader::SIZE + body.len());
    VdAgentMessageHeader::new(message_type, size).write(&mut stream);
    stream.extend_from_slice(body);
    Ok(stream.chunks(MAX_CHUNK).map(<[u8]>::to_vec).collect())
}

/// The size a monitors config asks for: its first monitor's. Fails unless
/// there is a monitor whose size has pixels, whose BGRX bytes fit a
/// `u32`, and which andris's frame limits allow.
fn requested_size(config: &MonitorsConfig) -> Result<Size> {
    let first = config
        .monitors
        .first()
        .context("a monitors config with no monitors")?;
    let size = Size {
        width: first.width,
        height: first.height,
    };
    ensure!(
        first
            .width
            .checked_mul(first.height)
            .and_then(|pixels| pixels.checked_mul(4))
            .is_some(),
        "a {size} monitor is too large"
    );
    size.check()?;
    Ok(size)
}

/// How many resizes a client may ask for in a burst, before
/// [`RESIZE_REFILL`] starts to apply. Three covers a client that sends a
/// configuration more than once as its window settles.
pub const RESIZE_BURST: u32 = 3;

/// How long one resize of the burst takes to come back. A resize
/// reconfigures the operator's real screen and makes the server
/// re-encode the whole desktop, so a client that wants to keep resizing
/// is held to one every couple of seconds. Only a resize that changes
/// the desktop costs a token; see [`ResizeBudget::refund`].
const RESIZE_REFILL: Duration = Duration::from_secs(2);

/// A token bucket over how often a client may resize the desktop:
/// [`RESIZE_BURST`] at once, and one more each [`RESIZE_REFILL`].
///
/// `take` is given the time rather than reading the clock, so that tests
/// can drive it without waiting.
#[derive(Debug)]
struct ResizeBudget {
    /// Resizes available now.
    tokens: u32,
    /// When the last token was added, or the bucket was created.
    refilled: Instant,
}

impl ResizeBudget {
    fn new(now: Instant) -> Self {
        Self {
            tokens: RESIZE_BURST,
            refilled: now,
        }
    }

    /// Spend one resize, if there is one to spend at `now`.
    fn take(&mut self, now: Instant) -> bool {
        let earned =
            now.saturating_duration_since(self.refilled).as_nanos() / RESIZE_REFILL.as_nanos();
        if earned >= u128::from(RESIZE_BURST) {
            self.tokens = RESIZE_BURST;
            self.refilled = now;
        } else if earned > 0 {
            // Below RESIZE_BURST, so both of these are in range.
            let earned = u32::try_from(earned).unwrap_or(RESIZE_BURST);
            self.tokens = self.tokens.saturating_add(earned).min(RESIZE_BURST);
            self.refilled += RESIZE_REFILL * earned;
        }
        if self.tokens == 0 {
            return false;
        }
        self.tokens -= 1;
        true
    }

    /// When the next resize becomes available, which is in the past when
    /// one is available now.
    ///
    /// [`take`](Self::take) earns tokens lazily, so a bucket that has
    /// been idle holds fewer tokens than it has earned and its next
    /// refill has already passed; a caller waiting for this is then not
    /// kept waiting.
    fn next_refill(&self) -> Instant {
        if self.tokens > 0 {
            return self.refilled;
        }
        self.refilled + RESIZE_REFILL
    }

    /// Give back a resize that turned out to cost nothing, because the
    /// desktop was already the size the client asked for: nothing was
    /// reconfigured and nothing re-encoded, so it is not what this
    /// budget is here to limit.
    ///
    /// The cap cannot bind as this is called today, since every refund
    /// follows a [`take`](Self::take) that succeeded in the same
    /// request, so the count is at most back where it started. It is
    /// here so that the bucket still holds to [`RESIZE_BURST`] if a
    /// later caller refunds without having taken; a mutation test
    /// removing it survives, which is why it is said here rather than
    /// asserted in a test.
    fn refund(&mut self) {
        self.tokens = self.tokens.saturating_add(1).min(RESIZE_BURST);
    }
}

/// What came of a resize the client asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resized {
    /// The desktop is now the size asked for, or the nearest it allows.
    Applied,
    /// The desktop was already that size. The client is told it
    /// succeeded, as it has what it asked for, but it is charged no
    /// resize budget.
    Unchanged,
    /// The desktop would not, or could not, and the client is told so.
    Failed,
}

/// The client's agent window, as andris counts it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ClientWindow {
    /// Chunks the client may still send.
    left: u32,
    /// Chunks handled whose tokens andris has not yet handed back.
    owed: u32,
}

impl ClientWindow {
    fn new() -> Self {
        Self {
            left: AGENT_WINDOW,
            owed: 0,
        }
    }

    /// Account for a chunk arriving. Fails if the client had no token.
    fn take(&mut self) -> Result<()> {
        ensure!(
            self.left > 0,
            "the client sent AGENT_DATA with no agent token left"
        );
        self.left -= 1;
        Ok(())
    }

    /// A chunk has been handled, so its token is owed back.
    fn consumed(&mut self) {
        self.owed = self.owed.saturating_add(1);
    }

    /// Whether a batch is owed.
    fn owes(&self) -> bool {
        self.owed >= TOKEN_BATCH
    }

    /// Hand back every token owed, and return how many.
    fn hand_back(&mut self) -> u32 {
        let owed = std::mem::take(&mut self.owed);
        self.left = self.left.saturating_add(owed);
        owed
    }
}

/// Agent chunks waiting for the client's tokens.
#[derive(Debug, Default)]
struct Outgoing {
    /// Chunks the client will take.
    credit: u32,
    chunks: VecDeque<Vec<u8>>,
    /// The bytes in `chunks`.
    queued: usize,
}

impl Outgoing {
    /// Whether a message with a body of `body` bytes fits in the queue.
    fn has_room(&self, body: usize) -> bool {
        self.queued
            .saturating_add(VdAgentMessageHeader::SIZE)
            .saturating_add(body)
            <= MAX_QUEUED
    }

    /// Queue agent message `message_type` with `body`. Returns false, and
    /// queues nothing, if it would take the queue past [`MAX_QUEUED`].
    fn push(&mut self, message_type: u32, body: &[u8]) -> Result<bool> {
        if !self.has_room(body.len()) {
            return Ok(false);
        }
        let chunks = chunk_message(message_type, body)?;
        let bytes: usize = chunks.iter().map(Vec::len).sum();
        self.queued += bytes;
        self.chunks.extend(chunks);
        Ok(true)
    }

    /// The next chunk to send, spending a token, if there is one and a
    /// token to spend.
    fn next(&mut self) -> Option<Vec<u8>> {
        if self.credit == 0 {
            return None;
        }
        let chunk = self.chunks.pop_front()?;
        self.credit -= 1;
        self.queued = self.queued.saturating_sub(chunk.len());
        Some(chunk)
    }
}

/// Which source of clipboard text [`Agent::clipboard_changed`] woke
/// for, and so which of the two methods that offer it to call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardChange {
    /// A program on the desktop copied something, or the desktop's
    /// clipboard is now empty.
    Desktop,
    /// Another client copied something, which andris has put on the
    /// desktop's clipboard.
    Crossed,
}

/// Wait for `receiver` to report a change, or for ever where there is
/// none to come: no clipboard is shared, or the sender has gone.
async fn reported(receiver: &mut Option<ClipboardReceiver>) {
    let Some(receiver) = receiver else {
        return std::future::pending().await;
    };
    if receiver.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// One main channel's guest agent. See the module documentation.
pub struct Agent {
    session: u32,
    display_control: Arc<dyn DisplayControl>,
    /// The desktop's size, read to tell a resize that would change it
    /// from one that only asks for what it already has.
    geometry: Arc<dyn DisplayGeometry>,
    /// Every session the server holds: [`SessionRegistry::len`] to tell
    /// how many clients are connected, and [`SessionRegistry::sessions`]
    /// to hand the others text this client copied.
    registry: Arc<SessionRegistry>,
    /// The desktop's clipboard, or `None` with `--no-clipboard`.
    clipboard: Option<Arc<dyn Clipboard>>,
    /// This client's share of the desktop's clipboard, taken when it
    /// announces that it takes grabs and given up when this agent is
    /// dropped, which is when its session ends.
    shared: Option<ClipboardLease>,
    /// The desktop's clipboard text, absent with `--no-clipboard`.
    desktop: Option<ClipboardReceiver>,
    window: ClientWindow,
    outgoing: Outgoing,
    reassembler: AgentReassembler,
    /// Whether the client has started the agent.
    started: bool,
    /// The client's capabilities, once it has announced them.
    client_caps: Option<AnnounceCapabilities>,
    /// Whether a refused resize has been logged on this connection.
    refusal_logged: bool,
    /// Whether a resize refused because other clients hold the desktop
    /// has been logged at warning level on this connection.
    sharing_logged: bool,
    /// Whether the client has been told that the desktop's size is fixed
    /// while others hold it, since the last resize that was applied.
    ///
    /// A client re-sends its whole monitors configuration on every window
    /// event, so one notification per refusal would put one line in the
    /// client's notification area per step of a window drag. Clearing it
    /// on an applied resize instead gives one notification per spell
    /// during which resizing does not work, which is what a user wants to
    /// know; a client that tries again an hour later, after the other
    /// client has come and gone and come back, is told again.
    sharing_notified: bool,
    /// How many more resizes the client may ask for.
    resizes: ResizeBudget,
    /// The last size the budget refused, kept to be applied once the
    /// budget refills.
    ///
    /// Only the last is kept, because a client streaming configurations
    /// while its window is dragged wants the size it settled on, not the
    /// ones it passed through. Any resize that spends a token clears it:
    /// the client has since asked for something newer.
    pending_resize: Option<Size>,
    /// Whether a resize refused for being too frequent has been logged at
    /// warning level on this connection.
    throttle_logged: bool,
    /// Whether a message dropped from a full queue has been logged at
    /// warning level on this connection.
    drop_logged: bool,
    /// The last text that crossed the clipboard bridge, either way.
    last_crossed: Option<Arc<str>>,
    /// What andris grabbed the client's clipboard with, while that grab
    /// stands.
    offered: Option<Offer>,
    /// Text another client put on the desktop's clipboard, absent with
    /// `--no-clipboard`. See [`Session::crossings`].
    crossed: Option<ClipboardReceiver>,
}

/// Text andris has grabbed a client's clipboard with, and where it came
/// from.
#[derive(Clone)]
struct Offer {
    text: Arc<str>,
    /// Whether another client copied it, rather than a program on the
    /// desktop. The desktop never reports back text andris put on it, so
    /// the desktop reporting no text does not mean this text has gone,
    /// and must not withdraw it.
    ///
    /// That is not scoped to the one `None` it is there for: while this
    /// is set nothing withdraws the offer at all, since every withdrawal
    /// andris can see arrives as the desktop having no text -- a
    /// clipboard clear and a new owner that serves nothing alike. The
    /// offer stands until some other text is offered in its place, which
    /// resets this to where that text came from. Narrowing it would mean
    /// telling andris's own grab from a third party's, which the
    /// desktop's channel does not carry; the limit is stated for
    /// operators in docs/running.md.
    from_client: bool,
}

/// Shows the text as its hash and length, never its bytes, as every log
/// line that mentions clipboard text does and as `Ticket` does for the
/// ticket. A derived `Debug` would put a password in the log the first
/// time anyone wrote `offer = ?self.offered`.
impl std::fmt::Debug for Offer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Offer")
            .field("hash", &text_hash(&self.text))
            .field("bytes", &self.text.len())
            .field("from_client", &self.from_client)
            .finish()
    }
}

impl Agent {
    /// The agent of `session`, on `platform`'s desktop, with `registry`
    /// to count the clients connected and to reach the other sessions'.
    pub fn new(
        session: &Arc<Session>,
        platform: &Platform,
        registry: Arc<SessionRegistry>,
    ) -> Self {
        Self {
            session: session.id(),
            display_control: platform.display_control.clone(),
            geometry: platform.geometry.clone(),
            registry,
            clipboard: platform.clipboard.clone(),
            shared: None,
            desktop: platform.clipboard.as_ref().map(|c| c.changes()),
            window: ClientWindow::new(),
            outgoing: Outgoing::default(),
            reassembler: AgentReassembler::new(MAX_AGENT_MESSAGE),
            started: false,
            client_caps: None,
            refusal_logged: false,
            sharing_logged: false,
            sharing_notified: false,
            resizes: ResizeBudget::new(Instant::now()),
            pending_resize: None,
            throttle_logged: false,
            drop_logged: false,
            last_crossed: None,
            offered: None,
            crossed: platform.clipboard.is_some().then(|| session.crossings()),
        }
    }

    /// Handle `AGENT_START`: the client's credit, after which andris
    /// announces its capabilities. A client starts the agent once per
    /// connection, since andris's agent never disconnects; a second start
    /// is ignored, rather than resetting the credit granted so far or
    /// announcing again.
    pub async fn start(&mut self, conn: &mut ChannelConn<MainOpcode>, body: &[u8]) -> Result<()> {
        let tokens = AgentTokens::decode(body).context("a malformed AGENT_START")?;
        if self.started {
            debug!(
                session = self.session,
                tokens = tokens.num_tokens,
                "ignoring a second AGENT_START"
            );
            return Ok(());
        }
        self.started = true;
        debug!(
            session = self.session,
            tokens = tokens.num_tokens,
            "the client started the agent"
        );
        self.outgoing.credit = tokens.num_tokens;
        self.queue(
            VD_AGENT_ANNOUNCE_CAPABILITIES,
            &capabilities(1, self.clipboard.is_some()),
        )?;
        self.flush(conn).await
    }

    /// Handle a client `AGENT_TOKEN`: more credit.
    pub async fn token(&mut self, conn: &mut ChannelConn<MainOpcode>, body: &[u8]) -> Result<()> {
        let tokens = AgentTokens::decode(body).context("a malformed AGENT_TOKEN")?;
        self.outgoing.credit = self.outgoing.credit.saturating_add(tokens.num_tokens);
        self.flush(conn).await
    }

    /// Handle an `AGENT_DATA`: one chunk of the client's agent messages.
    pub async fn data(&mut self, conn: &mut ChannelConn<MainOpcode>, chunk: &[u8]) -> Result<()> {
        ensure!(
            chunk.len() <= MAX_CHUNK,
            "the client sent an AGENT_DATA of {} bytes, over the {MAX_CHUNK}-byte limit",
            chunk.len()
        );
        self.window.take()?;
        for item in self.reassembler.push(chunk) {
            match item {
                AgentStreamItem::Message(message) => self.handle(conn, message).await?,
                AgentStreamItem::Oversized(header) if header.message_type == VD_AGENT_CLIPBOARD => {
                    warn!(
                        session = self.session,
                        bytes = header.size,
                        "dropping the client's clipboard text: it is over the \
                         {MAX_CLIPBOARD_TEXT}-byte limit"
                    );
                }
                AgentStreamItem::Oversized(header) => bail!(
                    "the client sent agent message type {} of {} bytes, over the \
                     {MAX_AGENT_MESSAGE}-byte limit",
                    header.message_type,
                    header.size
                ),
                AgentStreamItem::BadProtocol(header) => bail!(
                    "the client sent an agent message with protocol {}",
                    header.protocol
                ),
            }
        }
        self.window.consumed();
        self.flush(conn).await
    }

    /// Whether andris owes the client a batch of tokens.
    pub fn owes_tokens(&self) -> bool {
        self.window.owes()
    }

    /// Hand the client back the tokens owed.
    pub async fn return_tokens(&mut self, conn: &mut ChannelConn<MainOpcode>) -> Result<()> {
        let num_tokens = self.window.hand_back();
        conn.send_msg(MainOpcode::AgentToken, &AgentTokens { num_tokens })
            .await
    }

    /// Wait until there is clipboard text to offer the client: a change
    /// to the desktop's clipboard, or text another client put on it.
    /// Cancel-safe, since both arms are. Never returns with no clipboard
    /// shared, nor once neither source can report again.
    ///
    /// The two sources are waited on together rather than as two arms of
    /// the channel's own select, because each needs the agent mutably
    /// and the channel can only borrow it once. Which is reported when
    /// both have something is not fixed: the loser stays marked changed
    /// and is reported next time round, and `Offer::from_client` is what
    /// keeps the order from deciding what the client ends up holding.
    ///
    /// A crossing is not taken before the client has announced its
    /// capabilities, because taking one is what would lose it: reading a
    /// source marks it seen, and [`Agent::offer`] can send nothing until
    /// the announcement says which of the two clipboard layouts the
    /// client speaks. The two sources need different handling because
    /// they hold different things. The desktop's channel holds a
    /// standing text, which a client that links while it stands is owed
    /// whenever it announces -- so [`Agent::announced`] reads it there,
    /// as it must anyway, since subscribing marks what the desktop
    /// already held as seen. A session's crossings deliberately carry
    /// nothing from before the session began (see [`Session::crossings`])
    /// and there is no record of them anywhere else, so a crossing taken
    /// and dropped here would be gone for good; leaving it unread keeps
    /// it pending until the announcement enables this arm. The desktop
    /// arm carries no precondition, so the select always has one branch
    /// enabled and cannot panic for having none.
    pub async fn clipboard_changed(&mut self) -> ClipboardChange {
        let announced = self.has_selection().is_some();
        // Disjoint field borrows, so that both arms can be waited on.
        let desktop = &mut self.desktop;
        let crossed = &mut self.crossed;
        tokio::select! {
            () = reported(desktop) => ClipboardChange::Desktop,
            () = reported(crossed), if announced => ClipboardChange::Crossed,
        }
    }

    /// Offer the client the desktop's clipboard as it is now. Only to
    /// be called for [`ClipboardChange::Desktop`].
    pub async fn desktop_clipboard(&mut self, conn: &mut ChannelConn<MainOpcode>) -> Result<()> {
        // Only reached when clipboard_changed() woke on this source,
        // which with no clipboard it never does.
        let Some(desktop) = self.desktop.as_mut() else {
            return Ok(());
        };
        let text = desktop.borrow_and_update().clone();
        debug!(
            session = self.session,
            bytes = text.as_ref().map_or(0, |text| text.len()),
            hash = text.as_deref().map(text_hash),
            "the desktop's clipboard changed"
        );
        self.offer(text, false)?;
        self.flush(conn).await
    }

    /// Offer the client the text another client copied. Only to be
    /// called for [`ClipboardChange::Crossed`], which is only reported
    /// once the client has announced: taking the text is what would lose
    /// it, so the crossing waits instead. See
    /// [`Agent::clipboard_changed`].
    pub async fn crossed_clipboard(&mut self, conn: &mut ChannelConn<MainOpcode>) -> Result<()> {
        // Only reached when clipboard_changed() woke on this source,
        // which with no clipboard it never does.
        let Some(crossed) = self.crossed.as_mut() else {
            return Ok(());
        };
        let text = crossed.borrow_and_update().clone();
        // What the sending session copied, not what the desktop holds:
        // it is handed over before `Clipboard::set` is attempted, so a
        // set that fails leaves the clients holding text the desktop's
        // clipboard does not have. Client to client still works, which
        // is why the order stays, but an operator tracing where a text
        // came from should not read this line as the desktop having it.
        debug!(
            session = self.session,
            bytes = text.as_ref().map_or(0, |text| text.len()),
            hash = text.as_deref().map(text_hash),
            "another client copied text, which is offered to this one"
        );
        self.offer(text, true)?;
        self.flush(conn).await
    }

    /// Send as many queued chunks as the client has tokens for.
    async fn flush(&mut self, conn: &mut ChannelConn<MainOpcode>) -> Result<()> {
        while let Some(chunk) = self.outgoing.next() {
            conn.send(MainOpcode::AgentData, &chunk).await?;
        }
        Ok(())
    }

    /// Queue agent message `message_type`; false if it was dropped.
    fn queue<T: WireType>(&mut self, message_type: u32, message: &T) -> Result<bool> {
        let mut body = Vec::new();
        message.write(&mut body);
        self.queue_body(message_type, &body)
    }

    /// Queue clipboard message `message_type`, in the layout the client's
    /// capabilities choose; false if it was dropped.
    fn queue_clipboard<T: ClipboardWireType>(
        &mut self,
        message_type: u32,
        message: &T,
        has_selection: bool,
    ) -> Result<bool> {
        let mut body = Vec::new();
        message.write_with(&mut body, has_selection);
        self.queue_body(message_type, &body)
    }

    /// Queue `body` as agent message `message_type`; false if the queue
    /// had no room for it and it was dropped.
    fn queue_body(&mut self, message_type: u32, body: &[u8]) -> Result<bool> {
        let queued = self.outgoing.push(message_type, body)?;
        if !queued {
            self.dropped(message_type, body.len());
        }
        Ok(queued)
    }

    /// Log a message dropped from a full queue: at warning level once per
    /// connection, since a client that takes nothing could otherwise fill
    /// the log, and at debug level after that.
    fn dropped(&mut self, message_type: u32, bytes: usize) {
        if self.drop_logged {
            debug!(
                session = self.session,
                message_type, bytes, "dropping an agent message: the queue is full"
            );
        } else {
            self.drop_logged = true;
            warn!(
                session = self.session,
                message_type,
                bytes,
                "dropping an agent message: the client has taken too little of what is \
                 queued (logged once per connection)"
            );
        }
    }

    /// Whether clipboard messages carry a selection, or `None` before the
    /// client has announced its capabilities.
    fn has_selection(&self) -> Option<bool> {
        self.client_caps
            .as_ref()
            .map(|caps| caps.has_capability(VD_AGENT_CAP_CLIPBOARD_SELECTION))
    }

    /// Whether the client takes clipboard grabs, and so can be offered
    /// the desktop's text at all. False until it has announced.
    fn takes_clipboard_grabs(&self) -> bool {
        self.client_caps
            .as_ref()
            .is_some_and(|caps| caps.has_capability(VD_AGENT_CAP_CLIPBOARD_BY_DEMAND))
    }

    /// Handle one complete agent message from the client.
    async fn handle(
        &mut self,
        conn: &mut ChannelConn<MainOpcode>,
        message: AgentMessage,
    ) -> Result<()> {
        let AgentMessage { header, payload } = message;
        match header.message_type {
            VD_AGENT_ANNOUNCE_CAPABILITIES => self.announced(&payload),
            VD_AGENT_MONITORS_CONFIG => self.monitors_config(conn, &payload).await,
            VD_AGENT_CLIPBOARD_GRAB
            | VD_AGENT_CLIPBOARD
            | VD_AGENT_CLIPBOARD_REQUEST
            | VD_AGENT_CLIPBOARD_RELEASE => {
                if self.clipboard.is_none() {
                    debug!(
                        session = self.session,
                        message_type = header.message_type,
                        "ignoring a clipboard message: andris shares no clipboard"
                    );
                    return Ok(());
                }
                let Some(has_selection) = self.has_selection() else {
                    debug!(
                        session = self.session,
                        message_type = header.message_type,
                        "ignoring a clipboard message sent before the client's capabilities"
                    );
                    return Ok(());
                };
                self.clipboard_message(header.message_type, &payload, has_selection)
            }
            other => {
                debug!(
                    session = self.session,
                    message_type = other,
                    "ignoring an agent message andris does not handle"
                );
                Ok(())
            }
        }
    }

    /// The client announced its capabilities.
    fn announced(&mut self, body: &[u8]) -> Result<()> {
        let caps = AnnounceCapabilities::decode(body)
            .context("a malformed agent ANNOUNCE_CAPABILITIES")?;
        debug!(
            session = self.session,
            request = caps.request,
            caps = ?caps.caps,
            "the client announced its agent capabilities"
        );
        let request = caps.request;
        self.client_caps = Some(caps);
        if request != 0 {
            self.queue(
                VD_AGENT_ANNOUNCE_CAPABILITIES,
                &capabilities(0, self.clipboard.is_some()),
            )?;
        }
        // The first moment any of the desktop's text is wanted: this
        // client has presented its ticket, linked its main channel and
        // said that it takes clipboard grabs, so the desktop's clipboard
        // is read while this agent holds its share of it. Before that,
        // andris read none of it; once the last agent's share goes with
        // its session, andris reads none of it again. A client that takes
        // no grabs is never offered text, so it holds no share, including
        // one that announced grabs before and has withdrawn them.
        //
        // The `is_none` guard keeps one share per agent without relying
        // on drop order: assigning over a held lease would take the new
        // share before giving the old one up, which happens to keep the
        // count off zero, but dropping first would stop the reading in
        // the middle of a session.
        if !self.takes_clipboard_grabs() {
            self.shared = None;
        } else if self.shared.is_none()
            && let Some(clipboard) = self.clipboard.as_ref()
        {
            self.shared = Some(ClipboardLease::take(clipboard));
        }
        // Clipboard messages can flow now; offer what the desktop holds,
        // which is nothing until the read this announcement just started
        // answers. The answer arrives as a change, and is offered then.
        let Some(desktop) = self.desktop.as_ref() else {
            return Ok(());
        };
        let text = desktop.borrow().clone();
        self.offer(text, false)
    }

    /// Apply a monitors config, and tell the client whether it was.
    async fn monitors_config(
        &mut self,
        conn: &mut ChannelConn<MainOpcode>,
        body: &[u8],
    ) -> Result<()> {
        let config = MonitorsConfig::decode(body).context("a malformed agent MONITORS_CONFIG")?;
        let applied = match requested_size(&config) {
            Ok(size) => self.ask_for_size(conn, size).await?,
            Err(error) => {
                debug!(
                    session = self.session,
                    error = format!("{error:#}"),
                    "refusing the client's monitors config"
                );
                false
            }
        };
        let reply = VdAgentReply {
            reply_type: VD_AGENT_MONITORS_CONFIG,
            error: if applied {
                VD_AGENT_SUCCESS
            } else {
                VD_AGENT_ERROR
            },
        };
        self.queue(VD_AGENT_REPLY, &reply)?;
        Ok(())
    }

    /// Apply a size the client asked for, or refuse it, and say whether
    /// the client got it.
    ///
    /// A size the budget refuses is kept as [`Agent::pending_resize`] and
    /// applied once the budget refills; see [`Agent::resize_due_at`].
    async fn ask_for_size(
        &mut self,
        conn: &mut ChannelConn<MainOpcode>,
        size: Size,
    ) -> Result<bool> {
        // The budget is spent here, before anything else: a guard with a
        // side effect charges any request that reaches it, which a later
        // arm or pattern could change.
        if !self.resizes.take(Instant::now()) {
            self.refuse_frequent_resize(size);
            self.pending_resize = Some(size);
            return Ok(false);
        }
        // A request that bought a token supersedes whatever the budget
        // refused before it.
        self.pending_resize = None;
        if self.others_hold_the_size(size).await {
            // Charged, though the desktop is not resized: telling a
            // resize that would change the size from one that asks for
            // what the desktop has costs a size read, and a client
            // sending configurations as fast as the socket allows would
            // otherwise buy an unbounded number of them. The budget is
            // what paces that, as it paces the resizes themselves.
            self.refuse_shared_resize(conn, size).await?;
            return Ok(false);
        }
        let outcome = self.resize(size).await;
        if outcome == Resized::Unchanged {
            // Several clients re-send their whole configuration on every
            // window event and on reconnect. Asking for the size the
            // desktop already has is a RandR query and nothing else, so
            // charging for it would refuse such a client its fourth
            // identical request.
            self.resizes.refund();
        }
        Ok(outcome != Resized::Failed)
    }

    /// When a resize the budget refused is due to be applied, if one is
    /// waiting at all. [`Agent::until_due`] waits for it, and
    /// [`Agent::apply_due_resize`] applies it.
    pub fn resize_due_at(&self) -> Option<Instant> {
        self.pending_resize.map(|_| self.resizes.next_refill())
    }

    /// Wait until `due`, and for ever when nothing is due, so that the
    /// main channel can select on it.
    ///
    /// The deadline is taken by value rather than read from the agent
    /// here, because the main channel's other agent arm borrows the
    /// agent mutably and two borrows of it in one select cannot both
    /// stand. It is absolute, so a select that cancels this and asks
    /// again, which it does whenever another arm wakes, loses nothing.
    pub async fn until_due(due: Option<Instant>) {
        match due {
            Some(at) => tokio::time::sleep_until(at).await,
            None => std::future::pending().await,
        }
    }

    /// Apply the last size the budget refused, the budget having refilled
    /// ([`Agent::resize_due_at`] says when).
    ///
    /// Nothing says that it was applied: the client's request was
    /// answered with an error when it was refused, and it learns the
    /// desktop's new size the way it learns of any other resize, from the
    /// display channel.
    ///
    /// The retry spends a token, as every resize does, so nothing stays
    /// pending afterwards. A size refused again because other clients
    /// have since taken the desktop is therefore dropped rather than
    /// applied later -- the client was told when it was refused, and is
    /// told again by the main-channel `NOTIFY` that a shared desktop's
    /// size is fixed, at most once per spell of refusal. The budget
    /// cannot be what refuses it: [`Agent::resize_due_at`] is the instant
    /// a token is earned, and a take at or after that instant always
    /// earns one.
    pub async fn apply_due_resize(&mut self, conn: &mut ChannelConn<MainOpcode>) -> Result<()> {
        let Some(size) = self.pending_resize.take() else {
            return Ok(());
        };
        debug!(
            session = self.session,
            "applying the resize to {size} that was refused for being too frequent"
        );
        self.ask_for_size(conn, size).await?;
        Ok(())
    }

    /// Whether a resize to `size` has to be refused because other
    /// clients are watching the same desktop.
    ///
    /// Two clients with differently-sized windows would otherwise fight
    /// over the desktop's mode frame by frame, and a desktop that
    /// thrashes is worse for both users than one that stays put. So while
    /// more than one client is connected the size is whatever it was, and
    /// the client is told why.
    ///
    /// A request for the size the desktop already has is not a change and
    /// is not refused: clients re-send their whole monitors configuration
    /// on every window event and on reconnect, and refusing those would
    /// mean telling a client off, repeatedly, for asking for what it has.
    /// That is the only reason the desktop's size is read here, so it is
    /// read only once there is more than one client.
    ///
    /// The count is read as the request arrives, and a client that links
    /// a moment later gets a desktop sized by someone else. Nothing is
    /// broken by that: the desktop simply keeps a size, which is what
    /// this rule is for. Holding the registry across the resize instead
    /// would mean holding it across a call that blocks for as long as the
    /// desktop takes to answer.
    ///
    /// An unreadable size refuses nothing. A desktop being resized can
    /// fail a read, and a client that could not resize at all because
    /// andris could not tell whether the size would change would be worse
    /// off than one that resizes into the race above.
    async fn others_hold_the_size(&self, size: Size) -> bool {
        if self.registry.len() <= 1 {
            return false;
        }
        let geometry = self.geometry.clone();
        match tokio::task::spawn_blocking(move || geometry.size()).await {
            Ok(Ok(current)) => current != size,
            Ok(Err(error)) => {
                debug!(
                    session = self.session,
                    error = format!("{error:#}"),
                    "letting a resize to {size} through: the desktop's current size \
                     cannot be read, so whether it would change is unknown"
                );
                false
            }
            Err(error) => {
                debug!(
                    session = self.session,
                    error = %error,
                    "letting a resize to {size} through: reading the desktop's current \
                     size failed"
                );
                false
            }
        }
    }

    /// Say that a resize was refused because more than one client holds
    /// the desktop, and tell the client so.
    ///
    /// Nothing is asked of the desktop, so the other client's screen is
    /// left alone. The log line comes once per connection, like its
    /// neighbours; the client is told once per spell of being refused,
    /// which is what `sharing_notified` is for.
    async fn refuse_shared_resize(
        &mut self,
        conn: &mut ChannelConn<MainOpcode>,
        size: Size,
    ) -> Result<()> {
        let clients = self.registry.len();
        if self.sharing_logged {
            debug!(
                session = self.session,
                "refusing a resize to {size}: {clients} clients hold the desktop"
            );
        } else {
            self.sharing_logged = true;
            warn!(
                session = self.session,
                "refusing the client's resize to {size}: {clients} clients hold the \
                 desktop, so it keeps its size until all but one disconnect, and the \
                 client is sent an error (logged once per connection)"
            );
        }
        if self.sharing_notified {
            return Ok(());
        }
        self.sharing_notified = true;
        let notify = shared_size_notify(conn.session().clock_ns(), clients);
        conn.send_msg(MainOpcode::Notify, &notify).await
    }

    /// Say that a resize was refused for arriving too soon after others.
    /// Nothing is asked of the desktop, so the operator's screen is left
    /// alone and nothing is re-encoded. The caller keeps the size, to
    /// apply once the budget refills.
    fn refuse_frequent_resize(&mut self, size: Size) {
        if self.throttle_logged {
            debug!(
                session = self.session,
                "refusing a resize to {size}: the client is asking too often"
            );
        } else {
            self.throttle_logged = true;
            warn!(
                session = self.session,
                "refusing the client's resize to {size}: it has asked for more than \
                 {RESIZE_BURST} resizes faster than one every {}s, so the client is sent \
                 an error and the size waits for the allowance to refill (logged once \
                 per connection)",
                RESIZE_REFILL.as_secs()
            );
        }
    }

    /// Ask the desktop to be `size`, and say what came of it.
    async fn resize(&mut self, size: Size) -> Resized {
        let control = self.display_control.clone();
        let outcome = tokio::task::spawn_blocking(move || control.set_size(size)).await;
        match outcome {
            Ok(Ok(Resize::Applied)) => {
                info!(
                    session = self.session,
                    "resized the desktop to {size}, as the client asked"
                );
                // Resizing works again, so the next spell in which it
                // does not is worth telling the client about. Only an
                // applied resize clears this: one that failed or was
                // refused leaves the client no better off than before.
                self.sharing_notified = false;
                Resized::Applied
            }
            Ok(Ok(Resize::Unchanged)) => {
                debug!(
                    session = self.session,
                    "the desktop is already {size}, as the client asked"
                );
                Resized::Unchanged
            }
            Ok(Ok(Resize::Refused(why))) => {
                if self.refusal_logged {
                    debug!(
                        session = self.session,
                        "the desktop refused a resize to {size}: {why}"
                    );
                } else {
                    self.refusal_logged = true;
                    warn!(
                        session = self.session,
                        "the client asked for a {size} desktop, and the desktop refused: {why}; \
                         it keeps its size (logged once per connection)"
                    );
                }
                Resized::Failed
            }
            Ok(Err(error)) => {
                warn!(
                    session = self.session,
                    error = format!("{error:#}"),
                    "resizing the desktop to {size} failed"
                );
                Resized::Failed
            }
            Err(error) => {
                warn!(
                    session = self.session,
                    error = %error,
                    "resizing the desktop to {size} failed"
                );
                Resized::Failed
            }
        }
    }

    /// Handle a clipboard message, laid out as `has_selection` says.
    fn clipboard_message(
        &mut self,
        message_type: u32,
        body: &[u8],
        has_selection: bool,
    ) -> Result<()> {
        match message_type {
            VD_AGENT_CLIPBOARD_GRAB => {
                let grab = ClipboardGrab::decode_with(body, has_selection)
                    .context("a malformed agent CLIPBOARD_GRAB")?;
                if grab.selection != VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD {
                    debug!(
                        session = self.session,
                        selection = grab.selection,
                        "ignoring a grab of a selection other than CLIPBOARD"
                    );
                    return Ok(());
                }
                // The client owns the clipboard now, whatever it offers.
                self.offered = None;
                if grab.offers(VD_AGENT_CLIPBOARD_UTF8_TEXT) {
                    let request = ClipboardRequest {
                        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
                    };
                    self.queue_clipboard(VD_AGENT_CLIPBOARD_REQUEST, &request, has_selection)?;
                } else {
                    debug!(
                        session = self.session,
                        types = ?grab.types,
                        "the client's clipboard holds no text"
                    );
                }
            }
            VD_AGENT_CLIPBOARD => {
                let data = ClipboardData::decode_with(body, has_selection)
                    .context("a malformed agent CLIPBOARD")?;
                if data.selection == VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD
                    && data.clipboard_type == VD_AGENT_CLIPBOARD_UTF8_TEXT
                {
                    self.client_text(data.data);
                } else {
                    debug!(
                        session = self.session,
                        selection = data.selection,
                        clipboard_type = data.clipboard_type,
                        "ignoring clipboard data that is not CLIPBOARD text"
                    );
                }
            }
            VD_AGENT_CLIPBOARD_REQUEST => {
                let request = ClipboardRequest::decode_with(body, has_selection)
                    .context("a malformed agent CLIPBOARD_REQUEST")?;
                let text = self
                    .offered
                    .as_ref()
                    .map(|offer| offer.text.clone())
                    .filter(|_| {
                        request.selection == VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD
                            && request.clipboard_type == VD_AGENT_CLIPBOARD_UTF8_TEXT
                    });
                // Before the text is copied into a body: a client asking
                // again and again for large text it does not take would
                // otherwise cost a copy of it each time, only to drop it.
                // The answer's fields are at most 8 bytes besides the text.
                let body = text.as_ref().map_or(0, |text| text.len()).saturating_add(8);
                if !self.outgoing.has_room(body) {
                    self.dropped(VD_AGENT_CLIPBOARD, body);
                    return Ok(());
                }
                debug!(
                    session = self.session,
                    bytes = text.as_ref().map_or(0, |text| text.len()),
                    hash = text.as_deref().map(text_hash),
                    "answering the client's clipboard request"
                );
                let answer = match text {
                    Some(text) => ClipboardData {
                        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
                        data: text.as_bytes().to_vec(),
                    },
                    None => ClipboardData {
                        selection: request.selection,
                        clipboard_type: VD_AGENT_CLIPBOARD_NONE,
                        data: Vec::new(),
                    },
                };
                self.queue_clipboard(VD_AGENT_CLIPBOARD, &answer, has_selection)?;
            }
            VD_AGENT_CLIPBOARD_RELEASE => {
                let release = ClipboardRelease::decode_with(body, has_selection)
                    .context("a malformed agent CLIPBOARD_RELEASE")?;
                debug!(
                    session = self.session,
                    selection = release.selection,
                    "the client released its clipboard"
                );
            }
            other => bail!("agent message type {other} is not a clipboard message"),
        }
        Ok(())
    }

    /// The client sent its clipboard text: put it on the desktop, unless
    /// it is the text that last crossed.
    fn client_text(&mut self, data: Vec<u8>) {
        if data.is_empty() {
            return;
        }
        // Both length checks happen before anything is allocated. The
        // order used to be conversion first, which meant an all-invalid
        // 16 MiB body built about 48 MiB of U+FFFD before anything looked
        // at how long it was.
        if data.len() > MAX_CLIPBOARD_TEXT {
            warn!(
                session = self.session,
                bytes = data.len(),
                "dropping the client's clipboard text: it is over the \
                 {MAX_CLIPBOARD_TEXT}-byte limit"
            );
            return;
        }
        let text: Arc<str> = match String::from_utf8(data) {
            // Valid UTF-8 keeps the bytes it arrived in; no copy.
            Ok(text) => Arc::from(text),
            Err(error) => {
                let bytes = error.as_bytes();
                // Measured rather than converted-then-measured: the
                // conversion is the allocation, so a body that is within
                // the limit as bytes but over it as text has to be caught
                // without building it. A body of nothing but invalid
                // bytes triples.
                let lossy = lossy_len(bytes);
                if lossy > MAX_CLIPBOARD_TEXT {
                    warn!(
                        session = self.session,
                        bytes = lossy,
                        "dropping the client's clipboard text: replacing its invalid UTF-8 \
                         would take it over the {MAX_CLIPBOARD_TEXT}-byte limit"
                    );
                    return;
                }
                Arc::from(String::from_utf8_lossy(bytes))
            }
        };
        // The client converts its text to the desktop's LF line ends, as
        // GUEST_LINEEND_LF asks, so the text goes on the desktop as it
        // came. But it is compared, and remembered, with LF line ends, as
        // the desktop's text is: a client that sent CRLF anyway would
        // otherwise not recognise its own text coming back, normalised.
        let crossing = lf_line_ends(text.clone());
        if self.last_crossed.as_deref() == Some(&*crossing) {
            debug!(
                session = self.session,
                bytes = text.len(),
                hash = text_hash(&text),
                "the client's clipboard text is the text that last crossed; not set again"
            );
            return;
        }
        info!(
            session = self.session,
            bytes = text.len(),
            "putting the client's clipboard text on the desktop"
        );
        debug!(
            session = self.session,
            hash = text_hash(&text),
            compared = text_hash(&crossing),
            last = self.last_crossed.as_deref().map(text_hash),
            "the client's text, as put and as compared, and the text that last crossed"
        );
        self.last_crossed = Some(crossing);
        let Some(clipboard) = self.clipboard.as_ref() else {
            return;
        };
        // The desktop will not report this text back, since andris is
        // not told about text it sets itself, so the other sessions are
        // handed it directly. Each recognises the text it offers coming
        // home, as it does for the desktop's, so N clients cannot pass
        // one text around for ever.
        //
        // Before the set rather than after it: a set that fails means
        // the clipboard's connection to the desktop has gone, and
        // client-to-client copying is worth keeping when it has. The
        // cost is that the other clients can then hold text that cannot
        // be pasted on the desktop, which `crossed_clipboard`'s log line
        // is worded for.
        for other in self.registry.sessions() {
            if other.id() != self.session {
                other.cross(text.clone());
            }
        }
        if let Err(error) = clipboard.set(text) {
            warn!(
                session = self.session,
                error = format!("{error:#}"),
                "could not put the client's clipboard text on the desktop"
            );
        }
    }

    /// Offer the client the desktop's clipboard `text`, with LF line
    /// ends, unless it is the text that last crossed. `None` withdraws an
    /// offer standing. `from_client` says whether another client copied
    /// the text, rather than a program on the desktop.
    fn offer(&mut self, text: Option<Arc<str>>, from_client: bool) -> Result<()> {
        let Some(has_selection) = self.has_selection() else {
            // Nothing can be sent until the client has said which of the
            // two clipboard layouts it speaks. The desktop's text is
            // offered again from `announced()`, which re-reads it; a
            // crossing cannot reach here at all before the
            // announcement, since `clipboard_changed()` leaves it
            // pending rather than taking it, there being nowhere to
            // re-read it from.
            return Ok(());
        };
        let Some(text) = text.filter(|text| !text.is_empty()) else {
            // Another client's text is not withdrawn by the desktop
            // having none: andris put that text on the desktop itself
            // and is not told about text it set, so "the desktop has no
            // text" is what taking the selection looks like from here,
            // not the text having gone. Without this, which of the two
            // clipboard sources the channel's select happened to poll
            // first would decide whether the text reached the client.
            if self.offered.as_ref().is_some_and(|offer| offer.from_client) {
                return Ok(());
            }
            if self.offered.take().is_some() {
                let release = ClipboardRelease {
                    selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
                };
                self.queue_clipboard(VD_AGENT_CLIPBOARD_RELEASE, &release, has_selection)?;
            }
            return Ok(());
        };
        // Before the echo comparison, so that text that crossed and came
        // back with CRLF line ends, as text through RDP does, is the
        // same text; and before it is offered, since GUEST_LINEEND_LF
        // promises the client LF.
        let text = lf_line_ends(text);
        if text.len() > MAX_CLIPBOARD_TEXT {
            warn!(
                session = self.session,
                bytes = text.len(),
                "not offering the desktop's clipboard text to the client: it is over the \
                 {MAX_CLIPBOARD_TEXT}-byte limit"
            );
            return Ok(());
        }
        if self.last_crossed.as_deref() == Some(&*text) {
            debug!(
                session = self.session,
                bytes = text.len(),
                hash = text_hash(&text),
                "the desktop's clipboard text is the text that last crossed; not offered again"
            );
            return Ok(());
        }
        if !self.takes_clipboard_grabs() {
            debug!(
                session = self.session,
                "the client does not take clipboard grabs; the desktop's text is not offered"
            );
            return Ok(());
        }
        info!(
            session = self.session,
            bytes = text.len(),
            "offering the desktop's clipboard text to the client"
        );
        debug!(
            session = self.session,
            hash = text_hash(&text),
            last = self.last_crossed.as_deref().map(text_hash),
            "the desktop's text, as offered, and the text that last crossed"
        );
        let grab = ClipboardGrab {
            selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
            types: vec![VD_AGENT_CLIPBOARD_UTF8_TEXT],
        };
        // Recorded only once the grab is on its way: the client cannot ask
        // for text it was never offered, and text not offered has not
        // crossed.
        if self.queue_clipboard(VD_AGENT_CLIPBOARD_GRAB, &grab, has_selection)? {
            self.last_crossed = Some(text.clone());
            self.offered = Some(Offer { text, from_client });
        }
        Ok(())
    }
}

/// The `NOTIFY` that tells a client its resize was refused because
/// `clients` clients are watching the same desktop.
///
/// The `VD_AGENT_REPLY` error that goes with it is eight bytes of
/// numbers and cannot carry a reason, and a client that shows the user
/// nothing leaves them watching a desktop that will not resize with no
/// way to find out why. Severity, visibility and `what` are those of the
/// farewell a replaced client is sent, the only other `NOTIFY` andris
/// sends: a warning the user should see, in the one warning code SPICE
/// defines.
fn shared_size_notify(timestamp: u64, clients: usize) -> Notify {
    Notify {
        timestamp,
        severity: NotifySeverity::Warn as u32,
        visibility: SpiceVisibility::High as u32,
        what: SPICE_WARN_GENERAL,
        message: format!(
            "{clients} clients are sharing this desktop, so its size is fixed until all \
             but one disconnect"
        )
        .into_bytes(),
    }
}

/// `text` with each CRLF made LF.
///
/// How long [`String::from_utf8_lossy`] would make `bytes`, without
/// building it, so that a conversion too long to keep can be refused
/// before it is allocated.
///
/// The conversion replaces each maximal invalid sequence with one
/// U+FFFD, three bytes, and that is what is counted here: a trailing
/// incomplete sequence is one replacement, however many bytes it has, so
/// the count matches the conversion rather than bounding it.
fn lossy_len(bytes: &[u8]) -> usize {
    const REPLACEMENT: usize = char::REPLACEMENT_CHARACTER.len_utf8();
    let mut len = 0;
    let mut rest = bytes;
    loop {
        let error = match std::str::from_utf8(rest) {
            Ok(text) => return len + text.len(),
            Err(error) => error,
        };
        len += error.valid_up_to() + REPLACEMENT;
        // `None` is a sequence cut short by the end of the input, which
        // the one replacement just counted stands for; there is no more
        // to walk.
        let Some(bad) = error.error_len() else {
            return len;
        };
        rest = &rest[error.valid_up_to() + bad..];
    }
}

/// Andris announces `GUEST_LINEEND_LF`, which tells the client that the
/// desktop's text ends its lines in LF, and the client converts to and
/// from its own line ends on that understanding. The desktop's text need
/// not keep that promise: RDP carries text with CRLF line ends, and
/// xrdp's clipboard bridge puts it on the desktop as it came. Only CRLF
/// is converted. A lone CR is not a line end on any platform a client
/// runs on today, so one in the text is meant, and is left alone.
fn lf_line_ends(text: Arc<str>) -> Arc<str> {
    if text.contains("\r\n") {
        Arc::from(text.replace("\r\n", "\n"))
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use shakenfist_spice_protocol::messages::ReceiveBuffer;
    use shakenfist_spice_protocol::messages::vd_agent::MonConfig;
    use tokio::io::{AsyncReadExt, DuplexStream};

    use super::*;
    use crate::platform::synthetic::SyntheticPlatform;
    use crate::server::opcodes::ServerOpcode;

    /// An agent on a synthetic desktop, with the client end of its
    /// channel for the test to read.
    ///
    /// The whole fixture is here rather than in the integration tests
    /// because what these cases turn on -- how many sessions are live,
    /// and whether the desktop's size was read -- is cheap to arrange
    /// directly and expensive to arrange through two real clients.
    struct Fixture {
        platform: Arc<SyntheticPlatform>,
        registry: Arc<SessionRegistry>,
        /// Every session the registry holds, the agent's first, so that
        /// a test can hand the agent's session text another client
        /// copied.
        sessions: Vec<Arc<Session>>,
        agent: Agent,
        conn: ChannelConn<MainOpcode>,
        client: DuplexStream,
    }

    impl Fixture {
        /// An agent for the first of `clients` sessions, on a desktop
        /// that starts out `size`.
        fn new(clients: usize, size: Size) -> Self {
            let platform = SyntheticPlatform::new(size).unwrap();
            let registry = Arc::new(SessionRegistry::new(
                NonZeroUsize::new(clients).expect("a fixture needs a client"),
            ));
            let sessions: Vec<_> = (0..clients)
                .map(|n| {
                    let peer = format!("192.0.2.{}:5900", n + 1);
                    registry.begin(peer.parse().unwrap()).unwrap()
                })
                .collect();
            assert_eq!(registry.len(), clients, "every session is live");
            let session = sessions[0].clone();
            let agent = Agent::new(&session, &platform.platform(), registry.clone());
            let (server_end, client) = tokio::io::duplex(64 * 1024);
            let conn = ChannelConn::new(server_end, session);
            Self {
                platform,
                registry,
                sessions,
                agent,
                conn,
                client,
            }
        }

        /// [`Fixture::new`] with the client's capabilities announced,
        /// which is what makes andris read the desktop's clipboard and
        /// offer the client text at all. `request` is zero in them, so
        /// the announcement itself sends nothing back.
        fn sharing_the_clipboard(clients: usize) -> Self {
            let mut fixture = Self::new(clients, SMALL);
            let mut body = Vec::new();
            capabilities(0, true).write(&mut body);
            fixture.agent.announced(&body).unwrap();
            fixture
        }

        /// The text andris has grabbed the client's clipboard with, if
        /// any: what it would answer the client's next paste with.
        fn offered(&self) -> Option<Arc<str>> {
            self.agent.offered.as_ref().map(|offer| offer.text.clone())
        }

        /// Hand the agent's session `text`, as another client's agent
        /// does when its client copies.
        fn crossed(&self, text: &str) {
            self.sessions[0].cross(Arc::from(text));
        }

        /// Hand the agent a monitors config asking for `size`.
        async fn ask_for(&mut self, size: Size) {
            let config = MonitorsConfig {
                flags: 0,
                monitors: vec![MonConfig {
                    height: size.height,
                    width: size.width,
                    depth: 32,
                    x: 0,
                    y: 0,
                }],
                physical_sizes: Vec::new(),
            };
            let mut body = Vec::new();
            config.write(&mut body);
            self.agent
                .monitors_config(&mut self.conn, &body)
                .await
                .unwrap();
        }

        /// The desktop's size now.
        fn desktop(&self) -> Size {
            DisplayGeometry::size(self.platform.as_ref()).unwrap()
        }

        /// Every message the channel wrote. Dropping the server end of
        /// the pipe gives the read an end, so this takes the fixture.
        async fn sent(self) -> Vec<Notify> {
            let Self {
                conn, mut client, ..
            } = self;
            drop(conn);
            let mut bytes = Vec::new();
            client.read_to_end(&mut bytes).await.unwrap();
            let mut buf = ReceiveBuffer::new();
            buf.extend_from_slice(&bytes);
            let mut sent = Vec::new();
            while let Some(message) = buf.take_message(1 << 20).unwrap() {
                assert_eq!(
                    message.header.message_type,
                    MainOpcode::Notify.code(),
                    "the agent sent the channel something other than NOTIFY"
                );
                sent.push(Notify::decode(message.payload()).unwrap());
            }
            sent
        }
    }

    /// Another client's text is not withdrawn by the desktop having
    /// none. Andris put that text on the desktop itself, and is not told
    /// about text it sets, so the desktop reporting no text is what
    /// taking the selection looks like from here rather than the text
    /// having gone. The two reach the agent together and in no fixed
    /// order, so if this withdrew, whichever the channel's select polled
    /// first would decide whether the client kept the text.
    #[tokio::test]
    async fn the_desktop_having_no_text_does_not_withdraw_another_clients() {
        let mut fixture = Fixture::sharing_the_clipboard(2);
        fixture.crossed("copied on another client");
        fixture
            .agent
            .crossed_clipboard(&mut fixture.conn)
            .await
            .unwrap();
        assert_eq!(
            fixture.offered().as_deref(),
            Some("copied on another client"),
            "the text another client copied was not offered"
        );

        fixture.platform.copy_text(None);
        fixture
            .agent
            .desktop_clipboard(&mut fixture.conn)
            .await
            .unwrap();
        assert_eq!(
            fixture.offered().as_deref(),
            Some("copied on another client"),
            "the desktop having no text withdrew another client's"
        );
    }

    /// The desktop's own text is still withdrawn when it goes, which is
    /// what the rule above has to leave alone.
    #[tokio::test]
    async fn the_desktops_text_is_withdrawn_when_the_desktop_loses_it() {
        let mut fixture = Fixture::sharing_the_clipboard(2);
        fixture.platform.copy_text(Some("copied on the desktop"));
        fixture
            .agent
            .desktop_clipboard(&mut fixture.conn)
            .await
            .unwrap();
        assert_eq!(
            fixture.offered().as_deref(),
            Some("copied on the desktop"),
            "the desktop's text was not offered"
        );

        fixture.platform.copy_text(None);
        fixture
            .agent
            .desktop_clipboard(&mut fixture.conn)
            .await
            .unwrap();
        assert!(
            fixture.offered().is_none(),
            "the desktop's own text was kept after the desktop lost it"
        );
    }

    /// Nothing logs an `Offer` today, and this is what keeps a line that
    /// does from being a password in the log: the text is shown as the
    /// same hash every other clipboard log line uses, never as itself.
    /// Deriving `Debug` instead would compile and pass every other test.
    #[test]
    fn an_offers_debug_output_does_not_show_the_text() {
        let secret = "correct horse battery staple";
        let offer = Offer {
            text: Arc::from(secret),
            from_client: true,
        };
        let shown = format!("{offer:?}");
        assert!(!shown.contains(secret), "the text itself is shown: {shown}");
        assert!(
            !shown.contains("horse"),
            "part of the text is shown: {shown}"
        );
        assert!(
            shown.contains(&text_hash(secret)),
            "the hash every clipboard log line uses is not shown: {shown}"
        );
        assert!(shown.contains("from_client: true"), "{shown}");
    }

    const SMALL: Size = Size {
        width: 640,
        height: 480,
    };
    const LARGE: Size = Size {
        width: 1024,
        height: 768,
    };

    #[tokio::test]
    async fn a_second_client_fixes_the_desktops_size() {
        let mut fixture = Fixture::new(2, SMALL);
        fixture.ask_for(LARGE).await;
        assert_eq!(fixture.desktop(), SMALL, "the desktop keeps its size");
        let sent = fixture.sent().await;
        assert_eq!(sent.len(), 1, "one NOTIFY, and only one");
        let message = String::from_utf8(sent[0].message.clone()).unwrap();
        assert!(
            message.contains("2 clients") && message.contains("fixed"),
            "the NOTIFY says why: {message}"
        );
        assert_eq!(sent[0].severity, NotifySeverity::Warn as u32);
        assert_eq!(sent[0].visibility, SpiceVisibility::High as u32);
        assert_eq!(sent[0].what, SPICE_WARN_GENERAL);
    }

    /// Clients re-send their whole monitors configuration on every
    /// window event, so a request for the size the desktop already has
    /// has to go through however many clients are connected: refusing it
    /// would tell a client off, repeatedly, for asking for what it has.
    #[tokio::test]
    async fn asking_two_clients_desktop_for_the_size_it_has_is_not_refused() {
        let mut fixture = Fixture::new(2, SMALL);
        fixture.ask_for(SMALL).await;
        assert_eq!(fixture.desktop(), SMALL);
        assert!(fixture.sent().await.is_empty(), "nothing is sent");
    }

    #[tokio::test]
    async fn one_client_may_still_resize_the_desktop() {
        let mut fixture = Fixture::new(1, SMALL);
        fixture.ask_for(LARGE).await;
        assert_eq!(fixture.desktop(), LARGE, "the desktop was resized");
        assert!(fixture.sent().await.is_empty(), "nothing is sent");
    }

    /// One notification per spell of being refused, not one per refusal:
    /// a window being dragged across a shared desktop is a monitors
    /// config per step, and every one of them is refused.
    #[tokio::test]
    async fn a_second_refusal_on_one_connection_is_silent() {
        let mut fixture = Fixture::new(2, SMALL);
        fixture.ask_for(LARGE).await;
        fixture
            .ask_for(Size {
                width: 800,
                height: 600,
            })
            .await;
        fixture.ask_for(LARGE).await;
        assert_eq!(fixture.desktop(), SMALL);
        assert_eq!(fixture.sent().await.len(), 1, "one NOTIFY for three tries");
    }

    /// A client told once and then able to resize again is told again
    /// when resizing next stops working: the notification says resizing
    /// is not available now, not that it was not available once.
    #[tokio::test]
    async fn a_refusal_after_an_applied_resize_is_notified_again() {
        let mut fixture = Fixture::new(2, SMALL);
        fixture.ask_for(LARGE).await;
        // As if the other client had gone.
        for session in fixture.registry.sessions().into_iter().skip(1) {
            fixture.registry.end(&session);
        }
        fixture.ask_for(LARGE).await;
        assert_eq!(fixture.desktop(), LARGE, "one client, so it was applied");
        // And as if it had come back.
        fixture
            .registry
            .begin("192.0.2.9:5900".parse().unwrap())
            .unwrap();
        fixture.ask_for(SMALL).await;
        assert_eq!(fixture.desktop(), LARGE, "and fixed again");
        assert_eq!(fixture.sent().await.len(), 2, "told for each spell");
    }

    /// An unreadable size refuses nothing. A desktop being resized can
    /// fail a size read, and a client that could not resize at all
    /// because andris could not tell whether the size would change would
    /// be worse off than one that resizes while another client watches.
    #[tokio::test]
    async fn an_unreadable_size_lets_a_resize_through() {
        let mut fixture = Fixture::new(2, SMALL);
        fixture.platform.fail_size_reads(1).unwrap();
        fixture.ask_for(LARGE).await;
        assert_eq!(fixture.desktop(), LARGE, "the resize was applied");
        assert!(fixture.sent().await.is_empty(), "and nothing was sent");
    }

    /// Three sizes that each differ from the last, so each spends one of
    /// the burst rather than being refunded as unchanged.
    const BURST_SIZES: [Size; 3] = [
        Size {
            width: 800,
            height: 600,
        },
        Size {
            width: 816,
            height: 600,
        },
        Size {
            width: 832,
            height: 600,
        },
    ];

    /// A client that streams configurations while its window is dragged
    /// has its last one refused, and nothing re-sends it. Dropping it
    /// leaves the desktop at whichever size the last token bought, which
    /// is a size nobody asked for; it is applied instead once the
    /// allowance refills.
    #[tokio::test(start_paused = true)]
    async fn a_resize_refused_for_being_too_frequent_is_applied_on_the_refill() {
        let mut fixture = Fixture::new(1, SMALL);
        for size in BURST_SIZES {
            fixture.ask_for(size).await;
        }
        assert_eq!(fixture.desktop(), BURST_SIZES[2], "the burst was applied");

        fixture.ask_for(LARGE).await;
        assert_eq!(
            fixture.desktop(),
            BURST_SIZES[2],
            "the refused resize did not reach the desktop"
        );

        // What the main channel's select arm does, with the paused clock
        // advancing to the refill rather than the test waiting for it.
        Agent::until_due(fixture.agent.resize_due_at()).await;
        fixture
            .agent
            .apply_due_resize(&mut fixture.conn)
            .await
            .unwrap();
        assert_eq!(
            fixture.desktop(),
            LARGE,
            "the size the client settled on was applied on the refill"
        );
    }

    /// Only the last refused size is kept: the sizes a dragged window
    /// passes through are not ones the user asked to keep.
    #[tokio::test(start_paused = true)]
    async fn the_last_refused_size_is_the_one_applied() {
        let mut fixture = Fixture::new(1, SMALL);
        for size in BURST_SIZES {
            fixture.ask_for(size).await;
        }
        fixture.ask_for(LARGE).await;
        fixture.ask_for(SMALL).await;

        Agent::until_due(fixture.agent.resize_due_at()).await;
        fixture
            .agent
            .apply_due_resize(&mut fixture.conn)
            .await
            .unwrap();
        assert_eq!(fixture.desktop(), SMALL, "the last refused size");
    }

    /// A client within its allowance leaves nothing waiting, so nothing
    /// resizes the desktop behind it.
    #[tokio::test(start_paused = true)]
    async fn an_applied_resize_leaves_nothing_waiting() {
        let mut fixture = Fixture::new(1, SMALL);
        fixture.ask_for(LARGE).await;
        assert_eq!(fixture.desktop(), LARGE);
        assert!(
            tokio::time::timeout(
                RESIZE_REFILL * 10,
                Agent::until_due(fixture.agent.resize_due_at()),
            )
            .await
            .is_err(),
            "a resize was waiting when none had been refused"
        );
    }

    /// A refused size is superseded by a later one that is applied: the
    /// client has moved on, and the desktop must not jump back to a size
    /// it asked for before.
    #[tokio::test(start_paused = true)]
    async fn a_later_applied_resize_discards_the_refused_size() {
        let mut fixture = Fixture::new(1, SMALL);
        for size in BURST_SIZES {
            fixture.ask_for(size).await;
        }
        fixture.ask_for(LARGE).await;

        // The allowance refills, and the client asks again before the
        // main channel applies what was refused.
        tokio::time::advance(RESIZE_REFILL).await;
        fixture.ask_for(SMALL).await;
        assert_eq!(fixture.desktop(), SMALL, "the new request was applied");
        assert!(
            tokio::time::timeout(
                RESIZE_REFILL * 10,
                Agent::until_due(fixture.agent.resize_due_at()),
            )
            .await
            .is_err(),
            "the superseded size was still waiting"
        );
    }

    /// A second client holding the desktop's size when the refill comes
    /// drops the refused size rather than keeping it pending: the retry
    /// spends a token like any other resize, so nothing is left to apply
    /// at a later refill, and the desktop another client is watching does
    /// not move. The client was told when the size was refused, and the
    /// shared-desktop NOTIFY tells it why once per spell of refusal.
    #[tokio::test(start_paused = true)]
    async fn a_refused_size_is_dropped_when_other_clients_hold_the_desktop() {
        let mut fixture = Fixture::new(2, SMALL);
        for size in BURST_SIZES {
            fixture.ask_for(size).await;
        }
        fixture.ask_for(LARGE).await;
        assert_eq!(fixture.desktop(), SMALL, "two clients fix the size");

        Agent::until_due(fixture.agent.resize_due_at()).await;
        fixture
            .agent
            .apply_due_resize(&mut fixture.conn)
            .await
            .unwrap();
        assert_eq!(
            fixture.desktop(),
            SMALL,
            "the refused size did not move a shared desktop"
        );
        assert!(
            fixture.agent.resize_due_at().is_none(),
            "the refused size was still waiting for another refill"
        );
        assert_eq!(
            fixture.sent().await.len(),
            1,
            "one NOTIFY for the whole spell of refusal"
        );
    }

    #[test]
    fn the_budget_says_when_the_next_resize_is_due() {
        let start = Instant::now();
        let mut budget = ResizeBudget::new(start);
        assert!(
            budget.next_refill() <= start,
            "a fresh budget has a resize now"
        );
        for _ in 0..RESIZE_BURST {
            assert!(budget.take(start));
        }
        assert_eq!(
            budget.next_refill(),
            start + RESIZE_REFILL,
            "a spent budget is due one refill after its last"
        );
        assert!(budget.take(start + RESIZE_REFILL));
        assert_eq!(
            budget.next_refill(),
            start + RESIZE_REFILL * 2,
            "and the one after that a refill later again"
        );
    }

    #[test]
    fn a_resize_burst_is_allowed_and_then_throttled() {
        let start = Instant::now();
        let mut budget = ResizeBudget::new(start);
        for n in 0..RESIZE_BURST {
            assert!(budget.take(start), "resize {n} of the burst");
        }
        assert!(!budget.take(start), "one resize past the burst");
    }

    #[test]
    fn a_spent_resize_budget_refills_one_at_a_time() {
        let start = Instant::now();
        let mut budget = ResizeBudget::new(start);
        for _ in 0..RESIZE_BURST {
            assert!(budget.take(start));
        }
        // Just short of a refill buys nothing.
        assert!(!budget.take(start + RESIZE_REFILL - Duration::from_millis(1)));
        // One refill is one resize, and not two.
        assert!(budget.take(start + RESIZE_REFILL));
        assert!(!budget.take(start + RESIZE_REFILL));
        // Idling refills the bucket, and never past the burst.
        let later = start + RESIZE_REFILL * 100;
        for _ in 0..RESIZE_BURST {
            assert!(budget.take(later), "the bucket refilled while idle");
        }
        assert!(!budget.take(later), "and no further than the burst");
    }

    fn header(chunk: &[u8]) -> VdAgentMessageHeader {
        VdAgentMessageHeader::decode(chunk).unwrap()
    }

    #[test]
    fn a_small_message_is_one_chunk_led_by_its_header() {
        let chunks = chunk_message(VD_AGENT_REPLY, &[1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), VdAgentMessageHeader::SIZE + 8);
        assert_eq!(
            header(&chunks[0]),
            VdAgentMessageHeader::new(VD_AGENT_REPLY, 8)
        );
    }

    #[test]
    fn the_header_counts_against_the_first_chunk() {
        let fits = MAX_CHUNK - VdAgentMessageHeader::SIZE;
        for (body, expected) in [
            (fits, vec![MAX_CHUNK]),
            (fits + 1, vec![MAX_CHUNK, 1]),
            (fits + 2 * MAX_CHUNK, vec![MAX_CHUNK; 3]),
            (5000, vec![MAX_CHUNK, MAX_CHUNK, 5020 - 2 * MAX_CHUNK]),
        ] {
            let payload: Vec<u8> = (0..body).map(|i| i as u8).collect();
            let chunks = chunk_message(VD_AGENT_CLIPBOARD, &payload).unwrap();
            let sizes: Vec<usize> = chunks.iter().map(Vec::len).collect();
            assert_eq!(sizes, expected, "a {body}-byte body");
            let mut reassembler = AgentReassembler::default();
            let items: Vec<_> = chunks.iter().flat_map(|c| reassembler.push(c)).collect();
            assert_eq!(
                items,
                vec![AgentStreamItem::Message(AgentMessage {
                    header: VdAgentMessageHeader::new(VD_AGENT_CLIPBOARD, body as u32),
                    payload,
                })]
            );
        }
    }

    #[test]
    fn the_client_window_closes_after_ten_and_reopens_by_batches() {
        let mut window = ClientWindow::new();
        for _ in 0..4 {
            window.take().unwrap();
            window.consumed();
        }
        assert!(!window.owes(), "four is short of a batch");
        window.take().unwrap();
        window.consumed();
        assert!(window.owes());
        for _ in 0..5 {
            window.take().unwrap();
        }
        assert!(window.take().is_err(), "an eleventh chunk has no token");
        assert_eq!(window.hand_back(), 5);
        assert!(!window.owes());
        assert_eq!(window.left, 5);
        window.take().unwrap();
    }

    #[test]
    fn outgoing_spends_one_token_a_chunk_and_saturates() {
        let mut outgoing = Outgoing::default();
        assert!(outgoing.push(VD_AGENT_CLIPBOARD, &[0; 3000]).unwrap());
        assert_eq!(outgoing.chunks.len(), 2);
        assert!(outgoing.next().is_none(), "no credit");
        outgoing.credit = 1;
        assert_eq!(outgoing.next().map(|c| c.len()), Some(MAX_CHUNK));
        assert!(outgoing.next().is_none());
        outgoing.credit = u32::MAX;
        outgoing.credit = outgoing.credit.saturating_add(5);
        assert_eq!(outgoing.credit, u32::MAX);
        assert_eq!(outgoing.next().map(|c| c.len()), Some(3020 - MAX_CHUNK));
        assert_eq!(outgoing.queued, 0);
    }

    #[test]
    fn outgoing_drops_what_would_overfill_it() {
        let mut outgoing = Outgoing::default();
        let big = vec![0; MAX_AGENT_MESSAGE];
        assert!(outgoing.push(VD_AGENT_CLIPBOARD, &big).unwrap());
        assert!(outgoing.has_room(MAX_AGENT_MESSAGE));
        assert!(!outgoing.has_room(MAX_AGENT_MESSAGE + 1));
        assert!(outgoing.push(VD_AGENT_CLIPBOARD, &big).unwrap());
        assert!(!outgoing.has_room(0));
        assert!(!outgoing.push(VD_AGENT_REPLY, &[0; 8]).unwrap());
        assert_eq!(outgoing.queued, MAX_QUEUED);
    }

    fn config(monitors: &[(u32, u32)]) -> MonitorsConfig {
        MonitorsConfig {
            flags: 0,
            monitors: monitors
                .iter()
                .map(|&(width, height)| MonConfig {
                    height,
                    width,
                    depth: 32,
                    x: 0,
                    y: 0,
                })
                .collect(),
            physical_sizes: Vec::new(),
        }
    }

    #[test]
    fn the_first_monitor_sets_the_size() {
        assert_eq!(
            requested_size(&config(&[(1024, 768), (800, 600)])).unwrap(),
            Size {
                width: 1024,
                height: 768
            }
        );
        assert!(requested_size(&config(&[])).is_err());
        assert!(requested_size(&config(&[(0, 768)])).is_err());
        assert!(requested_size(&config(&[(1024, 0)])).is_err());
        assert!(
            requested_size(&config(&[(65536, 65536)])).is_err(),
            "overflows"
        );
        assert!(
            requested_size(&config(&[(32768, 32768)])).is_err(),
            "too many bytes"
        );
        assert!(
            requested_size(&config(&[(100_000, 1)])).is_err(),
            "too wide"
        );
    }

    #[test]
    fn only_crlf_becomes_lf() {
        for (from, to) in [
            ("one line", "one line"),
            ("a\r\nb\r\n", "a\nb\n"),
            ("a\nb", "a\nb"),
            ("a\rb\r", "a\rb\r"),
            ("a\r\r\nb\n\r", "a\r\nb\n\r"),
        ] {
            assert_eq!(&*lf_line_ends(Arc::from(from)), to, "{from:?}");
        }
    }

    #[test]
    fn andris_announces_what_it_does() {
        let caps = capabilities(1, true);
        assert_eq!(caps.request, 1);
        for cap in [
            VD_AGENT_CAP_MONITORS_CONFIG,
            VD_AGENT_CAP_REPLY,
            VD_AGENT_CAP_CLIPBOARD_BY_DEMAND,
            VD_AGENT_CAP_CLIPBOARD_SELECTION,
            VD_AGENT_CAP_GUEST_LINEEND_LF,
        ] {
            assert!(caps.has_capability(cap), "capability {cap}");
        }
        let set: u32 = caps.caps.iter().map(|word| word.count_ones()).sum();
        assert_eq!(set, 5, "nothing else");
    }

    #[test]
    fn no_clipboard_announces_no_clipboard_capability() {
        let caps = capabilities(1, false);
        assert_eq!(caps.request, 1, "the request is unaffected");
        for cap in [VD_AGENT_CAP_MONITORS_CONFIG, VD_AGENT_CAP_REPLY] {
            assert!(caps.has_capability(cap), "capability {cap} is kept");
        }
        for cap in [
            VD_AGENT_CAP_CLIPBOARD_BY_DEMAND,
            VD_AGENT_CAP_CLIPBOARD_SELECTION,
            VD_AGENT_CAP_GUEST_LINEEND_LF,
        ] {
            assert!(!caps.has_capability(cap), "capability {cap} is withheld");
        }
        let set: u32 = caps.caps.iter().map(|word| word.count_ones()).sum();
        assert_eq!(set, 2, "resizing and replies, and nothing else");
    }

    /// `lossy_len` has to agree with the conversion it stands in for,
    /// exactly: it is what decides whether that conversion is built at
    /// all, so a count that is too low would let an over-long text
    /// through, and one too high would drop a text that fits.
    #[test]
    fn lossy_len_counts_what_the_conversion_would_build() {
        for bytes in [
            b"".to_vec(),
            b"plain".to_vec(),
            // One invalid byte, alone and between valid text.
            vec![0xff],
            b"a\xffb".to_vec(),
            // A run of invalid bytes is one replacement each.
            vec![0xff; 32],
            // 0xc3 opens a two-byte sequence. Cut short by the end of the
            // input it is one replacement for the whole tail, which is
            // the case `error_len()` reports as `None`.
            vec![0xc3],
            b"a\xc3".to_vec(),
            // And cut short by the start of the next sequence.
            b"a\xc3\xc3\xa9".to_vec(),
            // Valid multi-byte sequences count as their own bytes.
            "h\u{e9}llo".as_bytes().to_vec(),
            "h\u{e9}llo\u{fffd}".as_bytes().to_vec(),
            // An over-long encoding of NUL, which UTF-8 forbids.
            vec![0xc0, 0x80],
            // A lone surrogate's encoding, likewise.
            vec![0xed, 0xa0, 0x80],
        ] {
            assert_eq!(
                lossy_len(&bytes),
                String::from_utf8_lossy(&bytes).len(),
                "{bytes:02x?}"
            );
        }
    }
}
