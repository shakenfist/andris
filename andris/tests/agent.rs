//! The guest agent andris plays on the main channel: its flow control,
//! capabilities, resizing and clipboard, against an in-process andris on
//! the synthetic platform.

// Test helpers, where a failed unwrap is a failed test. clippy's
// allow-unwrap-in-tests covers only #[test] functions themselves.
#![allow(clippy::unwrap_used)]

mod support;

use andris::platform::{ClipboardReceiver, DisplayGeometry, MAX_CLIPBOARD_TEXT, Size};
use andris::server::agent::{MAX_AGENT_MESSAGE, MAX_CHUNK, RESIZE_BURST};
use shakenfist_spice_protocol::constants::vd_agent::{
    VD_AGENT_ANNOUNCE_CAPABILITIES, VD_AGENT_CAP_CLIPBOARD_BY_DEMAND,
    VD_AGENT_CAP_CLIPBOARD_GRAB_SERIAL, VD_AGENT_CAP_CLIPBOARD_SELECTION,
    VD_AGENT_CAP_GUEST_LINEEND_LF, VD_AGENT_CAP_MONITORS_CONFIG, VD_AGENT_CAP_MOUSE_STATE,
    VD_AGENT_CAP_REPLY, VD_AGENT_CLIPBOARD, VD_AGENT_CLIPBOARD_GRAB, VD_AGENT_CLIPBOARD_IMAGE_PNG,
    VD_AGENT_CLIPBOARD_NONE, VD_AGENT_CLIPBOARD_RELEASE, VD_AGENT_CLIPBOARD_REQUEST,
    VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD, VD_AGENT_CLIPBOARD_SELECTION_PRIMARY,
    VD_AGENT_CLIPBOARD_UTF8_TEXT, VD_AGENT_ERROR, VD_AGENT_MONITORS_CONFIG, VD_AGENT_REPLY,
    VD_AGENT_SUCCESS,
};
use shakenfist_spice_protocol::main_client;
use shakenfist_spice_protocol::messages::vd_agent::{
    AnnounceCapabilities, Clipboard, ClipboardGrab, ClipboardRelease, ClipboardRequest,
    ClipboardWireType, MonitorsConfig, VdAgentMessageHeader, VdAgentReply,
};
use shakenfist_spice_protocol::messages::{AgentTokens, WireType, make_message};

use support::agent::{
    AgentClient, Got, RYLL_CAPS, agent_stream, announce, monitors_config, ryll_caps,
};
use support::{Captured, TestServer, WAIT, wait_until};

fn body<T: WireType>(message: &T) -> Vec<u8> {
    let mut out = Vec::new();
    message.write(&mut out);
    out
}

/// A clipboard message body, with the selection header ryll's caps ask
/// for.
fn clip<T: ClipboardWireType>(message: &T) -> Vec<u8> {
    let mut out = Vec::new();
    message.write_with(&mut out, true);
    out
}

/// [`ryll_caps`] without `CLIPBOARD_SELECTION`: the capabilities of a
/// client whose clipboard messages carry no selection byte, which is the
/// other of the two layouts andris must read and write. Filtered from
/// the same list, so a capability added there is announced here too.
fn caps_without_selection(request: u32) -> AnnounceCapabilities {
    let without: Vec<u32> = RYLL_CAPS
        .into_iter()
        .filter(|cap| *cap != VD_AGENT_CAP_CLIPBOARD_SELECTION)
        .collect();
    announce(request, &without)
}

/// [`ryll_caps`] without `CLIPBOARD_BY_DEMAND`: a client that does not
/// take clipboard grabs, and so is never offered the desktop's text.
/// Filtered from the same list, so a capability added there is
/// announced here too.
fn caps_without_by_demand(request: u32) -> AnnounceCapabilities {
    let without: Vec<u32> = RYLL_CAPS
        .into_iter()
        .filter(|cap| *cap != VD_AGENT_CAP_CLIPBOARD_BY_DEMAND)
        .collect();
    announce(request, &without)
}

/// A receiver of the desktop's clipboard as the platform publishes it,
/// which is how a test sees whether andris has read it at all rather
/// than only whether a client was offered the text.
fn desktop_clipboard(server: &TestServer) -> ClipboardReceiver {
    server
        .platform
        .platform()
        .clipboard
        .expect("the synthetic platform shares a clipboard")
        .changes()
}

/// A clipboard message body in the no-selection layout.
fn clip_bare<T: ClipboardWireType>(message: &T) -> Vec<u8> {
    let mut out = Vec::new();
    message.write_with(&mut out, false);
    out
}

fn text_of(len: usize) -> String {
    (0..len)
        .map(|i| char::from(b'a' + (i % 26) as u8))
        .collect()
}

#[tokio::test]
async fn agent_start_brings_an_announce_that_asks_for_the_clients() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::start(&server, u32::MAX).await;
    let caps =
        AnnounceCapabilities::decode(&agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await).unwrap();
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
    // ryll's ClipboardGrab has no serial, so andris must never ask for one.
    assert!(!caps.has_capability(VD_AGENT_CAP_CLIPBOARD_GRAB_SERIAL));
    assert!(!caps.has_capability(VD_AGENT_CAP_MOUSE_STATE));
}

/// With no clipboard, the clipboard capabilities are withheld, so a
/// client's "share clipboard" has nothing to act on rather than appearing
/// to work while the text goes nowhere. The rest of the agent, which is
/// resizing, still works.
#[tokio::test]
async fn no_clipboard_withholds_the_clipboard_capabilities() {
    let server = TestServer::start_without_clipboard().await;
    let mut agent = AgentClient::start(&server, u32::MAX).await;
    let caps =
        AnnounceCapabilities::decode(&agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await).unwrap();
    assert_eq!(caps.request, 1, "the client is still asked for its own");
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

    // A client that announces anyway is answered, still without them, and
    // nothing is offered to it.
    agent
        .send_agent(VD_AGENT_ANNOUNCE_CAPABILITIES, &body(&ryll_caps(1)))
        .await;
    let answer =
        AnnounceCapabilities::decode(&agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await).unwrap();
    assert!(!answer.has_capability(VD_AGENT_CAP_CLIPBOARD_BY_DEMAND));
    agent.expect_quiet().await;

    // Resizing is unaffected.
    assert!(agent.resize(320, 200).await);
    assert_eq!(server.platform.size().unwrap().width, 320);
}

