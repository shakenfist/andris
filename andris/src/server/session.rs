//! Sessions: one client's set of channels, and the registry that holds
//! the sessions andris is serving.
//!
//! A main-channel link that authenticates begins a new session, which the
//! registry holds beside the sessions already live, up to the number of
//! clients it was built to hold. Once that many are live, the session
//! whose client has been quiet longest makes way for the new one. Every
//! channel task of a session races its handler against
//! [`Session::cancelled`], so cancelling a session has each channel end
//! its stream, and drops the socket of one that misses
//! [`CANCEL_CLOSE_GRACE`][super::channel::CANCEL_CLOSE_GRACE].
//! A session that makes way is not cancelled straight away, though:
//! spice-server drops the old client without a word, and an
//! auto-reconnecting client takes that for a network fault and takes the
//! session straight back. So such a session is only marked replaced, its
//! main channel tells the client why (see [`Session::replaced`]), and the
//! session ends when that channel does. Its other channels close as soon
//! as the goodbye is written, and its inputs reach the desktop no more
//! from the moment it is replaced.
//!
//! A session holds at most one channel of each type. A new link of a
//! type the session already has replaces the old channel: claiming the
//! type with [`Session::claim_channel`] cancels the previous claim, whose
//! task then drops its handler and socket, running its `Drop` guards.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use shakenfist_spice_protocol::{MOUSE_MODE_CLIENT, MOUSE_MODE_SERVER};
use tokio::sync::watch;
use tracing::info;

use crate::platform::ClipboardReceiver;

use super::link::ServedChannel;
use super::metrics;
use super::stats::{Stats, StatsSnapshot};

/// A one-way cancel signal that any number of tasks can await.
///
/// This is a `watch` channel holding `true` once cancelled: the sender
/// lives as long as the signal, so a waiter never sees it dropped.
#[derive(Debug)]
pub struct Cancel {
    tx: watch::Sender<bool>,
}

impl Cancel {
    pub fn new() -> Self {
        Self {
            tx: watch::Sender::new(false),
        }
    }

    /// Cancel. Every current and future [`Cancel::cancelled`] returns.
    pub fn cancel(&self) {
        self.tx.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    /// Return once [`Cancel::cancel`] has been called. Cancel-safe.
    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        // `self` holds the sender, so this cannot fail; if it somehow
        // did, treating that as cancelled is the safe answer.
        let _ = rx.wait_for(|cancelled| *cancelled).await;
    }
}

impl Default for Cancel {
    fn default() -> Self {
        Self::new()
    }
}

/// How the client reports the pointer: by absolute position (`Client`),
/// or by relative motion (`Server`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseMode {
    Server,
    Client,
}

impl MouseMode {
    /// The mode's `SPICE_MOUSE_MODE_*` value.
    pub fn to_wire(self) -> u32 {
        match self {
            MouseMode::Server => MOUSE_MODE_SERVER,
            MouseMode::Client => MOUSE_MODE_CLIENT,
        }
    }

    /// The mode's `SPICE_MOUSE_MODE_*` value as the `u16` that
    /// `MAIN_MOUSE_MODE` carries.
    pub fn to_wire_u16(self) -> u16 {
        // Both values are checked to fit when this compiles.
        const SERVER: u16 = narrow(MOUSE_MODE_SERVER);
        const CLIENT: u16 = narrow(MOUSE_MODE_CLIENT);
        match self {
            MouseMode::Server => SERVER,
            MouseMode::Client => CLIENT,
        }
    }

    /// The mode a `SPICE_MOUSE_MODE_*` value names, if any.
    pub fn from_wire(value: u32) -> Option<Self> {
        match value {
            MOUSE_MODE_SERVER => Some(MouseMode::Server),
            MOUSE_MODE_CLIENT => Some(MouseMode::Client),
            _ => None,
        }
    }
}

/// `value` as a `u16`. Called only in constants, where a value that does
/// not fit fails the build.
const fn narrow(value: u32) -> u16 {
    assert!(
        value <= u16::MAX as u32,
        "a mouse mode does not fit in 16 bits"
    );
    value as u16
}

/// The first of a session's channels to close by itself, rather than
/// because the session ended, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedFirst {
    /// The channel's name.
    pub channel: &'static str,
    /// The error that closed it, or `None` if the client closed it.
    pub error: Option<String>,
}

impl std::fmt::Display for ClosedFirst {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.error {
            Some(error) => write!(f, "the {} channel failed: {error}", self.channel),
            None => write!(f, "the client closed the {} channel", self.channel),
        }
    }
}

