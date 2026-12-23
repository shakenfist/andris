//! Shared test support: an in-process andris on the synthetic platform,
//! and a SPICE client built on ryll's client-side link drivers.
//!
//! Every wait has a timeout, so a broken server fails a test rather
//! than hanging it.

// Each test crate uses only some of this module.
#![allow(dead_code)]
// Test support, where a failed unwrap is a failed test. clippy's
// allow-unwrap-in-tests covers only #[test] functions themselves.
#![allow(clippy::unwrap_used)]

pub mod agent;
pub mod display;
pub mod input;

use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use andris::config::Ticket;
use andris::platform::synthetic::SyntheticPlatform;
use andris::platform::{AudioSource, Platform, Size};
use andris::server::session::Session;
use andris::server::{
    DisplayOptions, HandshakeTimeouts, Server, ServerHandle, ServerOptions, TlsOptions,
};
use shakenfist_spice_protocol::link::{
    SpiceLinkMess, SpiceLinkReply, SpiceStream, default_channel_caps, perform_auth,
    perform_link_with_caps,
};
use shakenfist_spice_protocol::messages::{
    Ping, Pong, ReceiveBuffer, ReceivedMessage, WireType, make_message,
};
use shakenfist_spice_protocol::{ChannelType, SpiceError, capabilities, main_client, main_server};
use tempfile::NamedTempFile;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpSocket, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tracing_subscriber::fmt::MakeWriter;

/// The ticket every test server in this process uses. It is random, so
/// no test can depend on its value and none is written in the source.
pub fn ticket() -> &'static str {
    static TICKET: OnceLock<String> = OnceLock::new();
    TICKET.get_or_init(|| format!("andris-test-{:016x}", rand::random::<u64>()))
}

/// How long any one wait may take. Generous, because RSA key generation
/// in a debug build is slow, and several may run at once.
pub const WAIT: Duration = Duration::from_secs(20);

/// The frame interval of a server from [`TestServer::start`].
pub const FRAME_INTERVAL: Duration = Duration::from_millis(50);

/// The largest message body the test client accepts.
const MAX_BODY: usize = 16 * 1024 * 1024;

/// Send the server's logs to the test's output, filtered by `RUST_LOG`.
fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_test_writer()
        .try_init();
}

/// The display options of a test server unless a test says otherwise:
/// andris's own, but for [`FRAME_INTERVAL`].
pub fn display_options() -> DisplayOptions {
    DisplayOptions {
        frame_interval: FRAME_INTERVAL,
        ..DisplayOptions::default()
    }
}

/// An andris serving a synthetic desktop on loopback. Dropping it shuts
/// the server down.
pub struct TestServer {
    pub handle: ServerHandle,
    pub platform: Arc<SyntheticPlatform>,
    /// The TLS certificate, for clients to trust, if there is a TLS
    /// listener.
    pub certificate: Option<CertificateDer<'static>>,
}

/// One client at a time, which is what andris served when these tests
/// were written: they assert that a second client takes the desktop from
/// the first, which the shipped default of three would not do.
const ONE_CLIENT: NonZeroUsize = NonZeroUsize::MIN;

/// No liveness deadline, which is what a test server runs with unless it
/// asks for one: the suite paces itself, and a test written against that
/// pacing must not lose its session for having nothing to say.
const NO_DEADLINE: Option<Duration> = None;

impl TestServer {
    /// A server with only a plain listener.
    pub async fn start() -> Self {
        Self::start_with(false, FRAME_INTERVAL, HandshakeTimeouts::default()).await
    }

    /// A server with only a plain listener, starting display frames at
    /// most every `frame_interval`.
    pub async fn start_with_frame_interval(frame_interval: Duration) -> Self {
        Self::start_with(false, frame_interval, HandshakeTimeouts::default()).await
    }

    /// A server with only a plain listener, starting display frames at
    /// most every `frame_interval`, whose scrub re-reads the whole
    /// desktop every `scrub_period`.
    pub async fn start_with_intervals(frame_interval: Duration, scrub_period: Duration) -> Self {
        let display = DisplayOptions {
            frame_interval,
            scrub_period,
            ..display_options()
        };
        Self::start_full(false, display, HandshakeTimeouts::default()).await
    }