/// A clipboard message from a client that was told there is no clipboard
/// is ignored, rather than closing the connection or reaching the desktop.
#[tokio::test]
async fn no_clipboard_ignores_a_clipboard_message() {
    let server = TestServer::start_without_clipboard().await;
    let mut agent = AgentClient::start(&server, u32::MAX).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
    agent
        .send_agent(VD_AGENT_ANNOUNCE_CAPABILITIES, &body(&ryll_caps(0)))
        .await;

    let grab = ClipboardGrab {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        types: vec![VD_AGENT_CLIPBOARD_UTF8_TEXT],
    };
    agent
        .send_agent(VD_AGENT_CLIPBOARD_GRAB, &clip(&grab))
        .await;
    agent.expect_quiet().await;

    // The connection still works afterwards.
    assert!(agent.resize(400, 200).await);
}

#[tokio::test]
async fn a_client_announce_is_answered_only_when_it_asks() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::start(&server, u32::MAX).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;

    agent
        .send_agent(VD_AGENT_ANNOUNCE_CAPABILITIES, &body(&ryll_caps(1)))
        .await;
    let answer =
        AnnounceCapabilities::decode(&agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await).unwrap();
    assert_eq!(answer.request, 0, "an answer asks for nothing back");
    assert!(answer.has_capability(VD_AGENT_CAP_CLIPBOARD_BY_DEMAND));

    agent
        .send_agent(VD_AGENT_ANNOUNCE_CAPABILITIES, &body(&ryll_caps(0)))
        .await;
    agent.expect_quiet().await;
}

/// A second `AGENT_START` neither resets the client's credit nor brings a
/// second announcement.
#[tokio::test]
async fn a_second_agent_start_is_ignored() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::start(&server, 1).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
    agent
        .client
        .send(
            main_client::AGENT_START,
            &body(&AgentTokens {
                num_tokens: u32::MAX,
            }),
        )
        .await;
    // Credit reset to u32::MAX would let a second announcement out now;
    // one queued behind the spent credit would follow this token.
    agent.expect_quiet().await;
    agent.grant(1).await;
    agent.expect_quiet().await;
}

#[tokio::test]
async fn andris_sends_one_chunk_per_client_token() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::start(&server, 0).await;
    agent.expect_quiet().await;

    // The announcement waited for a token.
    agent.grant(1).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
    agent
        .send_agent(VD_AGENT_ANNOUNCE_CAPABILITIES, &body(&ryll_caps(0)))
        .await;

    // A text that takes three chunks: 20 + 8 + 5000 bytes.
    let text = text_of(5000);
    server.platform.copy_text(Some(&text));
    agent.expect_quiet().await;
    agent.grant(1).await;
    let grab =
        ClipboardGrab::decode_with(&agent.expect(VD_AGENT_CLIPBOARD_GRAB).await, true).unwrap();
    assert!(grab.offers(VD_AGENT_CLIPBOARD_UTF8_TEXT));
    let request = ClipboardRequest {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
    };
    agent
        .send_agent(VD_AGENT_CLIPBOARD_REQUEST, &clip(&request))
        .await;
    agent.expect_quiet().await;

    let mut sizes = Vec::new();
    for _ in 0..3 {
        agent.grant(1).await;
        let size = loop {
            if let Got::Chunk(size) = agent.next(WAIT).await.expect("no chunk arrived") {
                break size;
            }
        };
        sizes.push(size);
        agent.expect_quiet().await;
    }
    assert_eq!(sizes, vec![MAX_CHUNK, MAX_CHUNK, 5028 - 2 * MAX_CHUNK]);
    let data = Clipboard::decode_with(&agent.expect(VD_AGENT_CLIPBOARD).await, true).unwrap();
    assert_eq!(data.clipboard_type, VD_AGENT_CLIPBOARD_UTF8_TEXT);
    assert_eq!(data.data, text.as_bytes());
}

/// A message the client splits over many chunks is reassembled, and the
/// window comes back in batches, so a client that waits for tokens never
/// stalls.
#[tokio::test]
async fn a_split_message_is_reassembled_and_tokens_come_back_in_batches() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::ready(&server).await;

    // 30 chunks: three times the window.
    let text = text_of(30 * MAX_CHUNK - 100);
    let data = Clipboard {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
        data: text.as_bytes().to_vec(),
    };
    agent.send_agent(VD_AGENT_CLIPBOARD, &clip(&data)).await;
    let platform = server.platform.clone();
    wait_until("the text reaches the desktop", || {
        platform.clipboard_set().unwrap().as_deref() == Some(text.as_str())
    })
    .await;
    // Read the last batch back.
    agent.sync(&server).await;
    assert!(
        agent.returned.iter().all(|&tokens| tokens >= 5),
        "{:?}",
        agent.returned
    );
    // 32 chunks went: the announce, the text's 30 and the sync's. Up to
    // a window's worth may still be owed or on its way back.
    let returned: u32 = agent.returned.iter().sum();
    assert!(returned >= 22, "{:?}", agent.returned);
}

#[tokio::test]
async fn agent_data_past_the_window_closes_the_channel() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::start(&server, u32::MAX).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;

    // Forty one-byte chunks in one write, ignoring the window of ten:
    // andris returns nothing until it has handled what it has read.
    let stream = agent_stream(VD_AGENT_ANNOUNCE_CAPABILITIES, &body(&ryll_caps(0)));
    let mut burst = Vec::new();
    for byte in stream.iter().cycle().take(40) {
        burst.extend(make_message(main_client::AGENT_DATA, &[*byte]));
    }
    let stream = agent.client.stream_mut();
    stream.write_all(&burst).await.unwrap();
    stream.flush().await.unwrap();
    agent.client.expect_closed().await;
    server.wait_for_no_session().await;
}

