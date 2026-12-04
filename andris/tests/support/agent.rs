//! A main channel that speaks the guest agent protocol as a compliant
//! client: flow control by token, agent messages reassembled from
//! chunks, and the monitors-config exchange a client resizes with.
//!
//! Here rather than in one test binary because more than one of them
//! needs a client that can resize, and two idioms for the same exchange
//! would drift apart.

use std::collections::VecDeque;
use std::time::Duration;

use andris::platform::DisplayGeometry;
use andris::server::agent::MAX_CHUNK;
use shakenfist_spice_protocol::constants::vd_agent::{
    VD_AGENT_ANNOUNCE_CAPABILITIES, VD_AGENT_CAP_CLIPBOARD_BY_DEMAND,
    VD_AGENT_CAP_CLIPBOARD_SELECTION, VD_AGENT_CAP_MONITORS_CONFIG, VD_AGENT_CAP_MOUSE_STATE,
    VD_AGENT_CAP_REPLY, VD_AGENT_CONFIG_MONITORS_FLAG_PHYSICAL_SIZE, VD_AGENT_ERROR,
    VD_AGENT_MONITORS_CONFIG, VD_AGENT_REPLY, VD_AGENT_SUCCESS,
};
use shakenfist_spice_protocol::messages::agent_stream::{
    AgentMessage, AgentReassembler, AgentStreamItem,
};
use shakenfist_spice_protocol::messages::vd_agent::{
    AnnounceCapabilities, MonConfig, MonitorMm, MonitorsConfig, VdAgentMessageHeader, VdAgentReply,
};
use shakenfist_spice_protocol::messages::{AgentTokens, MainInit, ReceivedMessage, WireType};
use shakenfist_spice_protocol::{main_client, main_server};

use super::display::body;
use super::{TestClient, TestServer, WAIT};

/// How long to watch for a message that should not come.
pub const QUIET: Duration = Duration::from_millis(300);

/// An agent message as one byte stream: header, then `payload`.
pub fn agent_stream(message_type: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = body(&VdAgentMessageHeader::new(
        message_type,
        payload.len() as u32,
    ));
    out.extend_from_slice(payload);
    out
}

/// The capabilities ryll announces, the one list the clients here are
/// built from so that none of them can drift from it.
pub const RYLL_CAPS: [u32; 5] = [
    VD_AGENT_CAP_MOUSE_STATE,
    VD_AGENT_CAP_MONITORS_CONFIG,
    VD_AGENT_CAP_REPLY,
    VD_AGENT_CAP_CLIPBOARD_BY_DEMAND,
    VD_AGENT_CAP_CLIPBOARD_SELECTION,
];

/// An announcement asking for `request` and setting each of `caps`.
pub fn announce(request: u32, caps: &[u32]) -> AnnounceCapabilities {
    let mut announcement = AnnounceCapabilities {
        request,
        caps: Vec::new(),
    };
    for cap in caps {
        announcement.set_capability(*cap);
    }
    announcement
}

/// The capabilities ryll announces: asking for the agent's, with
/// `MOUSE_STATE`, `MONITORS_CONFIG`, `REPLY`, `CLIPBOARD_BY_DEMAND` and
/// `CLIPBOARD_SELECTION`.
pub fn ryll_caps(request: u32) -> AnnounceCapabilities {
    announce(request, &RYLL_CAPS)
}

pub fn monitors_config(width: u32, height: u32) -> MonitorsConfig {
    // With the physical-size table, as spice-gtk always sends it.
    MonitorsConfig {
        flags: VD_AGENT_CONFIG_MONITORS_FLAG_PHYSICAL_SIZE,
        monitors: vec![MonConfig {
            height,
            width,
            depth: 32,
            x: 0,
            y: 0,
        }],
        physical_sizes: vec![MonitorMm {
            height: 200,
            width: 300,
        }],
    }
}

/// What one server message was, to an [`AgentClient`].
#[derive(Debug, PartialEq, Eq)]
pub enum Got {
    /// An `AGENT_DATA` of this many bytes.
    Chunk(usize),
    /// An `AGENT_TOKEN` handing back this many.
    Tokens(u32),
    /// Anything else.
    Other(u16),
}