/// One client's session: the channels linked with its id.
#[derive(Debug)]
pub struct Session {
    id: u32,
    /// The address the session's main channel linked from.
    peer: SocketAddr,
    started: Instant,
    /// The clock [`Session::quiet_for`] measures on. Tokio's rather than
    /// the standard library's, so that a test can advance it instead of
    /// waiting, and its own rather than `started`, which is the zero of
    /// the multimedia clock the wire carries and must stay comparable
    /// with the capture's standard-library instants.
    heard_from: tokio::time::Instant,
    /// Microseconds on `heard_from`'s clock at which a message was last
    /// received on one of the session's channels, or zero if none has
    /// been. An atomic rather than a lock because every message on every
    /// channel stamps it, from that channel's own task, so a lock here
    /// would make the channels wait on each other for a single store.
    last_heard: AtomicU64,
    mouse_mode: watch::Sender<MouseMode>,
    /// Text another client put on the desktop's clipboard, for this
    /// session's agent to offer its own client. Written by the other
    /// sessions' agents and read only by this one's, and a `watch`
    /// rather than a queue because only the latest text matters: a
    /// clipboard holds one text, so a text not yet offered is replaced
    /// rather than queued behind.
    crossed: watch::Sender<Option<Arc<str>>>,
    cancel: Cancel,
    /// Fired once a new client replaces this session.
    replaced: Cancel,
    /// Fired to close every channel but main.
    secondary_closed: Cancel,
    /// The address of the client that replaced this session.
    replaced_by: OnceLock<SocketAddr>,
    /// The first channel to close by itself, and why.
    closed_first: OnceLock<ClosedFirst>,
    /// How long the session had been quiet when its deadline passed, if
    /// it passed one.
    timed_out: OnceLock<Duration>,
    /// The channel serving each type, by its claim's cancel signal.
    channels: Mutex<HashMap<ServedChannel, Arc<Cancel>>>,
    stats: Stats,
}

impl Session {
    fn new(id: u32, peer: SocketAddr) -> Self {
        Self {
            id,
            peer,
            started: Instant::now(),
            heard_from: tokio::time::Instant::now(),
            last_heard: AtomicU64::new(0),
            mouse_mode: watch::Sender::new(MouseMode::Client),
            crossed: watch::Sender::new(None),
            cancel: Cancel::new(),
            replaced: Cancel::new(),
            secondary_closed: Cancel::new(),
            replaced_by: OnceLock::new(),
            closed_first: OnceLock::new(),
            timed_out: OnceLock::new(),
            channels: Mutex::new(HashMap::new()),
            stats: Stats::default(),
        }
    }

    /// A receiver of text other clients put on the desktop's clipboard.
    /// It sees only what crosses from now on, since `subscribe` marks
    /// what was sent before it as seen: text that crossed before this
    /// session began went to the clients that were connected then, and
    /// is on the desktop for this one to paste rather than being
    /// offered to it again.
    pub fn crossings(&self) -> ClipboardReceiver {
        self.crossed.subscribe()
    }

    /// Offer this session's client `text`, which another client put on
    /// the desktop's clipboard. Never blocks, and replaces any text this
    /// session's agent has not offered yet.
    pub fn cross(&self, text: Arc<str>) {
        self.crossed.send_replace(Some(text));
    }

    fn channels(&self) -> MutexGuard<'_, HashMap<ServedChannel, Arc<Cancel>>> {
        // Each update is a single insert or remove, so a panic while
        // holding the lock cannot leave the map half-updated.
        self.channels
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Claim `channel` for a newly linked channel, cancelling the claim of
    /// the channel of that type already serving, if any. The returned
    /// claim's [`ChannelClaim::replaced`] returns once a later link claims
    /// the type in turn.
    pub fn claim_channel(self: &Arc<Self>, channel: ServedChannel) -> ChannelClaim {
        let cancel = Arc::new(Cancel::new());
        if let Some(old) = self.channels().insert(channel, cancel.clone()) {
            info!(
                session = self.id,
                channel = channel.name(),
                "a new link replaces the session's channel of this type"
            );
            old.cancel();
        }
        ChannelClaim {
            session: self.clone(),
            channel,
            cancel,
        }
    }

    /// The session id: the main channel's `INIT` carries it, and each
    /// secondary channel's link must name it.
    pub fn id(&self) -> u32 {
        self.id
    }

    /// The address the session's main channel linked from, for the log.
    pub fn peer(&self) -> SocketAddr {
        self.peer
    }

    /// The session's metrics, for its channels to update.
    pub fn counters(&self) -> &Stats {
        &self.stats
    }

    /// The session's metrics so far.
    pub fn stats(&self) -> StatsSnapshot {
        self.stats.snapshot()
    }

    /// When the session began: the zero of its clock, from which the
    /// multimedia time is counted.
    pub fn started(&self) -> Instant {
        self.started
    }