#[tokio::test]
async fn a_chunk_over_2048_bytes_closes_the_channel() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::start(&server, u32::MAX).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
    let mut chunk = agent_stream(VD_AGENT_CLIPBOARD, &[0; MAX_CHUNK]);
    chunk.truncate(MAX_CHUNK + 1);
    agent.send_chunk(&chunk).await;
    agent.client.expect_closed().await;
    server.wait_for_no_session().await;
}

#[tokio::test]
async fn a_header_with_another_protocol_closes_the_channel() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::start(&server, u32::MAX).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
    let header = VdAgentMessageHeader {
        protocol: 2,
        ..VdAgentMessageHeader::new(VD_AGENT_MONITORS_CONFIG, 0)
    };
    agent.send_chunk(&body(&header)).await;
    agent.client.expect_closed().await;
}

#[tokio::test]
async fn a_message_over_the_limit_closes_the_channel() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::start(&server, u32::MAX).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
    // Only the header: the limit is checked before any body arrives.
    let header = VdAgentMessageHeader::new(VD_AGENT_MONITORS_CONFIG, MAX_AGENT_MESSAGE as u32 + 1);
    agent.send_chunk(&body(&header)).await;
    agent.client.expect_closed().await;
}

/// Clipboard text over the limit is the one oversized message that does
/// not close the channel: it is skipped, and the stream carries on after
/// it.
#[tokio::test]
async fn clipboard_data_over_the_limit_is_dropped_and_the_channel_stays_open() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::ready(&server).await;
    agent
        .send_agent(VD_AGENT_CLIPBOARD, &vec![b'a'; MAX_AGENT_MESSAGE + 1])
        .await;
    agent.sync(&server).await;
    assert_eq!(server.platform.clipboard_sets().unwrap(), 0);
}

/// Replacing invalid UTF-8 can make a text up to three times longer, so
/// the length is checked before the conversion as well as after. It used
/// to be checked only after, which meant an all-invalid 16 MiB body
/// allocated about 48 MiB before being dropped for being too long.
/// The server's tasks run on this test's one thread, so a subscriber set
/// for the thread sees which of the two checks dropped each body.
#[tokio::test(flavor = "current_thread")]
async fn invalid_clipboard_text_is_dropped_by_whichever_check_catches_it() {
    let (logs, _guard) = Captured::start(tracing::Level::WARN);

    let server = TestServer::start().await;
    let mut agent = AgentClient::ready(&server).await;
    let invalid = |len: usize| Clipboard {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
        data: vec![0xff; len],
    };

    // Over the limit as it arrived, so it is never converted.
    agent
        .send_agent(VD_AGENT_CLIPBOARD, &clip(&invalid(MAX_CLIPBOARD_TEXT + 1)))
        .await;
    agent.sync(&server).await;
    assert_eq!(server.platform.clipboard_sets().unwrap(), 0);
    let text = logs.take();
    assert!(
        text.contains("it is over the"),
        "dropped before converting: {text}"
    );
    assert!(
        !text.contains("replacing its invalid UTF-8"),
        "it was converted first: {text}"
    );

    // Under the limit, but a three-byte U+FFFD for each byte takes it over.
    agent
        .send_agent(VD_AGENT_CLIPBOARD, &clip(&invalid(MAX_CLIPBOARD_TEXT / 2)))
        .await;
    agent.sync(&server).await;
    assert_eq!(server.platform.clipboard_sets().unwrap(), 0);
    let text = logs.take();
    assert!(
        text.contains("replacing its invalid UTF-8"),
        "the length the conversion would reach caught this one: {text}"
    );

    // The worst case: within the limit as bytes, so the first check
    // passes it, and three times the limit once every byte becomes a
    // U+FFFD. It is measured rather than converted, so the conversion is
    // never built.
    agent
        .send_agent(VD_AGENT_CLIPBOARD, &clip(&invalid(MAX_CLIPBOARD_TEXT)))
        .await;
    agent.sync(&server).await;
    assert_eq!(server.platform.clipboard_sets().unwrap(), 0);
    let text = logs.take();
    assert!(
        text.contains("would take it over"),
        "measured before converting: {text}"
    );
    assert!(
        !text.contains("it is over the"),
        "the first check caught it, so the worst case was not reached: {text}"
    );

    // Short invalid text still crosses, with its bytes replaced.
    agent
        .send_agent(VD_AGENT_CLIPBOARD, &clip(&invalid(3)))
        .await;
    agent.sync(&server).await;
    assert_eq!(server.platform.clipboard_sets().unwrap(), 1);
    assert_eq!(
        server.platform.clipboard_set().unwrap().as_deref(),
        Some("\u{fffd}\u{fffd}\u{fffd}")
    );
}

#[tokio::test]
async fn a_truncated_monitors_config_closes_the_channel() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::ready(&server).await;
    let mut config = body(&monitors_config(1024, 768));
    config.truncate(12);
    agent.send_agent(VD_AGENT_MONITORS_CONFIG, &config).await;
    agent.client.expect_closed().await;
    server.wait_for_no_session().await;
}

#[tokio::test]
async fn a_monitors_config_with_no_monitors_gets_an_error_reply() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::ready(&server).await;
    let config = MonitorsConfig {
        flags: 0,
        monitors: Vec::new(),
        physical_sizes: Vec::new(),
    };
    agent
        .send_agent(VD_AGENT_MONITORS_CONFIG, &body(&config))
        .await;
    let reply = VdAgentReply::decode(&agent.expect(VD_AGENT_REPLY).await).unwrap();
    assert_eq!(reply.reply_type, VD_AGENT_MONITORS_CONFIG);
    assert_eq!(reply.error, VD_AGENT_ERROR);
    // Still open.
    agent.sync(&server).await;
}

#[tokio::test]
async fn a_malformed_agent_start_closes_the_channel() {
    let server = TestServer::start().await;
    let (mut client, _) = server.open_main().await;
    client.recv().await;
    client.recv().await;
    client.send(main_client::AGENT_START, &[1, 2]).await;
    client.expect_closed().await;
}