    /// A server with only a plain listener, whose display channels run
    /// with `display`.
    pub async fn start_tuned(display: DisplayOptions) -> Self {
        Self::start_full(false, display, HandshakeTimeouts::default()).await
    }

    /// A server with only a plain listener, exporting a synthetic
    /// desktop of `size`, whose display channels run with `display`.
    pub async fn start_sized(size: Size, display: DisplayOptions) -> Self {
        Self::start_on(false, size, display, HandshakeTimeouts::default()).await
    }

    /// A server with only a plain listener and the handshake time limits
    /// `timeouts`.
    pub async fn start_with_timeouts(timeouts: HandshakeTimeouts) -> Self {
        Self::start_with(false, FRAME_INTERVAL, timeouts).await
    }

    /// A server with only a plain listener that holds up to `max_clients`
    /// sessions at once. Every other constructor holds one, so a test
    /// about several clients at a time has to ask. With more than one
    /// live session, [`ServerHandle::session`] and [`Self::session_id`]
    /// panic: such a test reads [`ServerHandle::sessions`] instead.
    pub async fn start_with_max_clients(max_clients: u16) -> Self {
        let size = Size {
            width: 256,
            height: 192,
        };
        Self::start_custom(
            false,
            size,
            display_options(),
            HandshakeTimeouts::default(),
            NonZeroUsize::new(usize::from(max_clients))
                .expect("a server holds at least one client"),
            NO_DEADLINE,
            |_| {},
        )
        .await
    }

    /// A server with only a plain listener whose sessions end once
    /// `timeout` has passed without a message arriving on any of their
    /// channels. Every other constructor sets no deadline, so a test
    /// about liveness has to ask; it holds one client, as they do.
    pub async fn start_with_client_timeout(timeout: Duration) -> Self {
        let size = Size {
            width: 256,
            height: 192,
        };
        Self::start_custom(
            false,
            size,
            display_options(),
            HandshakeTimeouts::default(),
            ONE_CLIENT,
            Some(timeout),
            |_| {},
        )
        .await
    }

    /// A server with only a plain listener that holds up to `max_clients`
    /// sessions at once and ends any of them once `timeout` has passed
    /// without a message arriving on any of its channels. The two
    /// constructors that set one of these leave the other at its rig
    /// default, so a test about a quiet client among live ones has to
    /// ask for both.
    pub async fn start_with_max_clients_and_timeout(max_clients: u16, timeout: Duration) -> Self {
        let size = Size {
            width: 256,
            height: 192,
        };
        Self::start_custom(
            false,
            size,
            display_options(),
            HandshakeTimeouts::default(),
            NonZeroUsize::new(usize::from(max_clients))
                .expect("a server holds at least one client"),
            Some(timeout),
            |_| {},
        )
        .await
    }

    /// A server with a TLS listener, whose plain listener redirects.
    pub async fn start_tls() -> Self {
        Self::start_with(true, FRAME_INTERVAL, HandshakeTimeouts::default()).await
    }

    /// A server with a TLS listener and the handshake time limits
    /// `timeouts`.
    pub async fn start_tls_with_timeouts(timeouts: HandshakeTimeouts) -> Self {
        Self::start_with(true, FRAME_INTERVAL, timeouts).await
    }

    async fn start_with(tls: bool, frame_interval: Duration, timeouts: HandshakeTimeouts) -> Self {
        let display = DisplayOptions {
            frame_interval,
            ..display_options()
        };
        Self::start_full(tls, display, timeouts).await
    }

    async fn start_full(tls: bool, display: DisplayOptions, timeouts: HandshakeTimeouts) -> Self {
        let size = Size {
            width: 256,
            height: 192,
        };
        Self::start_on(tls, size, display, timeouts).await
    }

    /// A server with only a plain listener whose platform's sound is
    /// `audio` in place of the synthetic tone: `None` as `--no-audio`
    /// leaves it.
    pub async fn start_with_audio(audio: Option<Arc<dyn AudioSource>>) -> Self {
        let size = Size {
            width: 256,
            height: 192,
        };
        Self::start_custom(
            false,
            size,
            display_options(),
            HandshakeTimeouts::default(),
            ONE_CLIENT,
            NO_DEADLINE,
            move |platform| platform.audio = audio,
        )
        .await
    }