    /// Time since the session began.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Record that a message arrived on one of the session's channels.
    ///
    /// Any message counts, down to the `PONG` answering andris's own
    /// `PING`, which is the most generous reading of a client still
    /// being there: a client whose user is looking at an unchanging
    /// desktop sends nothing else, and must not look abandoned for it.
    pub fn heard(&self) {
        let micros = u64::try_from(self.heard_from.elapsed().as_micros()).unwrap_or(u64::MAX);
        // Two channels can read the clock and then store in the other
        // order, so keep the later reading rather than the later store:
        // the stamp only ever moves forward.
        self.last_heard.fetch_max(micros, Ordering::Relaxed);
    }

    /// How long since a message last arrived on any of the session's
    /// channels, counting from when the session began if none ever has.
    pub fn quiet_for(&self) -> Duration {
        let heard = Duration::from_micros(self.last_heard.load(Ordering::Relaxed));
        self.heard_from.elapsed().saturating_sub(heard)
    }

    /// The session's monotonic clock, in nanoseconds since it began.
    /// `PING` timestamps use it, so a `PONG` carries its own send time.
    pub fn clock_ns(&self) -> u64 {
        u64::try_from(self.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    /// The session's mouse mode. The main channel changes it and the
    /// inputs channel reads it; `subscribe()` gives a receiver.
    pub fn mouse_mode(&self) -> &watch::Sender<MouseMode> {
        &self.mouse_mode
    }

    /// End the session: each of its channels closes.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Return once the session has been cancelled. Cancel-safe.
    pub async fn cancelled(&self) {
        self.cancel.cancelled().await
    }

    /// Mark the session replaced by a client from `by`. Only the first
    /// replacement is recorded; there can be no other.
    ///
    /// [`SessionRegistry::begin`] calls this on the session it evicts
    /// when a client arrives and every slot is taken. It starts the
    /// farewell rather than ending the session: the main channel tells
    /// the client why it is going, the other channels close, and the
    /// session ends when the main channel does.
    pub(crate) fn replace(&self, by: SocketAddr) {
        let _ = self.replaced_by.set(by);
        self.replaced.cancel();
    }

    /// Whether a new client has replaced this session. Its inputs
    /// channel checks this, so the replaced client's input does not reach
    /// the desktop the new client now has.
    pub fn is_replaced(&self) -> bool {
        self.replaced.is_cancelled()
    }

    /// The address of the client that replaced this session, if one has.
    pub fn replaced_by(&self) -> Option<SocketAddr> {
        self.replaced_by.get().copied()
    }

    /// Return once a new client has replaced this session. Cancel-safe.
    ///
    /// The session carries on until its main channel has told the client
    /// why it is going (the main channel's farewell) and closed, and then
    /// ends as any session does when its main channel does. The server
    /// ends it regardless if that takes too long.
    pub async fn replaced(&self) {
        self.replaced.cancelled().await
    }

    /// Record that a channel closed by itself, not because the session
    /// ended. True if it is the first of the session's channels to; only
    /// the first is kept, since the first is usually the cause of the
    /// rest.
    pub fn note_closed(&self, closed: ClosedFirst) -> bool {
        self.closed_first.set(closed).is_ok()
    }

    /// The first of the session's channels to close by itself, if one
    /// has, and why.
    pub fn closed_first(&self) -> Option<&ClosedFirst> {
        self.closed_first.get()
    }

    /// Record that the session went unheard from for longer than it was
    /// allowed to, having then been quiet for `quiet_for`. Only the
    /// first such record is kept; there can be no other, since the
    /// session ends as soon as it is made.
    ///
    /// Unlike a replacement this starts nothing: the session ends
    /// because the task that drove its main channel is dropped, and the
    /// record is here only so that the session's summary can say why it
    /// ended.
    pub(crate) fn time_out(&self, quiet_for: Duration) {
        let _ = self.timed_out.set(quiet_for);
    }

    /// How long the session had been quiet when it passed its deadline,
    /// if it passed one.
    pub fn timed_out(&self) -> Option<Duration> {
        self.timed_out.get().copied()
    }

    /// Close every channel of the session but main, which carries on
    /// alone. A replaced session's main channel calls this once its
    /// goodbye is written: a client that saw another channel close first
    /// could take that for a fault and reconnect.
    pub fn close_secondary_channels(&self) {
        self.secondary_closed.cancel();
    }

    /// Return once [`Session::close_secondary_channels`] has been called.
    /// Cancel-safe.
    pub async fn secondary_channels_closed(&self) {
        self.secondary_closed.cancelled().await
    }
}

/// A channel's hold on its type within a session. Dropping it frees the
/// type, unless a later claim has already taken it.
#[derive(Debug)]
pub struct ChannelClaim {
    session: Arc<Session>,
    channel: ServedChannel,
    cancel: Arc<Cancel>,
}

impl ChannelClaim {
    /// Return once a later link has claimed this channel's type.
    /// Cancel-safe.
    pub async fn replaced(&self) {
        self.cancel.cancelled().await
    }

    pub fn is_replaced(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

impl Drop for ChannelClaim {
    fn drop(&mut self) {
        let mut channels = self.session.channels();
        if channels
            .get(&self.channel)
            .is_some_and(|current| Arc::ptr_eq(current, &self.cancel))
        {
            channels.remove(&self.channel);
        }
    }
}

#[derive(Debug, Default)]
struct RegistryState {
    /// The live sessions, in the order they began. A `Vec` rather than a
    /// map keyed by id because only a handful of sessions are ever live
    /// at once and an id is looked up once per secondary channel linked,
    /// not once per message; its order also makes what the registry
    /// reports deterministic to log and to test.
    live: Vec<Arc<Session>>,
    /// Sessions replaced and not yet ended: each lives on while its main
    /// channel says goodbye, and a shutdown must end those too.
    replaced: Vec<Weak<Session>>,
    closed: bool,
}

impl RegistryState {
    /// Whether any session the registry knows is using `id`. Two
    /// sessions sharing an id would make [`SessionRegistry::lookup`]
    /// ambiguous, and so could attach a secondary channel to the wrong
    /// client's session.
    ///
    /// The check against the replaced sessions is best-effort: they are
    /// held only weakly, so once a session saying goodbye has been
    /// dropped by its channels there is nothing left to ask for an id,
    /// and that id becomes available again. That is as much as can be
    /// known and it is enough, because a session no task holds has no
    /// channel left to look it up.
    fn id_taken(&self, id: u32) -> bool {
        self.live.iter().any(|session| session.id() == id)
            || self
                .replaced
                .iter()
                .filter_map(Weak::upgrade)
                .any(|session| session.id() == id)
    }

    /// Where in the live set the session that has been quiet longest is,
    /// and for how long, or `None` if no session is live.
    ///
    /// Each session is measured once rather than compared as it is read:
    /// every channel of every session stamps its own measure, so reading
    /// one twice could give two answers and make the comparison no
    /// comparison at all. Equally quiet sessions resolve to the one that
    /// began first: of two sessions heard from equally recently, the newer
    /// keeps its slot.
    fn longest_quiet(&self) -> Option<(usize, Duration)> {
        self.live
            .iter()
            .enumerate()
            .map(|(index, session)| (index, session.quiet_for()))
            .reduce(|quietest, session| {
                if session.1 > quietest.1 {
                    session
                } else {
                    quietest
                }
            })
    }
}

/// Holds the sessions andris is serving.
#[derive(Debug)]
pub struct SessionRegistry {
    state: Mutex<RegistryState>,
    /// How many sessions may be live at once. It lives here, beside the
    /// code that enforces it, so that two callers of
    /// [`SessionRegistry::begin`] cannot disagree about it.
    max_clients: NonZeroUsize,
}

/// How many clients are connected, read from the [`SessionRegistry`]. A
/// channel handler is given this and not the registry: one that began or
/// ended sessions from inside a message would be deciding who is
/// connected while serving one of them.
#[derive(Clone, Debug)]
pub struct ClientCount(Arc<SessionRegistry>);

impl ClientCount {
    /// How many sessions are live.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether no session is live.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl SessionRegistry {
    /// A handle that reads how many sessions are live, and nothing else.
    pub fn client_count(self: &Arc<Self>) -> ClientCount {
        ClientCount(self.clone())
    }

    /// A registry holding `max_clients` sessions at once.
    pub fn new(max_clients: NonZeroUsize) -> Self {
        Self {
            state: Mutex::new(RegistryState::default()),
            max_clients,
        }
    }

    fn state(&self) -> MutexGuard<'_, RegistryState> {
        // The state is replaced whole under the lock, so a panic while
        // holding it cannot leave it half-updated: recover from poison.
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Begin a new session for a client from `peer`, with a random id
    /// that no session the registry knows is using. The sessions already
    /// live carry on, unless every slot is taken: then the session whose
    /// client has been quiet longest makes way for the new one (see
    /// [`Session::replaced`]). Fails once the registry is closed.
    pub fn begin(&self, peer: SocketAddr) -> Result<Arc<Session>> {
        self.begin_with_ids(peer, std::iter::repeat_with(rand::random))
    }

    /// [`SessionRegistry::begin`], taking candidate session ids from
    /// `ids`. The server draws them at random; a test narrows the source
    /// to a few values, where a collision is certain rather than a draw
    /// from 2^32 that would never be seen.
    fn begin_with_ids(
        &self,
        peer: SocketAddr,
        mut ids: impl Iterator<Item = u32>,
    ) -> Result<Arc<Session>> {
        let mut state = self.state();
        if state.closed {
            bail!("andris is shutting down, so no new session can begin");
        }
        // Zero is not a session id: a main channel's link carries zero
        // when the client has no session yet, so a session with that id
        // could be named by a client that meant to ask for a new one.
        let id = ids
            .find(|&id| id != 0 && !state.id_taken(id))
            .expect("the source of session ids ran dry");
        let session = Arc::new(Session::new(id, peer));
        // A session saying goodbye is held weakly, so drop the holds on
        // those that have ended rather than keeping one for every client
        // the process has ever served.
        state.replaced.retain(|s| s.strong_count() > 0);
        if state.live.len() >= self.max_clients.get() {
            // Every slot is taken, so the client that has said nothing
            // for longest gives up its own. It goes the way a client
            // replaced has always gone: marked replaced rather than
            // cancelled, out of the live set but held weakly while its
            // main channel tells it why, and ended when that channel
            // closes. With one slot there is only ever one session to
            // choose, so one client at a time needs no rule of its own.
            let (quietest, quiet_for) = state
                .longest_quiet()
                .expect("a live session, since at least one slot is taken");
            let old = state.live.remove(quietest);
            info!(
                old = old.id(),
                old_peer = %old.peer(),
                old_quiet_for_ms = quiet_for.as_millis(),
                new = id,
                new_peer = %peer,
                "a new client replaces the session that has been quiet longest"
            );
            old.replace(peer);
            state.replaced.push(Arc::downgrade(&old));
        }
        state.live.push(session.clone());
        metrics::session_begun();
        info!(session = id, %peer, live = state.live.len(), "session begins");
        Ok(session)
    }

    /// The live session whose id is `id`, if there is one. A session that
    /// has been cancelled is not offered: its channels are already
    /// closing, so a secondary channel linking to it would be served by
    /// nothing.
    pub fn lookup(&self, id: u32) -> Option<Arc<Session>> {
        self.state()
            .live
            .iter()
            .find(|session| session.id() == id && !session.is_cancelled())
            .cloned()
    }

    /// The live sessions, in the order they began.
    pub fn sessions(&self) -> Vec<Arc<Session>> {
        self.state().live.clone()
    }

    /// How many sessions are live.
    pub fn len(&self) -> usize {
        self.state().live.len()
    }

    /// Whether no session is live.
    pub fn is_empty(&self) -> bool {
        self.state().live.is_empty()
    }

    /// Cancel `session`, and forget it if it is still live.
    pub fn end(&self, session: &Session) {
        session.cancel();
        let mut state = self.state();
        let live = state.live.len();
        state.live.retain(|s| s.id() != session.id());
        if state.live.len() < live {
            info!(
                session = session.id(),
                live = state.live.len(),
                "session ends"
            );
        }
    }

    /// Cancel every live session, and any replaced one still saying
    /// goodbye, and refuse new ones.
    pub fn close(&self) {
        let mut state = self.state();
        state.closed = true;
        for session in state.live.drain(..) {
            session.cancel();
        }
        for session in state.replaced.drain(..).filter_map(|s| s.upgrade()) {
            session.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancel_wakes_waiters_before_and_after() {
        let cancel = Arc::new(Cancel::new());
        let waiter = {
            let cancel = cancel.clone();
            tokio::spawn(async move { cancel.cancelled().await })
        };
        assert!(!cancel.is_cancelled());
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .unwrap()
            .unwrap();
        // A waiter that arrives late returns at once.
        tokio::time::timeout(Duration::from_secs(5), cancel.cancelled())
            .await
            .unwrap();
    }

    fn peer(n: u8) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, n], 5900))
    }

    /// A registry holding `max_clients` sessions at once. Each test asks
    /// for as many slots as the clients it brings, so that only the tests
    /// about capacity ever reach it.
    fn registry_holding(max_clients: usize) -> SessionRegistry {
        SessionRegistry::new(NonZeroUsize::new(max_clients).unwrap())
    }

    /// The ids of the live sessions, in the order they began.
    fn ids(registry: &SessionRegistry) -> Vec<u32> {
        registry
            .sessions()
            .iter()
            .map(|session| session.id())
            .collect()
    }

    /// Put `session` where the registry keeps a session that is saying
    /// goodbye: out of the live set, held only weakly while its main
    /// channel writes the farewell, and marked replaced by a client from
    /// `to`. The registry puts a session there when it evicts one, which
    /// needs a client turned away to do it; a test that wants a session
    /// saying goodbye without filling the registry builds the state here
    /// instead.
    fn say_goodbye(registry: &SessionRegistry, session: &Arc<Session>, to: SocketAddr) {
        let mut state = registry.state();
        state.live.retain(|s| s.id() != session.id());
        state.replaced.push(Arc::downgrade(session));
        drop(state);
        session.replace(to);
    }

    /// Two clients each hold a session, neither disturbing the other, and
    /// the registry reports them in the order they began.
    #[test]
    fn two_sessions_live_at_once() {
        let registry = registry_holding(2);
        let first = registry.begin(peer(1)).unwrap();
        assert_ne!(first.id(), 0);
        assert_eq!(first.peer(), peer(1));
        assert_eq!(registry.len(), 1);

        let second = registry.begin(peer(2)).unwrap();
        assert_ne!(second.id(), first.id());
        assert_eq!(second.peer(), peer(2));
        assert_eq!(registry.len(), 2);
        assert!(!registry.is_empty());
        assert_eq!(ids(&registry), vec![first.id(), second.id()]);

        for session in [&first, &second] {
            assert!(!session.is_replaced());
            assert!(!session.is_cancelled());
            assert_eq!(session.replaced_by(), None);
        }
    }

    /// A secondary channel's link names a session, and gets that session.
    /// One that has been cancelled is not offered, even before it leaves
    /// the live set: its channels are already closing.
    #[test]
    fn lookup_finds_each_session_by_id() {
        let registry = registry_holding(2);
        let first = registry.begin(peer(1)).unwrap();
        let second = registry.begin(peer(2)).unwrap();
        assert_eq!(registry.lookup(first.id()).map(|s| s.peer()), Some(peer(1)));
        assert_eq!(
            registry.lookup(second.id()).map(|s| s.peer()),
            Some(peer(2))
        );
        assert!(registry.lookup(0).is_none(), "zero is never a session id");

        first.cancel();
        assert!(registry.lookup(first.id()).is_none());
        assert!(registry.lookup(second.id()).is_some());
    }

    #[tokio::test]
    async fn replaced_returns_once_replaced() {
        let registry = registry_holding(1);
        let first = registry.begin(peer(1)).unwrap();
        let waiter = {
            let first = first.clone();
            tokio::spawn(async move { first.replaced().await })
        };
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());

        say_goodbye(&registry, &first, peer(2));
        assert_eq!(first.replaced_by(), Some(peer(2)));
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .unwrap()
            .unwrap();
    }

    /// A session is quiet from the moment it begins, so one that has
    /// never been heard from is quieter than one that has, and each
    /// message heard resets the measure.
    #[tokio::test(start_paused = true)]
    async fn quiet_for_grows_until_the_session_is_heard_from() {
        let session = registry_holding(1).begin(peer(1)).unwrap();
        assert_eq!(session.quiet_for(), Duration::ZERO, "it just began");

        tokio::time::advance(Duration::from_secs(60)).await;
        assert_eq!(session.quiet_for(), Duration::from_secs(60));

        session.heard();
        assert_eq!(session.quiet_for(), Duration::ZERO);
        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(session.quiet_for(), Duration::from_secs(5));

        // The quieter of two sessions is the one with the older stamp,
        // which is what chooses between them.
        let other = registry_holding(1).begin(peer(2)).unwrap();
        other.heard();
        assert!(session.quiet_for() > other.quiet_for());
    }

    /// A `ClientCount` taken before sessions begin still sees them begin
    /// and end.
    #[test]
    fn client_count_follows_the_registry() {
        let registry = Arc::new(registry_holding(2));
        let count = registry.client_count();
        assert!(count.is_empty());
        let session = registry.begin(peer(1)).unwrap();
        assert_eq!(count.len(), 1);
        assert!(!count.is_empty());
        registry.end(&session);
        assert!(count.is_empty());
    }

    /// One client's channels closing ends that session alone.
    #[test]
    fn ending_one_session_leaves_the_other() {
        let registry = registry_holding(2);
        let first = registry.begin(peer(1)).unwrap();
        let second = registry.begin(peer(2)).unwrap();

        registry.end(&first);
        assert!(first.is_cancelled());
        assert!(!second.is_cancelled());
        assert_eq!(ids(&registry), vec![second.id()]);

        // A second end of the same session is no more than a cancel: the
        // registry has already forgotten it, and the other session stays.
        registry.end(&first);
        assert_eq!(ids(&registry), vec![second.id()]);

        registry.end(&second);
        assert!(second.is_cancelled());
        assert!(registry.is_empty());
    }

    #[test]
    fn close_cancels_and_refuses() {
        let registry = registry_holding(1);
        let session = registry.begin(peer(1)).unwrap();
        registry.close();
        assert!(session.is_cancelled());
        assert!(registry.begin(peer(1)).is_err());
        assert!(registry.is_empty());
    }

    /// A session saying goodbye lives on out of the live set, so a
    /// shutdown has two places to look; it must end every session in
    /// both at once.
    #[test]
    fn close_cancels_live_and_replaced_sessions() {
        let registry = registry_holding(3);
        let leaving = registry.begin(peer(1)).unwrap();
        let first = registry.begin(peer(2)).unwrap();
        let second = registry.begin(peer(3)).unwrap();
        say_goodbye(&registry, &leaving, peer(2));
        assert_eq!(ids(&registry), vec![first.id(), second.id()]);
        assert!(leaving.is_replaced());
        assert!(!leaving.is_cancelled(), "it is still saying goodbye");

        registry.close();
        for session in [&leaving, &first, &second] {
            assert!(session.is_cancelled(), "session {} lives on", session.id());
        }
    }

    /// The registry does not keep a hold on a session that has ended: it
    /// drops the dead ones as each new session begins, rather than
    /// growing a list for the life of the process.
    #[test]
    fn ended_replaced_sessions_are_forgotten() {
        let registry = registry_holding(2);
        let first = registry.begin(peer(1)).unwrap();
        let second = registry.begin(peer(2)).unwrap();
        say_goodbye(&registry, &first, peer(3));
        say_goodbye(&registry, &second, peer(3));
        registry.end(&first);
        drop(first);
        assert_eq!(registry.state().replaced.len(), 2);

        registry.begin(peer(3)).unwrap();
        assert_eq!(registry.state().replaced.len(), 1);
    }

    /// No two sessions the registry knows share an id, whether live or
    /// saying goodbye, so a secondary channel naming one can only be
    /// given that one. Proven over a narrowed source of candidate ids,
    /// where a collision is certain, since the server's random source
    /// would offer one about once in 2^32 sessions.
    #[test]
    fn ids_are_unique_across_live_and_replaced_sessions() {
        // Room for every client this test brings, so no eviction can
        // free an id and make the check look stricter than it is.
        let registry = registry_holding(4);
        // Zero, which is never a session id, and four usable candidates,
        // offered over and over: each session takes the first candidate
        // no other session holds.
        let candidates = || [0u32, 1, 2, 3, 4].into_iter().cycle();
        let first = registry.begin_with_ids(peer(1), candidates()).unwrap();
        let second = registry.begin_with_ids(peer(2), candidates()).unwrap();
        let third = registry.begin_with_ids(peer(3), candidates()).unwrap();
        assert_eq!([first.id(), second.id(), third.id()], [1, 2, 3]);

        // A session saying goodbye still holds its id, though it has left
        // the live set.
        say_goodbye(&registry, &first, peer(4));
        let fourth = registry.begin_with_ids(peer(4), candidates()).unwrap();
        assert_eq!(fourth.id(), 4);

        // Once its channels have dropped it there is nothing left to ask
        // for that id, and it is offered again: this is the gap in the
        // best-effort check against the sessions saying goodbye. It is
        // harmless, because a session nothing holds has no channel left
        // to look it up.
        let freed = first.id();
        drop(first);
        let fifth = registry.begin_with_ids(peer(5), candidates()).unwrap();
        assert_eq!(fifth.id(), freed);
    }

    /// With one slot, the client in it is the only one there is to
    /// choose, so a second client takes the desktop and the first is
    /// told why: the behaviour andris had before it could hold more
    /// than one client, falling out of the same rule rather than being
    /// written again for this case.
    #[test]
    fn one_slot_replaces_the_session_in_it() {
        let registry = registry_holding(1);
        let first = registry.begin(peer(1)).unwrap();
        assert_ne!(first.id(), 0);
        assert_eq!(first.peer(), peer(1));
        assert_eq!(ids(&registry), vec![first.id()]);
        assert!(registry.lookup(first.id()).is_some());
        assert_eq!(first.replaced_by(), None);

        let second = registry.begin(peer(2)).unwrap();
        assert_ne!(second.id(), first.id());
        assert_eq!(ids(&registry), vec![second.id()]);
        assert_eq!(first.replaced_by(), Some(peer(2)));
        assert!(first.is_replaced());
        assert!(!first.is_cancelled(), "it has a goodbye to write first");
        assert_eq!(second.replaced_by(), None);
        assert!(!second.is_replaced());
        assert!(!second.is_cancelled());
        assert!(registry.lookup(first.id()).is_none());
        assert!(registry.lookup(second.id()).is_some());
        // Held weakly while it says goodbye, so a shutdown can still
        // reach it.
        assert_eq!(registry.state().replaced.len(), 1);

        registry.end(&first);
        assert!(first.is_cancelled());
        assert_eq!(ids(&registry), vec![second.id()]);
    }

    /// At capacity the client that has said nothing for longest gives up
    /// its slot, whenever it arrived: the choice is made on the stamp
    /// each message leaves, not on the order the clients connected in.
    #[tokio::test(start_paused = true)]
    async fn at_capacity_the_quietest_session_is_evicted() {
        let registry = registry_holding(2);
        let first = registry.begin(peer(1)).unwrap();
        let second = registry.begin(peer(2)).unwrap();

        // The client that connected first is the one still talking, so
        // the one that connected after it is the quieter.
        tokio::time::advance(Duration::from_secs(10)).await;
        first.heard();
        tokio::time::advance(Duration::from_secs(10)).await;
        assert!(first.quiet_for() < second.quiet_for());

        let third = registry.begin(peer(3)).unwrap();
        assert_eq!(ids(&registry), vec![first.id(), third.id()]);
        assert!(second.is_replaced());
        assert_eq!(second.replaced_by(), Some(peer(3)));
        assert!(!second.is_cancelled(), "it has a goodbye to write first");
        assert!(registry.lookup(second.id()).is_none());
        assert_eq!(registry.state().replaced.len(), 1);

        assert!(!first.is_replaced(), "the client still talking stays");
        assert!(!third.is_replaced());
        assert!(registry.lookup(first.id()).is_some());
        assert!(registry.lookup(third.id()).is_some());
    }

    /// A client that has only just arrived has had no chance to say
    /// anything, so it is never the one turned away: neither the client
    /// arriving, which is not yet a session to choose from, nor the
    /// newest of those already live when every session is equally quiet.
    #[tokio::test(start_paused = true)]
    async fn at_capacity_the_newest_session_is_not_evicted() {
        let registry = registry_holding(2);
        let first = registry.begin(peer(1)).unwrap();
        let second = registry.begin(peer(2)).unwrap();
        assert_eq!(
            first.quiet_for(),
            second.quiet_for(),
            "neither has been heard from, and no time has passed"
        );

        let third = registry.begin(peer(3)).unwrap();
        assert_eq!(ids(&registry), vec![second.id(), third.id()]);
        assert!(first.is_replaced(), "the session that began first goes");
        assert!(!second.is_replaced());
        assert!(!third.is_replaced());
        assert_eq!(third.quiet_for(), Duration::ZERO);
    }

    #[test]
    fn a_second_claim_replaces_the_first() {
        let session = registry_holding(1).begin(peer(1)).unwrap();
        let first = session.claim_channel(ServedChannel::Display);
        let inputs = session.claim_channel(ServedChannel::Inputs);
        assert!(!first.is_replaced());

        let second = session.claim_channel(ServedChannel::Display);
        assert!(first.is_replaced());
        assert!(!second.is_replaced());
        assert!(!inputs.is_replaced(), "other types are untouched");

        // The replaced claim's drop leaves the new one in place.
        drop(first);
        let third = session.claim_channel(ServedChannel::Display);
        assert!(second.is_replaced());

        // Once dropped, a type is free and a new claim replaces nothing.
        drop(third);
        drop(second);
        assert!(session.channels().get(&ServedChannel::Display).is_none());
        let fourth = session.claim_channel(ServedChannel::Display);
        assert!(!fourth.is_replaced());
    }

    /// Only the first channel to close is kept.
    #[test]
    fn only_the_first_close_is_noted() {
        let session = Session::new(1, peer(1));
        assert_eq!(session.closed_first(), None);
        let inputs = ClosedFirst {
            channel: "inputs",
            error: Some("injecting a key: gone".into()),
        };
        assert!(session.note_closed(inputs.clone()));
        assert!(!session.note_closed(ClosedFirst {
            channel: "main",
            error: None,
        }));
        assert_eq!(session.closed_first(), Some(&inputs));
        assert_eq!(
            inputs.to_string(),
            "the inputs channel failed: injecting a key: gone"
        );
        assert_eq!(
            ClosedFirst {
                channel: "main",
                error: None
            }
            .to_string(),
            "the client closed the main channel"
        );
    }

    #[test]
    fn mouse_mode_wire_values() {
        for mode in [MouseMode::Server, MouseMode::Client] {
            assert_eq!(MouseMode::from_wire(mode.to_wire()), Some(mode));
            assert_eq!(u32::from(mode.to_wire_u16()), mode.to_wire());
        }
        assert_eq!(MouseMode::from_wire(0), None);
        let session = Session::new(1, peer(1));
        assert_eq!(*session.mouse_mode().borrow(), MouseMode::Client);
    }
}