#[tokio::test]
async fn a_resize_is_applied_or_unchanged() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::start(&server, u32::MAX).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;

    assert!(agent.resize(320, 200).await);
    assert_eq!(
        server.platform.size().unwrap(),
        Size {
            width: 320,
            height: 200
        }
    );
    assert!(agent.resize(320, 200).await, "unchanged is a success");
    assert!(!agent.resize(0, 200).await, "a size with no pixels");
    assert_eq!(server.platform.size().unwrap().width, 320);
}

/// A client may resize a few times in a row and is then held to one every
/// couple of seconds, because each resize reconfigures the operator's real
/// screen and re-encodes the whole desktop. The refusal happens before the
/// desktop is asked, so the screen is left alone.
#[tokio::test]
async fn resizes_past_the_burst_are_refused_without_touching_the_desktop() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::start(&server, u32::MAX).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;

    // Each is a different size, so each changes the desktop and spends
    // one of the burst. Repeating a size does not; see
    // `repeating_a_size_the_desktop_already_has_is_never_refused`.
    for width in [320, 400, 480] {
        assert!(
            agent.resize(width, 200).await,
            "a {width} wide resize within the burst"
        );
    }
    let settled = server.platform.size().unwrap();
    assert_eq!(settled.width, 480, "the last of the burst was applied");

    // The next is an error reply, and the desktop keeps the size it had.
    assert!(!agent.resize(560, 200).await, "a resize past the burst");
    assert_eq!(
        server.platform.size().unwrap(),
        settled,
        "the desktop was not asked for the refused size"
    );
}

/// A refused size is not dropped: the main channel applies it once the
/// resize allowance refills, so a client that streams configurations
/// while its window is dragged ends at the size it settled on rather than
/// at the intermediate one that the last token bought. The arm that does
/// it is in the main channel's select, so this waits for the real refill
/// rather than driving the agent directly, as the agent's own tests do.
#[tokio::test]
async fn a_refused_resize_reaches_the_desktop_once_the_allowance_refills() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::start(&server, u32::MAX).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;

    for width in [320, 400, 480] {
        assert!(
            agent.resize(width, 200).await,
            "a {width} wide resize within the burst"
        );
    }
    let settled = server.platform.size().unwrap();
    assert!(!agent.resize(560, 200).await, "a resize past the burst");
    assert_eq!(
        server.platform.size().unwrap(),
        settled,
        "the refused size has not reached the desktop before the refill"
    );

    let wanted = Size {
        width: 560,
        height: 200,
    };
    let platform = server.platform.clone();
    wait_until("the refused resize is applied", || {
        platform.size().unwrap() == wanted
    })
    .await;
}

/// Several SPICE clients re-send their whole monitors configuration on
/// every window event, and on reconnect. A request for the size the
/// desktop already has reconfigures nothing and re-encodes nothing, so it
/// is not what the resize budget is there to limit, and a client must not
/// be refused its fourth identical request.
#[tokio::test]
async fn repeating_a_size_the_desktop_already_has_is_never_refused() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::start(&server, u32::MAX).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;

    let settled = Size {
        width: 320,
        height: 200,
    };
    // The first one changes the desktop, so it spends a token.
    assert!(agent.resize(settled.width, settled.height).await);

    // Well past the burst: each of these finds the desktop already that
    // size, so each is given its token back.
    for attempt in 0..RESIZE_BURST * 4 {
        assert!(
            agent.resize(settled.width, settled.height).await,
            "identical resize {attempt} was refused"
        );
        assert_eq!(server.platform.size().unwrap(), settled);
    }

    // And the budget is still there for a resize that does change
    // something, which the refunds must not have banked beyond the burst.
    for width in [400, 480] {
        assert!(
            agent.resize(width, 200).await,
            "a {width} wide resize after the repeats"
        );
    }
    assert!(
        !agent.resize(560, 200).await,
        "the burst is spent, so this one is refused"
    );
}

/// The server's tasks run on this test's one thread, so a subscriber set
/// for the thread sees what they log.
#[tokio::test(flavor = "current_thread")]
async fn a_refused_resize_is_an_error_reply_logged_once() {
    let server = TestServer::start().await;
    let (logs, _guard) = Captured::start(tracing::Level::WARN);

    server.platform.refuse_resizes(true).unwrap();
    let mut agent = AgentClient::start(&server, u32::MAX).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
    for width in [320, 640, 320] {
        assert!(!agent.resize(width, 200).await);
    }
    assert_eq!(
        server.platform.size().unwrap(),
        Size {
            width: 256,
            height: 192
        }
    );
    let text = logs.text();
    assert_eq!(text.matches("the desktop refused").count(), 1, "{text}");
}

#[tokio::test]
async fn the_desktop_clipboard_reaches_the_client() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::ready(&server).await;

    server.platform.copy_text(Some("copied on the desktop"));
    let grab =
        ClipboardGrab::decode_with(&agent.expect(VD_AGENT_CLIPBOARD_GRAB).await, true).unwrap();
    assert_eq!(grab.selection, VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD);
    assert_eq!(grab.types, vec![VD_AGENT_CLIPBOARD_UTF8_TEXT]);
    let request = ClipboardRequest {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
    };
    agent
        .send_agent(VD_AGENT_CLIPBOARD_REQUEST, &clip(&request))
        .await;
    let data = Clipboard::decode_with(&agent.expect(VD_AGENT_CLIPBOARD).await, true).unwrap();
    assert_eq!(data.selection, VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD);
    assert_eq!(data.clipboard_type, VD_AGENT_CLIPBOARD_UTF8_TEXT);
    assert_eq!(data.data, b"copied on the desktop");
}

#[tokio::test]
async fn desktop_text_from_before_the_announce_is_offered_after_it() {
    let server = TestServer::start().await;
    server.platform.copy_text(Some("there all along"));
    let mut agent = AgentClient::start(&server, u32::MAX).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
    agent.expect_quiet().await;
    agent
        .send_agent(VD_AGENT_ANNOUNCE_CAPABILITIES, &body(&ryll_caps(0)))
        .await;
    agent.expect(VD_AGENT_CLIPBOARD_GRAB).await;
}