/// A main channel that speaks the agent protocol as a compliant client.
pub struct AgentClient {
    pub client: TestClient,
    reassembler: AgentReassembler,
    /// Agent messages complete and not yet taken.
    messages: VecDeque<AgentMessage>,
    /// Chunks this client may still send.
    tokens: u32,
    /// Each `AGENT_TOKEN` count received.
    pub returned: Vec<u32>,
    /// Main-channel messages that were not agent traffic, kept as they
    /// arrived and not yet taken.
    others: VecDeque<ReceivedMessage>,
}

impl AgentClient {
    /// Open a main channel and read `INIT` and the first `PING`, without
    /// sending `AGENT_START`. Andris's agent is connected from the start,
    /// so this client may send agent data already.
    pub async fn unstarted(server: &TestServer) -> Self {
        let (client, _) = server.open_main().await;
        Self::opened(client).await
    }

    /// Open a main channel, read `INIT` and the first `PING`, and send
    /// `AGENT_START` granting `credit`.
    pub async fn start(server: &TestServer, credit: u32) -> Self {
        let mut agent = Self::unstarted(server).await;
        agent.grant_start(credit).await;
        agent
    }

    /// [`Self::start`] on a main channel of its own, with any number of
    /// sessions live, and the session it began: what
    /// [`TestServer::open_new_main`] opens. [`Self::start`] reads the
    /// only session, so it panics once a second client is being served.
    pub async fn start_new(server: &TestServer, credit: u32) -> (Self, u32) {
        let (client, session) = server.open_new_main().await;
        let mut agent = Self::opened(client).await;
        agent.grant_start(credit).await;
        (agent, session)
    }

    /// Read `INIT` and the first `PING` on an already-linked main
    /// channel.
    async fn opened(mut client: TestClient) -> Self {
        let init = client.recv().await;
        assert_eq!(init.header.message_type, main_server::INIT);
        let init = MainInit::decode(init.payload()).unwrap();
        assert_eq!(init.agent_connected, 1);
        assert_eq!(client.recv().await.header.message_type, main_server::PING);
        Self {
            client,
            reassembler: AgentReassembler::default(),
            messages: VecDeque::new(),
            tokens: init.agent_tokens,
            returned: Vec::new(),
            others: VecDeque::new(),
        }
    }

    /// Send `AGENT_START`, granting `credit` chunks.
    pub async fn grant_start(&mut self, credit: u32) {
        self.client
            .send(
                main_client::AGENT_START,
                &body(&AgentTokens { num_tokens: credit }),
            )
            .await;
    }

    /// [`Self::start`] with ryll's unlimited credit, then read andris's
    /// announcement and announce `caps`, asking for nothing back.
    pub async fn ready_with(server: &TestServer, caps: &AnnounceCapabilities) -> Self {
        let mut agent = Self::start(server, u32::MAX).await;
        agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
        agent
            .send_agent(VD_AGENT_ANNOUNCE_CAPABILITIES, &body(caps))
            .await;
        agent
    }

    /// [`Self::ready_with`] announcing ryll's capabilities.
    pub async fn ready(server: &TestServer) -> Self {
        Self::ready_with(server, &ryll_caps(0)).await
    }

    /// Read and account for one server message, or `None` if none comes
    /// within `wait`.
    pub async fn next(&mut self, wait: Duration) -> Option<Got> {
        let message = self.client.recv_within(wait).await?;
        Some(match message.header.message_type {
            main_server::AGENT_DATA => {
                let chunk = message.payload();
                assert!(chunk.len() <= MAX_CHUNK, "a {}-byte chunk", chunk.len());
                for item in self.reassembler.push(chunk) {
                    let AgentStreamItem::Message(complete) = item else {
                        panic!("andris sent a bad agent stream: {item:?}");
                    };
                    self.messages.push_back(complete);
                }
                Got::Chunk(chunk.len())
            }
            main_server::AGENT_TOKEN => {
                let tokens = AgentTokens::decode(message.payload()).unwrap().num_tokens;
                self.tokens = self.tokens.checked_add(tokens).unwrap();
                self.returned.push(tokens);
                Got::Tokens(tokens)
            }
            other => {
                self.others.push_back(message);
                Got::Other(other)
            }
        })
    }