    /// A server whose platform shares no clipboard, as `--no-clipboard`
    /// leaves it.
    pub async fn start_without_clipboard() -> Self {
        let size = Size {
            width: 256,
            height: 192,
        };
        Self::start_custom(
            false,
            size,
            display_options(),
            HandshakeTimeouts::default(),
            ONE_CLIENT,
            NO_DEADLINE,
            |platform| platform.clipboard = None,
        )
        .await
    }

    async fn start_on(
        tls: bool,
        size: Size,
        display: DisplayOptions,
        timeouts: HandshakeTimeouts,
    ) -> Self {
        Self::start_custom(
            tls,
            size,
            display,
            timeouts,
            ONE_CLIENT,
            NO_DEADLINE,
            |_| {},
        )
        .await
    }

    /// A server whose synthetic platform `customise` adjusts before the
    /// server is given it.
    async fn start_custom(
        tls: bool,
        size: Size,
        display: DisplayOptions,
        timeouts: HandshakeTimeouts,
        max_clients: NonZeroUsize,
        client_timeout: Option<Duration>,
        customise: impl FnOnce(&mut Platform),
    ) -> Self {
        init_logging();
        let platform = SyntheticPlatform::new(size).unwrap();
        let (tls_options, certificate) = if tls {
            // Through PEM files, so the server's own loader is exercised.
            let generated =
                rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
            let cert_file = pem_file(&generated.cert.pem());
            let key_file = pem_file(&generated.signing_key.serialize_pem());
            let config =
                andris::server::tls::load_server_config(cert_file.path(), key_file.path()).unwrap();
            let options = TlsOptions {
                listen: "127.0.0.1:0".parse().unwrap(),
                config,
            };
            (Some(options), Some(generated.cert.der().clone()))
        } else {
            (None, None)
        };
        let options = ServerOptions {
            listen: "127.0.0.1:0".parse().unwrap(),
            tls: tls_options,
            ticket: Ticket::new(ticket()).unwrap(),
            display,
            timeouts,
            max_clients,
            client_timeout,
            // The endpoint has tests of its own, in server::metrics: it
            // holds no session, so a port here would only be one more
            // thing every test binds.
            metrics: None,
        };
        // With the tone, so the playback channel is offered: these
        // tests link every channel the server serves.
        let mut seams = platform.platform_with_tone();
        customise(&mut seams);
        let handle = Server::bind(options, seams).await.unwrap().spawn().unwrap();
        Self {
            handle,
            platform,
            certificate,
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.handle.plain_addr()
    }

    pub fn tls_addr(&self) -> SocketAddr {
        self.handle.tls_addr().unwrap()
    }

    /// The current session's id; panics if there is none.
    pub fn session_id(&self) -> u32 {
        self.handle.session_id().expect("there is no session")
    }

    /// Wait until the server has no session.
    pub async fn wait_for_no_session(&self) {
        tokio::time::timeout(WAIT, async {
            while self.handle.session_id().is_some() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the session did not end");
    }

    /// A client on the plain listener, with an authenticated channel.
    pub async fn open(&self, connection_id: u32, channel_type: ChannelType) -> TestClient {
        self.open_with_caps(
            connection_id,
            channel_type,
            default_channel_caps(channel_type),
        )
        .await
    }

    /// A client on the plain listener, with an authenticated channel
    /// whose link advertised `channel_caps` as its channel capabilities.
    pub async fn open_with_caps(
        &self,
        connection_id: u32,
        channel_type: ChannelType,
        channel_caps: u32,
    ) -> TestClient {
        let opened = Instant::now();
        let mut client = TestClient::connect(self.addr()).await;
        let reply = client
            .link_with_caps(connection_id, channel_type, channel_caps)
            .await;
        assert_eq!(reply.error, SpiceError::Ok, "linking {channel_type:?}");
        self.authenticate(client, channel_type, opened).await
    }

    /// Authenticate a linked channel, reporting what a refusal means.
    ///
    /// A secondary channel's session is looked up only after its ticket
    /// has been read, and a session that has ended by then is refused
    /// with the same `PermissionDenied` a wrong ticket gets. The ticket
    /// here is never wrong, so the interesting case is the other one:
    /// the open outlived the session's deadline. `opened` is when the
    /// open began, and the live sessions say whether one is left, so a
    /// failure says which of the two happened instead of leaving a bare
    /// `PermissionDenied` to be guessed at.
    async fn authenticate(
        &self,
        mut client: TestClient,
        channel_type: ChannelType,
        opened: Instant,
    ) -> TestClient {
        if let Err(error) = client.auth(ticket()).await {
            let live = self.live_ids();
            let took = opened.elapsed();
            assert!(
                !live.is_empty(),
                "opening {channel_type:?} took {took:?} and was refused ({error}) with no \
                 session left: the session passed its deadline during the open, which \
                 nothing in a channel's handshake refreshes. The rig's deadline has to \
                 exceed a whole open, and in a debug build an open is dominated by \
                 generating the link reply's RSA key."
            );
            panic!(
                "opening {channel_type:?} took {took:?} and was refused ({error}) \
                 while sessions {live:?} were live"
            );
        }
        client
    }

    /// A client on the plain listener whose socket's receive buffer is
    /// asked to be `recv_buffer` bytes, with an authenticated channel whose
    /// link advertised `channel_caps`. A small buffer makes a client that
    /// stops reading stall the server's writes quickly.
    pub async fn open_with_recv_buffer(
        &self,
        connection_id: u32,
        channel_type: ChannelType,
        channel_caps: u32,
        recv_buffer: u32,
    ) -> TestClient {
        let opened = Instant::now();
        let socket = TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(recv_buffer).unwrap();
        let tcp = tokio::time::timeout(WAIT, socket.connect(self.addr()))
            .await
            .unwrap()
            .unwrap();
        let mut client = TestClient {
            stream: SpiceStream::Plain(tcp),
            buf: ReceiveBuffer::new(),
            last_key: None,
            received: 0,
        };
        let reply = client
            .link_with_caps(connection_id, channel_type, channel_caps)
            .await;
        assert_eq!(reply.error, SpiceError::Ok, "linking {channel_type:?}");
        self.authenticate(client, channel_type, opened).await
    }

    /// A main channel, and the session it began.
    pub async fn open_main(&self) -> (TestClient, u32) {
        let client = self.open(0, ChannelType::Main).await;
        (client, self.session_id())
    }

    /// A main channel, and the session it began, with any number of
    /// sessions live: the new session is the one the registry did not
    /// hold before. [`Self::open_main`] reads the only session, so it
    /// panics once a second client is being served.
    pub async fn open_new_main(&self) -> (TestClient, u32) {
        self.open_new_main_from(loopback(1)).await
    }

    /// [`Self::open_new_main`] from `source`, so that a test can tell
    /// its clients apart by address as the server's logs and its
    /// farewell do.
    pub async fn open_new_main_from(&self, source: IpAddr) -> (TestClient, u32) {
        let before: Vec<u32> = self.handle.sessions().iter().map(|s| s.id()).collect();
        let mut client = TestClient::connect_from(self.addr(), source).await;
        let reply = client.link(0, ChannelType::Main).await;
        assert_eq!(reply.error, SpiceError::Ok, "linking the main channel");
        client.auth(ticket()).await.unwrap();
        let session = self
            .handle
            .sessions()
            .into_iter()
            .map(|s| s.id())
            .find(|id| !before.contains(id))
            .expect("the main channel began no session");
        (client, session)
    }

    /// The live session whose id is `id`. A test with more than one
    /// client reads this where a test with one reads
    /// [`ServerHandle::session`], which panics rather than pick.
    pub fn live_session(&self, id: u32) -> Arc<Session> {
        self.handle
            .sessions()
            .into_iter()
            .find(|session| session.id() == id)
            .unwrap_or_else(|| panic!("session {id} is not live"))
    }

    /// The ids of the live sessions, in the order they began.
    pub fn live_ids(&self) -> Vec<u32> {
        self.handle
            .sessions()
            .iter()
            .map(|session| session.id())
            .collect()
    }
}

/// A TCP connection to `addr` from `source`.
pub async fn tcp_from(addr: SocketAddr, source: IpAddr) -> TcpStream {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind(SocketAddr::new(source, 0)).unwrap();
    tokio::time::timeout(WAIT, socket.connect(addr))
        .await
        .unwrap()
        .unwrap()
}

/// The loopback address 127.0.0.`n`.
pub fn loopback(n: u8) -> IpAddr {
    IpAddr::from([127, 0, 0, n])
}

/// Whether the server has closed `stream` within `wait`: a read returns
/// end of file or an error, rather than data or nothing.
pub async fn closed_within<S>(stream: &mut S, wait: Duration) -> bool
where
    S: tokio::io::AsyncRead + Unpin,
{
    let mut chunk = [0u8; 1024];
    tokio::time::timeout(wait, async {
        loop {
            match AsyncReadExt::read(stream, &mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    })
    .await
    .is_ok()
}

/// Wait until `check` holds, polling.
pub async fn wait_until(what: &str, mut check: impl FnMut() -> bool) {
    tokio::time::timeout(WAIT, async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

fn pem_file(contents: &str) -> NamedTempFile {
    let mut file = NamedTempFile::new().unwrap();
    file.write_all(contents.as_bytes()).unwrap();
    file
}

/// A SPICE client for one channel.
pub struct TestClient {
    stream: SpiceStream,
    buf: ReceiveBuffer,
    /// The public key from the last successful link reply.
    last_key: Option<Vec<u8>>,
    /// How many messages have been read from the server on this
    /// channel, `SET_ACK` included: what a test acknowledging as ryll
    /// does counts its windows against. Kept here because every helper
    /// that reads a message reads it through this client, so a test
    /// cannot lose count of the ones it read outside its own loop.
    received: u32,
}

impl TestClient {
    /// Connect over plain TCP.
    pub async fn connect(addr: SocketAddr) -> Self {
        let tcp = tokio::time::timeout(WAIT, TcpStream::connect(addr))
            .await
            .unwrap()
            .unwrap();
        Self {
            stream: SpiceStream::Plain(tcp),
            buf: ReceiveBuffer::new(),
            last_key: None,
            received: 0,
        }
    }

    /// Connect over plain TCP from `source`, a loopback address other
    /// than 127.0.0.1 (all of 127.0.0.0/8 is loopback), so that tests can
    /// stand in for several peers.
    pub async fn connect_from(addr: SocketAddr, source: IpAddr) -> Self {
        Self {
            stream: SpiceStream::Plain(tcp_from(addr, source).await),
            buf: ReceiveBuffer::new(),
            last_key: None,
            received: 0,
        }
    }

    /// Connect over TLS, trusting only `certificate`.
    pub async fn connect_tls(addr: SocketAddr, certificate: &CertificateDer<'static>) -> Self {
        let mut roots = RootCertStore::empty();
        roots.add(certificate.clone()).unwrap();
        let config = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(config));
        let tcp = tokio::time::timeout(WAIT, TcpStream::connect(addr))
            .await
            .unwrap()
            .unwrap();
        let name = ServerName::try_from("localhost").unwrap();
        let tls = tokio::time::timeout(WAIT, connector.connect(name, tcp))
            .await
            .unwrap()
            .unwrap();
        Self {
            stream: SpiceStream::Tls(tls),
            buf: ReceiveBuffer::new(),
            last_key: None,
            received: 0,
        }
    }

    /// Send a link message with ryll's default capabilities and return
    /// the server's reply.
    pub async fn link(&mut self, connection_id: u32, channel_type: ChannelType) -> SpiceLinkReply {
        self.link_with_caps(
            connection_id,
            channel_type,
            default_channel_caps(channel_type),
        )
        .await
    }

    /// Send a link message with ryll's default common capabilities and
    /// `channel_caps` as the channel's, and return the server's reply.
    pub async fn link_with_caps(
        &mut self,
        connection_id: u32,
        channel_type: ChannelType,
        channel_caps: u32,
    ) -> SpiceLinkReply {
        let common = [capabilities::DEFAULT_COMMON];
        let channel = [channel_caps];
        let reply = perform_link_with_caps(
            &mut self.stream,
            connection_id,
            channel_type,
            0,
            &common,
            &channel,
        );
        let reply = tokio::time::timeout(WAIT, reply).await.unwrap().unwrap();
        if reply.error == SpiceError::Ok {
            // What ryll's client checks before it authenticates.
            reply.check_client_requirements().unwrap();
            self.last_key = Some(reply.pub_key.clone());
        }
        reply
    }

    /// Send `link` as it is, which ryll's drivers would refuse to send,
    /// and return the server's reply.
    pub async fn link_raw(&mut self, link: &SpiceLinkMess) -> SpiceLinkReply {
        tokio::time::timeout(WAIT, async {
            self.stream.write_all(&link.serialize()).await.unwrap();
            self.stream.flush().await.unwrap();
            let mut header = [0u8; 16];
            self.stream.read_exact(&mut header).await.unwrap();
            let size = u32::from_le_bytes(header[12..16].try_into().unwrap()) as usize;
            let mut reply = header.to_vec();
            reply.resize(16 + size, 0);
            self.stream.read_exact(&mut reply[16..]).await.unwrap();
            SpiceLinkReply::parse(&reply).unwrap()
        })
        .await
        .unwrap()
    }

    /// Authenticate with `password`, after a successful link. The error
    /// names the server's verdict when it is not `Ok`.
    pub async fn auth(&mut self, password: &str) -> anyhow::Result<()> {
        tokio::time::timeout(WAIT, async {
            let key = self.last_key.take().expect("auth before a successful link");
            perform_auth(&mut self.stream, &key, Some(password)).await
        })
        .await
        .unwrap()
    }

    /// The connection, for tests that need to read or write it raw.
    pub fn stream_mut(&mut self) -> &mut SpiceStream {
        &mut self.stream
    }

    /// Send one message.
    pub async fn send(&mut self, opcode: u16, body: &[u8]) {
        let message = make_message(opcode, body);
        tokio::time::timeout(WAIT, async {
            self.stream.write_all(&message).await.unwrap();
            self.stream.flush().await.unwrap();
        })
        .await
        .unwrap();
    }

    /// Read one message.
    pub async fn recv(&mut self) -> ReceivedMessage {
        self.recv_within(WAIT).await.expect("no message arrived")
    }

    /// Read one message, or `None` if none arrives within `wait`. A
    /// message that is still arriving when `wait` runs out is kept for
    /// the next read.
    pub async fn recv_within(&mut self, wait: Duration) -> Option<ReceivedMessage> {
        let message = tokio::time::timeout(wait, async {
            loop {
                if let Some(message) = self.buf.take_message(MAX_BODY).unwrap() {
                    return message;
                }
                let mut chunk = [0u8; 16 * 1024];
                let read = AsyncReadExt::read(&mut self.stream, &mut chunk)
                    .await
                    .unwrap();
                assert!(read > 0, "the server closed the channel");
                self.buf.extend_from_slice(&chunk[..read]);
            }
        })
        .await
        .ok();
        if message.is_some() {
            self.received += 1;
        }
        message
    }

    /// How many messages have been read from the server on this
    /// channel.
    pub fn received(&self) -> u32 {
        self.received
    }

    /// Wait for the server to close the connection, discarding anything
    /// it sends first.
    pub async fn expect_closed(&mut self) {
        tokio::time::timeout(WAIT, async {
            let mut chunk = [0u8; 16 * 1024];
            loop {
                match AsyncReadExt::read(&mut self.stream, &mut chunk).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        })
        .await
        .expect("the server did not close the connection");
    }
}

/// Read a main channel's opening `INIT` and `PING`, and return the ping
/// so that a test can answer it.
pub async fn opening_ping(main: &mut TestClient) -> Ping {
    let init = main.recv().await;
    assert_eq!(init.header.message_type, main_server::INIT);
    let message = main.recv().await;
    assert_eq!(message.header.message_type, main_server::PING);
    Ping::decode(message.payload()).unwrap()
}

/// Answer `ping`, which is a message on one of the session's channels
/// and so records that the client was heard from.
pub async fn pong(main: &mut TestClient, ping: &Ping) {
    let pong = Pong {
        id: ping.id,
        timestamp: ping.timestamp,
    };
    main.send(main_client::PONG, &display::body(&pong)).await;
}

/// What the server logs, for tests that read it.
#[derive(Clone, Default)]
pub struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    /// Capture what this thread logs at `level` and above, until the
    /// guard is dropped. The server's tasks run on the thread of a
    /// `current_thread` test, so this sees what they log.
    pub fn start(level: tracing::Level) -> (Self, tracing::subscriber::DefaultGuard) {
        let logs = Self::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_max_level(level)
            .with_ansi(false)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        (logs, guard)
    }

    /// Everything logged so far.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }

    /// What has been logged since the last take, so that a test making
    /// several requests can tell which line each one produced.
    pub fn take(&self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut *self.0.lock().unwrap())).into_owned()
    }
}

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Captured {
    type Writer = Captured;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}