/// Nothing of the desktop's clipboard is read before a client has
/// linked its main channel and announced that it takes grabs. Until
/// then the text is the desktop's: it is not in andris at all, which is
/// what stops a password copied in the session reaching a server with
/// nobody connected.
#[tokio::test]
async fn the_desktop_clipboard_is_not_read_until_a_client_announces() {
    let server = TestServer::start().await;
    let desktop = desktop_clipboard(&server);
    server
        .platform
        .copy_text(Some("copied with nobody connected"));
    assert!(
        desktop.borrow().is_none(),
        "the desktop's text was read with no client connected"
    );

    // Linked and started, but not yet announced: still nothing.
    let mut agent = AgentClient::start(&server, u32::MAX).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
    agent.expect_quiet().await;
    assert!(
        desktop.borrow().is_none(),
        "the desktop's text was read before the client announced"
    );

    // The announcement is the ask, and the text follows it.
    agent
        .send_agent(VD_AGENT_ANNOUNCE_CAPABILITIES, &body(&ryll_caps(0)))
        .await;
    agent.expect(VD_AGENT_CLIPBOARD_GRAB).await;
    assert_eq!(
        desktop.borrow().as_deref(),
        Some("copied with nobody connected"),
        "the text was not read once the client asked for it"
    );
}

/// A client that takes no clipboard grabs is never offered the
/// desktop's text, so it does not start the reading either: its
/// announcement leaves the desktop's clipboard as unread as no client
/// at all.
#[tokio::test]
async fn a_client_that_takes_no_grabs_leaves_the_desktop_clipboard_unread() {
    let server = TestServer::start().await;
    let desktop = desktop_clipboard(&server);
    server.platform.copy_text(Some("copied on the desktop"));

    let mut agent = AgentClient::start(&server, u32::MAX).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
    agent
        .send_agent(
            VD_AGENT_ANNOUNCE_CAPABILITIES,
            &body(&caps_without_by_demand(0)),
        )
        .await;
    agent.expect_quiet().await;
    assert!(
        desktop.borrow().is_none(),
        "the desktop's text was read for a client that cannot be offered it"
    );
}

/// The last client to ask for the desktop's clipboard going stops the
/// reading, rather than andris reading every copy made on the desktop
/// for the rest of its run. The share is the agent's, so the session
/// ending is what gives it up, whether the client disconnected, was
/// replaced or timed out.
#[tokio::test]
async fn the_desktop_clipboard_is_unread_again_once_the_last_client_goes() {
    let server = TestServer::start().await;
    let desktop = desktop_clipboard(&server);
    let mut agent = AgentClient::ready(&server).await;
    server.platform.copy_text(Some("copied while connected"));
    agent.expect(VD_AGENT_CLIPBOARD_GRAB).await;
    assert_eq!(
        server.platform.clipboard_followers().unwrap(),
        1,
        "the client that announced grabs is not sharing the clipboard"
    );
    assert_eq!(
        desktop.borrow().as_deref(),
        Some("copied while connected"),
        "the text was not read for a client that asked for it"
    );

    drop(agent);
    server.wait_for_no_session().await;
    wait_until("the clipboard's last share to go", || {
        server.platform.clipboard_followers().unwrap() == 0
    })
    .await;
    assert!(
        desktop.borrow().is_none(),
        "the text read stayed in andris after the last client left"
    );

    server
        .platform
        .copy_text(Some("copied with nobody connected"));
    assert!(
        desktop.borrow().is_none(),
        "the desktop's clipboard was read with no client connected"
    );
}

/// A client that announces its capabilities twice asks for one share of
/// the clipboard, not two. A second share from the same agent would
/// never be given up -- the agent gives up only what it holds -- so the
/// reading would carry on after that client left, which is the bug this
/// pair of tests is about.
#[tokio::test]
async fn announcing_twice_asks_for_one_share_of_the_clipboard() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::ready(&server).await;
    // Announced again, asking for andris's in return: that reply is the
    // sync point, since andris has handled this announcement by the time
    // it arrives.
    agent
        .send_agent(VD_AGENT_ANNOUNCE_CAPABILITIES, &body(&ryll_caps(1)))
        .await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
    assert_eq!(
        server.platform.clipboard_followers().unwrap(),
        1,
        "the second announcement asked for a share of its own"
    );

    drop(agent);
    server.wait_for_no_session().await;
    wait_until("the clipboard's last share to go", || {
        server.platform.clipboard_followers().unwrap() == 0
    })
    .await;
}

/// A client that announces again without `CLIPBOARD_BY_DEMAND` gives
/// its share up there and then: it is never offered the desktop's text
/// from then on, so reading it for that client would be reading it for
/// nobody.
#[tokio::test]
async fn withdrawing_clipboard_grabs_gives_the_share_up() {
    let server = TestServer::start().await;
    let desktop = desktop_clipboard(&server);
    let mut agent = AgentClient::ready(&server).await;
    server.platform.copy_text(Some("copied while shared"));
    agent.expect(VD_AGENT_CLIPBOARD_GRAB).await;

    // Announced again, asking for andris's in return, which is the sync
    // point as in the test above.
    agent
        .send_agent(
            VD_AGENT_ANNOUNCE_CAPABILITIES,
            &body(&caps_without_by_demand(1)),
        )
        .await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
    assert_eq!(
        server.platform.clipboard_followers().unwrap(),
        0,
        "the client kept its share after withdrawing clipboard grabs"
    );
    assert!(
        desktop.borrow().is_none(),
        "the text read for the client stayed in andris once it withdrew"
    );
    server
        .platform
        .copy_text(Some("copied after the client withdrew"));
    assert!(
        desktop.borrow().is_none(),
        "the desktop's clipboard was read for a client that takes no grabs"
    );
}