    /// The next agent message, which must be of `message_type`; returns
    /// its body.
    pub async fn expect(&mut self, message_type: u32) -> Vec<u8> {
        let message = tokio::time::timeout(WAIT, async {
            loop {
                if let Some(message) = self.messages.pop_front() {
                    return message;
                }
                self.next(WAIT).await.expect("no agent message arrived");
            }
        })
        .await
        .expect("no agent message arrived");
        assert_eq!(
            message.header.message_type, message_type,
            "{:?}",
            message.header
        );
        message.payload
    }

    /// The next agent message of `message_type`, skipping any that
    /// arrive before it. For a case where andris may legitimately send
    /// another message first and the order is not fixed; [`expect`]
    /// is the one to use wherever it is.
    ///
    /// The messages skipped are dropped, so a later assertion cannot
    /// have them; their types are collected and named in the panic, so
    /// that a test which times out here says what andris sent instead of
    /// only that nothing came.
    ///
    /// [`expect`]: AgentClient::expect
    pub async fn expect_eventually(&mut self, message_type: u32) -> Vec<u8> {
        let mut skipped: Vec<u32> = Vec::new();
        // Two statements, so that the future holding `skipped` mutably
        // is dropped before the panic reads it.
        let found = tokio::time::timeout(WAIT, async {
            loop {
                while let Some(message) = self.messages.pop_front() {
                    if message.header.message_type == message_type {
                        return message;
                    }
                    skipped.push(message.header.message_type);
                }
                self.next(WAIT).await.expect("no agent message arrived");
            }
        })
        .await;
        let message = found.unwrap_or_else(|_| {
            panic!("no agent message of type {message_type} arrived; skipped {skipped:?}")
        });
        message.payload
    }

    /// Assert that no agent data arrives for [`QUIET`].
    pub async fn expect_quiet(&mut self) {
        self.expect_quiet_for(QUIET).await;
    }

    /// Assert that no agent data arrives for `wait`, reading and keeping
    /// whatever else does so that a caller can take it.
    pub async fn expect_quiet_for(&mut self, wait: Duration) {
        while let Some(got) = self.next(wait).await {
            assert!(!matches!(got, Got::Chunk(_)), "andris sent agent data");
        }
    }

    /// The main-channel messages read so far that were not agent
    /// traffic, in arrival order, and no longer held. Taking rather than
    /// peeking lets a test tell what arrived since it last looked.
    pub fn take_others(&mut self) -> Vec<ReceivedMessage> {
        std::mem::take(&mut self.others).into()
    }

    /// Send one `AGENT_DATA`, waiting for a token first if need be.
    pub async fn send_chunk(&mut self, chunk: &[u8]) {
        while self.tokens == 0 {
            self.next(WAIT).await.expect("andris handed back no tokens");
        }
        self.tokens -= 1;
        self.client.send(main_client::AGENT_DATA, chunk).await;
    }

    /// Send agent message `message_type` in chunks of at most `MAX_CHUNK`
    /// bytes, one per token, as a compliant client does.
    pub async fn send_agent(&mut self, message_type: u32, payload: &[u8]) {
        for chunk in agent_stream(message_type, payload).chunks(MAX_CHUNK) {
            self.send_chunk(chunk).await;
        }
    }

    /// Hand andris `tokens` more.
    pub async fn grant(&mut self, tokens: u32) {
        self.client
            .send(
                main_client::AGENT_TOKEN,
                &body(&AgentTokens { num_tokens: tokens }),
            )
            .await;
    }

    /// Send a monitors config for `width` x `height`, and return whether
    /// andris replied with success.
    pub async fn resize(&mut self, width: u32, height: u32) -> bool {
        self.send_agent(
            VD_AGENT_MONITORS_CONFIG,
            &body(&monitors_config(width, height)),
        )
        .await;
        let reply = VdAgentReply::decode(&self.expect(VD_AGENT_REPLY).await).unwrap();
        assert_eq!(reply.reply_type, VD_AGENT_MONITORS_CONFIG);
        match reply.error {
            VD_AGENT_SUCCESS => true,
            VD_AGENT_ERROR => false,
            other => panic!("a REPLY with error {other}"),
        }
    }

    /// Wait until andris has handled everything sent so far: a resize to
    /// the current size is answered after it.
    pub async fn sync(&mut self, server: &TestServer) {
        let size = server.platform.size().unwrap();
        let refusing = !self.resize(size.width, size.height).await;
        assert!(!refusing, "an unchanged size is a success");
    }
}