#[tokio::test]
async fn the_client_clipboard_reaches_the_desktop() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::ready(&server).await;

    let grab = ClipboardGrab {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        types: vec![VD_AGENT_CLIPBOARD_IMAGE_PNG, VD_AGENT_CLIPBOARD_UTF8_TEXT],
    };
    agent
        .send_agent(VD_AGENT_CLIPBOARD_GRAB, &clip(&grab))
        .await;
    let request =
        ClipboardRequest::decode_with(&agent.expect(VD_AGENT_CLIPBOARD_REQUEST).await, true)
            .unwrap();
    assert_eq!(request.selection, VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD);
    assert_eq!(request.clipboard_type, VD_AGENT_CLIPBOARD_UTF8_TEXT);
    let data = Clipboard {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
        data: "copied on the client".into(),
    };
    agent.send_agent(VD_AGENT_CLIPBOARD, &clip(&data)).await;
    let platform = server.platform.clone();
    wait_until("the text reaches the desktop", || {
        platform.clipboard_set().unwrap().as_deref() == Some("copied on the client")
    })
    .await;

    // A grab with no text is not asked for.
    let grab = ClipboardGrab {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        types: vec![VD_AGENT_CLIPBOARD_IMAGE_PNG],
    };
    agent
        .send_agent(VD_AGENT_CLIPBOARD_GRAB, &clip(&grab))
        .await;
    agent.expect_quiet().await;
}

/// Text the client put on the desktop replaces what another program had
/// copied there, so a client that reconnects is not offered that older
/// text, which would overwrite its own clipboard.
#[tokio::test]
async fn a_reconnecting_client_is_not_offered_text_that_was_replaced() {
    let server = TestServer::start().await;
    server.platform.copy_text(Some("copied on the desktop"));
    let mut agent = AgentClient::ready(&server).await;
    agent.expect(VD_AGENT_CLIPBOARD_GRAB).await;

    let grab = ClipboardGrab {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        types: vec![VD_AGENT_CLIPBOARD_UTF8_TEXT],
    };
    agent
        .send_agent(VD_AGENT_CLIPBOARD_GRAB, &clip(&grab))
        .await;
    agent.expect(VD_AGENT_CLIPBOARD_REQUEST).await;
    let data = Clipboard {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
        data: "copied on the client".into(),
    };
    agent.send_agent(VD_AGENT_CLIPBOARD, &clip(&data)).await;
    let platform = server.platform.clone();
    wait_until("the text reaches the desktop", || {
        platform.clipboard_sets().unwrap() == 1
    })
    .await;
    drop(agent);
    server.wait_for_no_session().await;

    let mut agent = AgentClient::ready(&server).await;
    agent.expect_quiet().await;
}

/// Text that comes back the way it went, as it does when the RDP client
/// and ryll share one machine's clipboard, crosses no further.
#[tokio::test]
async fn an_echo_is_dropped_both_ways() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::ready(&server).await;
    let request = ClipboardRequest {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
    };
    let grab = ClipboardGrab {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        types: vec![VD_AGENT_CLIPBOARD_UTF8_TEXT],
    };
    let text = |text: &str| Clipboard {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
        data: text.into(),
    };

    // Client to desktop, then back: no grab.
    agent
        .send_agent(VD_AGENT_CLIPBOARD_GRAB, &clip(&grab))
        .await;
    agent.expect(VD_AGENT_CLIPBOARD_REQUEST).await;
    agent
        .send_agent(VD_AGENT_CLIPBOARD, &clip(&text("first")))
        .await;
    let platform = server.platform.clone();
    wait_until("the text reaches the desktop", || {
        platform.clipboard_sets().unwrap() == 1
    })
    .await;
    server.platform.copy_text(Some("first"));
    agent.expect_quiet().await;

    // Desktop to client, then back: not set on the desktop again.
    server.platform.copy_text(Some("second"));
    agent.expect(VD_AGENT_CLIPBOARD_GRAB).await;
    agent
        .send_agent(VD_AGENT_CLIPBOARD_REQUEST, &clip(&request))
        .await;
    agent.expect(VD_AGENT_CLIPBOARD).await;
    agent
        .send_agent(VD_AGENT_CLIPBOARD_GRAB, &clip(&grab))
        .await;
    agent.expect(VD_AGENT_CLIPBOARD_REQUEST).await;
    agent
        .send_agent(VD_AGENT_CLIPBOARD, &clip(&text("second")))
        .await;
    agent.sync(&server).await;
    assert_eq!(server.platform.clipboard_sets().unwrap(), 1);
    assert_eq!(
        server.platform.clipboard_set().unwrap().as_deref(),
        Some("first")
    );

    // New text still crosses.
    server.platform.copy_text(Some("third"));
    agent.expect(VD_AGENT_CLIPBOARD_GRAB).await;
}

/// GUEST_LINEEND_LF promises the client LF line ends, and text through
/// RDP reaches the desktop with CRLF.
#[tokio::test]
async fn desktop_text_is_offered_with_lf_line_ends() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::ready(&server).await;
    server
        .platform
        .copy_text(Some("first line\r\nsecond line\r\nlone \r stays\n"));
    agent.expect(VD_AGENT_CLIPBOARD_GRAB).await;
    let request = ClipboardRequest {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
    };
    agent
        .send_agent(VD_AGENT_CLIPBOARD_REQUEST, &clip(&request))
        .await;
    let data = Clipboard::decode_with(&agent.expect(VD_AGENT_CLIPBOARD).await, true).unwrap();
    assert_eq!(data.data, b"first line\nsecond line\nlone \r stays\n");
}

/// Text that crossed and comes back differing only in CRLF line ends is
/// still an echo, whichever side added them.
#[tokio::test]
async fn an_echo_with_crlf_line_ends_is_dropped() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::ready(&server).await;
    let grab = ClipboardGrab {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        types: vec![VD_AGENT_CLIPBOARD_UTF8_TEXT],
    };
    let platform = server.platform.clone();
    for (n, (sent, back)) in [
        // The client's LF text comes back through RDP with CRLF.
        ("one\ntwo\n", "one\r\ntwo\r\n"),
        // A client that sends CRLF anyway sees it back as LF.
        ("three\r\nfour", "three\r\nfour"),
    ]
    .into_iter()
    .enumerate()
    {
        agent
            .send_agent(VD_AGENT_CLIPBOARD_GRAB, &clip(&grab))
            .await;
        agent.expect(VD_AGENT_CLIPBOARD_REQUEST).await;
        let data = Clipboard {
            selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
            clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
            data: sent.into(),
        };
        agent.send_agent(VD_AGENT_CLIPBOARD, &clip(&data)).await;
        wait_until("the text reaches the desktop", || {
            platform.clipboard_sets().unwrap() == n as u64 + 1
        })
        .await;
        assert_eq!(platform.clipboard_set().unwrap().as_deref(), Some(sent));
        server.platform.copy_text(Some(back));
        agent.expect_quiet().await;
    }

    // Desktop text with CRLF, then the client's LF copy of it back: not
    // set on the desktop again.
    server.platform.copy_text(Some("five\r\nsix\r\n"));
    agent.expect(VD_AGENT_CLIPBOARD_GRAB).await;
    agent
        .send_agent(VD_AGENT_CLIPBOARD_GRAB, &clip(&grab))
        .await;
    agent.expect(VD_AGENT_CLIPBOARD_REQUEST).await;
    let data = Clipboard {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
        data: "five\nsix\n".into(),
    };
    agent.send_agent(VD_AGENT_CLIPBOARD, &clip(&data)).await;
    agent.sync(&server).await;
    assert_eq!(platform.clipboard_sets().unwrap(), 2);
}

#[tokio::test]
async fn other_selections_and_types_get_an_empty_clipboard() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::ready(&server).await;
    server.platform.copy_text(Some("text"));
    agent.expect(VD_AGENT_CLIPBOARD_GRAB).await;

    for (selection, clipboard_type) in [
        (
            VD_AGENT_CLIPBOARD_SELECTION_PRIMARY,
            VD_AGENT_CLIPBOARD_UTF8_TEXT,
        ),
        (
            VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
            VD_AGENT_CLIPBOARD_IMAGE_PNG,
        ),
    ] {
        let request = ClipboardRequest {
            selection,
            clipboard_type,
        };
        agent
            .send_agent(VD_AGENT_CLIPBOARD_REQUEST, &clip(&request))
            .await;
        let data = Clipboard::decode_with(&agent.expect(VD_AGENT_CLIPBOARD).await, true).unwrap();
        assert_eq!(data.selection, selection);
        assert_eq!(data.clipboard_type, VD_AGENT_CLIPBOARD_NONE);
        assert!(data.data.is_empty());
    }

    // Once the client takes the clipboard, andris has nothing to give.
    let grab = ClipboardGrab {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        types: vec![VD_AGENT_CLIPBOARD_IMAGE_PNG],
    };
    agent
        .send_agent(VD_AGENT_CLIPBOARD_GRAB, &clip(&grab))
        .await;
    let request = ClipboardRequest {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
    };
    agent
        .send_agent(VD_AGENT_CLIPBOARD_REQUEST, &clip(&request))
        .await;
    let data = Clipboard::decode_with(&agent.expect(VD_AGENT_CLIPBOARD).await, true).unwrap();
    assert_eq!(data.clipboard_type, VD_AGENT_CLIPBOARD_NONE);
}

// The adversarial cases below are the ones the x11-desktop push audit
// found andris handles but nothing exercised. Each pins the handling,
// not an intention: a client is free to send any of this.

/// A client may split its stream anywhere, including inside the
/// twenty-byte agent message header, which is not a unit the chunking
/// guarantees: ryll sends whole headers, but the next client need not.
#[tokio::test]
async fn a_header_split_across_two_chunks_is_reassembled() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::ready(&server).await;
    let started_at = server.platform.size().unwrap();
    let stream = agent_stream(VD_AGENT_MONITORS_CONFIG, &body(&monitors_config(320, 200)));

    // Three bytes of the header, and nothing may happen on them.
    agent.send_chunk(&stream[..3]).await;
    agent.expect_quiet().await;
    assert_eq!(server.platform.size().unwrap(), started_at);

    agent.send_chunk(&stream[3..]).await;
    let reply = VdAgentReply::decode(&agent.expect(VD_AGENT_REPLY).await).unwrap();
    assert_eq!(reply.reply_type, VD_AGENT_MONITORS_CONFIG);
    assert_eq!(reply.error, VD_AGENT_SUCCESS);
    assert_eq!(
        server.platform.size().unwrap(),
        Size {
            width: 320,
            height: 200
        }
    );
}

/// `AGENT_START` is the client granting andris credit to send, not a
/// handshake andris waits for: andris's agent is connected from `INIT`
/// on, so data that arrives before the start is acted on. Only the
/// answer waits, because the credit to send it arrives with the start.
#[tokio::test]
async fn agent_data_before_agent_start_is_acted_on_and_answered_after_it() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::unstarted(&server).await;
    agent
        .send_agent(VD_AGENT_MONITORS_CONFIG, &body(&monitors_config(320, 200)))
        .await;
    let platform = server.platform.clone();
    wait_until("the desktop is resized", || {
        platform.size().unwrap()
            == Size {
                width: 320,
                height: 200,
            }
    })
    .await;
    agent.expect_quiet().await;

    agent.grant_start(u32::MAX).await;
    let reply = VdAgentReply::decode(&agent.expect(VD_AGENT_REPLY).await).unwrap();
    assert_eq!(reply.reply_type, VD_AGENT_MONITORS_CONFIG);
    assert_eq!(reply.error, VD_AGENT_SUCCESS);
    // The announcement was queued behind the reply, not lost.
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
}

/// A token grant of zero is a no-op rather than a stall, and one of
/// `u32::MAX` on top of credit the client already granted saturates:
/// andris adds the two, and that addition would otherwise overflow.
#[tokio::test]
async fn agent_tokens_of_zero_and_of_u32_max_neither_stall_nor_overflow() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::start(&server, 0).await;

    // No credit, so the announcement andris queued cannot be sent.
    agent.expect_quiet().await;
    agent.grant(0).await;
    agent.expect_quiet().await;

    agent.grant(u32::MAX).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
    agent.grant(u32::MAX).await;
    agent
        .send_agent(VD_AGENT_ANNOUNCE_CAPABILITIES, &body(&ryll_caps(0)))
        .await;
    // The channel survives the second grant, and still answers.
    agent.sync(&server).await;
}

/// An agent message type andris does not handle is ignored, and the
/// stream carries on: the type field is 32 bits and spice-gtk sends
/// types andris has no use for, so an unknown type must not be fatal.
#[tokio::test]
async fn an_unknown_agent_message_type_is_ignored() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::ready(&server).await;
    agent
        .send_agent(0xdead_beef, b"not a message andris knows")
        .await;
    agent.sync(&server).await;
}

/// Clipboard messages that arrive before the client has announced its
/// capabilities are ignored, because until then andris cannot know which
/// of the two clipboard layouts the bytes are in, and reading them in
/// the wrong one would put the selection byte's value into the text.
#[tokio::test]
async fn clipboard_messages_before_the_clients_capabilities_are_ignored() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::start(&server, u32::MAX).await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;

    let data = Clipboard {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
        data: "before the announce".into(),
    };
    agent.send_agent(VD_AGENT_CLIPBOARD, &clip(&data)).await;
    let grab = ClipboardGrab {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        types: vec![VD_AGENT_CLIPBOARD_UTF8_TEXT],
    };
    agent
        .send_agent(VD_AGENT_CLIPBOARD_GRAB, &clip(&grab))
        .await;

    // Announcing now, which both lets andris answer and proves it read
    // everything before it.
    agent
        .send_agent(VD_AGENT_ANNOUNCE_CAPABILITIES, &body(&ryll_caps(0)))
        .await;
    agent.sync(&server).await;
    assert_eq!(server.platform.clipboard_sets().unwrap(), 0);
    // The ignored grab brought no request for the client's text either.
    agent.expect_quiet().await;
}

/// The client releasing its clipboard is taken and nothing more: andris
/// asks for text when the client grabs, so a release leaves it with
/// nothing to withdraw. A malformed one still closes the channel, like
/// every other malformed clipboard message.
#[tokio::test]
async fn a_client_clipboard_release_is_taken_and_a_malformed_one_is_not() {
    let server = TestServer::start().await;
    let mut agent = AgentClient::ready(&server).await;
    let release = ClipboardRelease {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
    };
    agent
        .send_agent(VD_AGENT_CLIPBOARD_RELEASE, &clip(&release))
        .await;
    agent.sync(&server).await;
    assert_eq!(server.platform.clipboard_sets().unwrap(), 0);

    // Dropped before the next client links, so the session this one
    // holds is gone by then: the registry would evict it anyway, but
    // then the wait below would be reading a second session's end.
    // Waited for rather than assumed -- dropping the socket does not
    // wait for the server to notice it, so without this the next link
    // can arrive first and take the eviction path the comment above
    // says it does not.
    drop(agent);
    server.wait_for_no_session().await;
    let mut agent = AgentClient::ready(&server).await;
    // One byte where the selection's four are expected.
    agent.send_agent(VD_AGENT_CLIPBOARD_RELEASE, &[0]).await;
    agent.client.expect_closed().await;
    server.wait_for_no_session().await;
}

/// `CLIPBOARD_RELEASE` is the one message andris sends that no test read
/// back through the parser ryll's client uses. The desktop losing its
/// text after andris has offered it is what sends one.
#[tokio::test]
async fn the_servers_clipboard_release_is_what_the_client_parses() {
    let server = TestServer::start().await;
    server.platform.copy_text(Some("copied on the desktop"));
    let mut agent = AgentClient::ready(&server).await;
    agent.expect(VD_AGENT_CLIPBOARD_GRAB).await;

    server.platform.copy_text(None);
    let release =
        ClipboardRelease::decode_with(&agent.expect(VD_AGENT_CLIPBOARD_RELEASE).await, true)
            .unwrap();
    assert_eq!(release.selection, VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD);
}

/// A client without `CLIPBOARD_SELECTION` reads and writes clipboard
/// messages with no selection byte, and andris must answer in the same
/// layout. Every other clipboard test here is the layout ryll asks for,
/// so this is the only check that the other one is not mis-framed --
/// which would land the selection byte in the text, or cut the first
/// byte off it.
#[tokio::test]
async fn the_clipboard_round_trips_without_the_selection_capability() {
    let server = TestServer::start().await;
    server.platform.copy_text(Some("copied on the desktop"));
    let mut agent = AgentClient::ready_with(&server, &caps_without_selection(0)).await;

    let grab =
        ClipboardGrab::decode_with(&agent.expect(VD_AGENT_CLIPBOARD_GRAB).await, false).unwrap();
    assert_eq!(grab.types, vec![VD_AGENT_CLIPBOARD_UTF8_TEXT]);
    let request = ClipboardRequest {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
    };
    agent
        .send_agent(VD_AGENT_CLIPBOARD_REQUEST, &clip_bare(&request))
        .await;
    let data = Clipboard::decode_with(&agent.expect(VD_AGENT_CLIPBOARD).await, false).unwrap();
    assert_eq!(data.clipboard_type, VD_AGENT_CLIPBOARD_UTF8_TEXT);
    assert_eq!(data.data, b"copied on the desktop");

    // And the other way: the client's own text, in the same layout.
    let grab = ClipboardGrab {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        types: vec![VD_AGENT_CLIPBOARD_UTF8_TEXT],
    };
    agent
        .send_agent(VD_AGENT_CLIPBOARD_GRAB, &clip_bare(&grab))
        .await;
    agent.expect(VD_AGENT_CLIPBOARD_REQUEST).await;
    let data = Clipboard {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
        data: "copied on the client".into(),
    };
    agent
        .send_agent(VD_AGENT_CLIPBOARD, &clip_bare(&data))
        .await;
    let platform = server.platform.clone();
    wait_until("the text reaches the desktop", || {
        platform.clipboard_set().unwrap().as_deref() == Some("copied on the client")
    })
    .await;
}
