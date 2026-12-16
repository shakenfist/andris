//! Linking, authentication, sessions and listeners, against an
//! in-process andris on the synthetic platform.

// Test helpers, where a failed unwrap is a failed test. clippy's
// allow-unwrap-in-tests covers only #[test] functions themselves.
#![allow(clippy::unwrap_used)]

mod support;

use std::time::Duration;

use andris::server::channel::ACK_WINDOW;
use andris::server::display::DISPLAY_ACK_WINDOW as DISPLAY_WINDOW;
use andris::server::opcodes::{
    CursorOpcode, DisplayOpcode, InputsOpcode, MainOpcode, PlaybackOpcode, ServerOpcode,
};
use andris::server::{HandshakeTimeouts, MAX_HANDSHAKES, MAX_HANDSHAKES_PER_PEER};
use shakenfist_spice_protocol::link::SpiceLinkMess;
use shakenfist_spice_protocol::messages::{Disconnecting, MessageHeader, SetAck, WireType};
use shakenfist_spice_protocol::{
    ChannelType, SpiceError, capabilities, inputs_server, main_client,
};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;

use support::{
    Captured, TestClient, TestServer, WAIT, closed_within, loopback, tcp_from, ticket, wait_until,
};

/// The client's `SET_ACK` must be the display and cursor channels' first
/// message, with generation 1 and `window`: 4 on a display channel a
/// byte budget paces, and 20 on the cursor channel, which has no
/// budget.
async fn expect_set_ack(client: &mut TestClient, window: u32) {
    let message = client.recv().await;
    assert_eq!(message.header.message_type, 3, "SET_ACK");
    assert_eq!(
        SetAck::decode(message.payload()).unwrap(),
        SetAck {
            generation: 1,
            window
        }
    );
}

#[tokio::test]
async fn good_ticket_links_every_channel() {
    let server = TestServer::start().await;
    let (_main, session) = server.open_main().await;
    assert_ne!(session, 0);

    let mut display = server.open(session, ChannelType::Display).await;
    expect_set_ack(&mut display, DISPLAY_WINDOW).await;
    let mut cursor = server.open(session, ChannelType::Cursor).await;
    expect_set_ack(&mut cursor, ACK_WINDOW).await;
    let _inputs = server.open(session, ChannelType::Inputs).await;

    assert_eq!(
        server.session_id(),
        session,
        "secondary links keep the session"
    );
}

#[tokio::test]
async fn wrong_ticket_is_permission_denied() {
    let server = TestServer::start().await;
    let mut client = TestClient::connect(server.addr()).await;
    let reply = client.link(0, ChannelType::Main).await;
    assert_eq!(reply.error, SpiceError::Ok);
    let error = client.auth("not-the-ticket").await.unwrap_err();
    assert!(
        format!("{error:#}").contains("PermissionDenied"),
        "{error:#}"
    );
    client.expect_closed().await;
    assert_eq!(server.handle.session_id(), None);
}

#[tokio::test]
async fn ticket_prefix_is_permission_denied() {
    let server = TestServer::start().await;
    let mut client = TestClient::connect(server.addr()).await;
    client.link(0, ChannelType::Main).await;
    let error = client.auth(&ticket()[..4]).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("PermissionDenied"),
        "{error:#}"
    );
}

/// A main-channel link message with `common` as its common capabilities.
fn main_link(common: u32) -> SpiceLinkMess {
    SpiceLinkMess::new(0, ChannelType::Main, 0, common, 0)
}

#[tokio::test]
async fn client_without_auth_selection_gets_version_mismatch() {
    let server = TestServer::start().await;
    let mut client = TestClient::connect(server.addr()).await;
    let reply = client
        .link_raw(&main_link(
            capabilities::AUTH_SPICE | capabilities::MINI_HEADER,
        ))
        .await;
    assert_eq!(reply.error, SpiceError::VersionMismatch);
    client.expect_closed().await;
}

#[tokio::test]
async fn client_without_mini_header_gets_version_mismatch() {
    let server = TestServer::start().await;
    let mut client = TestClient::connect(server.addr()).await;
    let reply = client
        .link_raw(&main_link(
            capabilities::AUTH_SELECTION | capabilities::AUTH_SPICE,
        ))
        .await;
    assert_eq!(reply.error, SpiceError::VersionMismatch);
}

/// The connection id is checked after the ticket, so that a peer which
/// has authenticated nothing cannot ask whether a guessed id is the live
/// session. The link therefore succeeds, and the refusal arrives as the
/// auth result, saying only that permission was denied.
#[tokio::test]
async fn secondary_channel_with_wrong_connection_id_is_refused() {
    let server = TestServer::start().await;

    // No session at all.
    let mut client = TestClient::connect(server.addr()).await;
    let reply = client.link(1234, ChannelType::Display).await;
    assert_eq!(reply.error, SpiceError::Ok, "the link itself is answered");
    let error = client.auth(ticket()).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("PermissionDenied"),
        "{error:#}"
    );
    client.expect_closed().await;

    // A session, but not this one.
    let (_main, session) = server.open_main().await;
    let wrong = session.wrapping_add(1).max(1);
    let mut client = TestClient::connect(server.addr()).await;
    let reply = client.link(wrong, ChannelType::Inputs).await;
    assert_eq!(reply.error, SpiceError::Ok);
    let error = client.auth(ticket()).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("PermissionDenied"),
        "{error:#}"
    );
}

/// A client with the right ticket, refused because its session has gone,
/// is told what a wrong ticket is told, so the operator is the one who
/// has to tell the two apart: the log says which, at the level the wrong
/// ticket's line is, with the id the client asked for.
#[tokio::test(flavor = "current_thread")]
async fn a_refused_stale_session_is_logged_at_info() {
    let (logs, _guard) = Captured::start(tracing::Level::INFO);
    let server = TestServer::start().await;
    let (_main, session) = server.open_main().await;
    let stale = session.wrapping_add(1).max(1);

    let mut client = TestClient::connect(server.addr()).await;
    assert_eq!(
        client.link(stale, ChannelType::Display).await.error,
        SpiceError::Ok
    );
    let error = client.auth(ticket()).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("PermissionDenied"),
        "{error:#}"
    );
    client.expect_closed().await;

    let text = logs.text();
    let line = text
        .lines()
        .find(|line| line.contains("a session that is not current"))
        .unwrap_or_else(|| panic!("no line for the stale session: {text}"));
    assert!(line.contains("INFO"), "{line}");
    assert!(line.contains(&format!("connection_id={stale}")), "{line}");
    assert!(line.contains(r#"channel="display""#), "{line}");
    assert!(!text.contains("ticket is wrong"), "{text}");
}

/// A peer that has not authenticated learns nothing about which ids are
/// live: a guessed id and the real one are answered identically, and only
/// the ticket tells them apart.
#[tokio::test]
async fn an_unauthenticated_peer_cannot_probe_connection_ids() {
    let server = TestServer::start().await;
    let (_main, session) = server.open_main().await;

    let mut guessed = TestClient::connect(server.addr()).await;
    let for_guess = guessed
        .link(session.wrapping_add(1).max(1), ChannelType::Display)
        .await;
    let mut real = TestClient::connect(server.addr()).await;
    let for_real = real.link(session, ChannelType::Display).await;

    assert_eq!(for_guess.error, for_real.error, "the same verdict");
    assert_eq!(for_real.error, SpiceError::Ok);
}

/// With two sessions live, a secondary channel is served by the session
/// its link names, not by whichever began first or last. The id is the
/// only thing telling the sessions apart, so a channel attached to the
/// wrong one would show one client's desktop to another and feed its
/// input to the wrong place.
#[tokio::test]
async fn a_secondary_channel_attaches_to_the_session_it_names() {
    let server = TestServer::start_with_max_clients(2).await;
    let (_first_main, first) = server.open_new_main().await;
    let (_second_main, second) = server.open_new_main().await;
    assert_ne!(first, second);

    let mut inputs = server.open(first, ChannelType::Inputs).await;
    assert_eq!(inputs.recv().await.header.message_type, inputs_server::INIT);
    let mut cursor = server.open(second, ChannelType::Cursor).await;
    expect_set_ack(&mut cursor, ACK_WINDOW).await;

    // Each session counts what its own channels write, so the counters
    // say which session served each channel.
    let first_session = server.live_session(first);
    let second_session = server.live_session(second);
    wait_until("both channels' writes are counted", || {
        first_session.stats().inputs_bytes > 0 && second_session.stats().cursor_bytes > 0
    })
    .await;
    assert_eq!(
        first_session.stats().cursor_bytes,
        0,
        "the cursor channel joined the session it did not name"
    );
    assert_eq!(
        second_session.stats().inputs_bytes,
        0,
        "the inputs channel joined the session it did not name"
    );
}

/// A secondary channel naming a session that has ended is refused even
/// while other sessions are live: the id is gone, and the client is told
/// what a wrong ticket is told, because by then the link reply has gone
/// and an auth result is all there is left to answer with.
#[tokio::test]
async fn a_secondary_channel_for_an_ended_session_is_refused_while_another_lives() {
    let server = TestServer::start_with_max_clients(2).await;
    let (_first_main, first) = server.open_new_main().await;
    let (second_main, second) = server.open_new_main().await;

    drop(second_main);
    wait_until("the second session ends", || {
        server.live_ids() == vec![first]
    })
    .await;

    let mut client = TestClient::connect(server.addr()).await;
    let reply = client.link(second, ChannelType::Display).await;
    assert_eq!(reply.error, SpiceError::Ok, "the link itself is answered");
    let error = client.auth(ticket()).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("PermissionDenied"),
        "{error:#}"
    );
    client.expect_closed().await;

    // The session that is still live is untouched by the refusal.
    let mut display = server.open(first, ChannelType::Display).await;
    expect_set_ack(&mut display, DISPLAY_WINDOW).await;
}

#[tokio::test]
async fn unserved_channels_are_unavailable() {
    let server = TestServer::start().await;
    let (_main, session) = server.open_main().await;

    let mut client = TestClient::connect(server.addr()).await;
    let reply = client.link(session, ChannelType::Record).await;
    assert_eq!(reply.error, SpiceError::ChannelUnavailable);

    let mut client = TestClient::connect(server.addr()).await;
    let link = SpiceLinkMess::new(
        session,
        ChannelType::Display,
        1,
        capabilities::DEFAULT_COMMON,
        0,
    );
    let reply = client.link_raw(&link).await;
    assert_eq!(reply.error, SpiceError::ChannelUnavailable, "channel id 1");
}

#[tokio::test]
async fn second_main_link_closes_first_sessions_channels() {
    let server = TestServer::start().await;
    let (mut main, first) = server.open_main().await;
    let mut display = server.open(first, ChannelType::Display).await;
    expect_set_ack(&mut display, DISPLAY_WINDOW).await;
    let mut inputs = server.open(first, ChannelType::Inputs).await;

    let (_main2, second) = server.open_main().await;
    assert_ne!(second, first);

    main.expect_closed().await;
    display.expect_closed().await;
    inputs.expect_closed().await;

    // The old id no longer links; the new one does. The refusal comes
    // after the ticket, so the link is answered first.
    let mut client = TestClient::connect(server.addr()).await;
    let reply = client.link(first, ChannelType::Cursor).await;
    assert_eq!(reply.error, SpiceError::Ok);
    let error = client.auth(ticket()).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("PermissionDenied"),
        "{error:#}"
    );
    let mut cursor = server.open(second, ChannelType::Cursor).await;
    expect_set_ack(&mut cursor, ACK_WINDOW).await;
}

#[tokio::test]
async fn closing_the_main_channel_ends_the_session() {
    let server = TestServer::start().await;
    let (main, session) = server.open_main().await;
    let mut inputs = server.open(session, ChannelType::Inputs).await;
    drop(main);
    inputs.expect_closed().await;
    server.wait_for_no_session().await;
}

#[tokio::test]
async fn disconnecting_closes_a_channel() {
    let server = TestServer::start().await;
    let (_main, session) = server.open_main().await;
    let mut inputs = server.open(session, ChannelType::Inputs).await;
    let mut body = Vec::new();
    Disconnecting {
        timestamp: 0,
        reason: 0,
    }
    .write(&mut body);
    inputs.send(main_client::DISCONNECTING, &body).await;
    inputs.expect_closed().await;
    assert_eq!(server.session_id(), session, "only that channel closes");
}

#[tokio::test]
async fn tls_listener_serves_links() {
    let server = TestServer::start_tls().await;
    let certificate = server.certificate.clone().unwrap();
    let mut client = TestClient::connect_tls(server.tls_addr(), &certificate).await;
    let reply = client.link(0, ChannelType::Main).await;
    assert_eq!(reply.error, SpiceError::Ok);
    client.auth(ticket()).await.unwrap();
    let session = server.session_id();

    let mut display = TestClient::connect_tls(server.tls_addr(), &certificate).await;
    assert_eq!(
        display.link(session, ChannelType::Display).await.error,
        SpiceError::Ok
    );
    display.auth(ticket()).await.unwrap();
    expect_set_ack(&mut display, DISPLAY_WINDOW).await;
}

#[tokio::test]
async fn plain_listener_redirects_to_tls() {
    let server = TestServer::start_tls().await;
    let mut client = TestClient::connect(server.addr()).await;
    let reply = client.link(0, ChannelType::Main).await;
    assert_eq!(reply.error, SpiceError::NeedSecured);
    client.expect_closed().await;
    assert_eq!(server.handle.session_id(), None);
}

/// Short handshake limits, so that tests of them do not wait seconds.
fn short_timeouts() -> HandshakeTimeouts {
    HandshakeTimeouts {
        first_stage: Duration::from_millis(200),
        stage: Duration::from_secs(10),
        wrong_ticket: Duration::from_millis(50),
    }
}

/// How long a test waits to see a refused connection closed. Well under
/// [`WAIT`], but long enough for a busy test machine.
const PROMPTLY: Duration = Duration::from_secs(2);

/// The server must still link a client, and must have released every
/// handshake permit.
async fn still_serves(server: &TestServer) {
    wait_until("every handshake permit is free", || {
        server.handle.handshakes_available() == MAX_HANDSHAKES
    })
    .await;
    let (_main, session) = server.open_main().await;
    assert_ne!(session, 0);
}

#[tokio::test]
async fn stop_waits_for_a_connection_still_in_its_handshake() {
    let mut server = TestServer::start().await;

    // A connection that sends nothing stays in its handshake until the
    // first-stage time limit, seconds away; stop must wait for it.
    let _silent = TcpStream::connect(server.addr()).await.unwrap();
    wait_until("the handshake has started", || {
        server.handle.handshakes_available() == MAX_HANDSHAKES - 1
    })
    .await;
    assert!(
        !server.handle.stop(Duration::from_millis(200)).await,
        "stop returned while a connection was still open"
    );
}

#[tokio::test]
async fn a_handshake_past_the_pool_is_refused() {
    // A long first stage, because the connections below never send a
    // byte: the default three seconds would start expiring the earliest
    // of them before the pool was full.
    let server = TestServer::start_with_timeouts(HandshakeTimeouts {
        first_stage: Duration::from_secs(30),
        ..HandshakeTimeouts::default()
    })
    .await;

    // One connection per address, so that each stays within its allowance
    // however full the pool becomes. None of them sends anything, which
    // is the case that matters: a permit is held from accept onwards, so a
    // peer that has proved nothing holds one.
    let mut held = Vec::new();
    for n in 0..MAX_HANDSHAKES as u8 {
        held.push(tcp_from(server.addr(), loopback(64 + n)).await);
    }
    wait_until("the handshake pool is full", || {
        server.handle.handshakes_available() == 0
    })
    .await;

    // One more is closed at once, before it sends anything.
    let mut extra = tcp_from(server.addr(), loopback(200)).await;
    assert!(
        closed_within(&mut extra, PROMPTLY).await,
        "the connection past the pool was not closed promptly"
    );

    // Releasing one handshake frees its permit for a new client.
    drop(held.pop());
    wait_until("a handshake permit is free", || {
        server.handle.handshakes_available() == 1
    })
    .await;
    let mut client = TestClient::connect_from(server.addr(), loopback(201)).await;
    assert_eq!(
        client.link(0, ChannelType::Main).await.error,
        SpiceError::Ok
    );
}

#[tokio::test]
async fn one_address_holds_at_most_four_handshakes() {
    let server = TestServer::start().await;
    let greedy = loopback(40);

    let mut held = Vec::new();
    for _ in 0..MAX_HANDSHAKES_PER_PEER {
        let mut client = TestClient::connect_from(server.addr(), greedy).await;
        assert_eq!(
            client.link(0, ChannelType::Main).await.error,
            SpiceError::Ok
        );
        held.push(client);
    }
    assert_eq!(
        server.handle.handshakes_from(greedy),
        MAX_HANDSHAKES_PER_PEER
    );

    assert_eq!(MAX_HANDSHAKES_PER_PEER, 4);

    // A fifth from the same address is closed at once...
    let mut fifth = tcp_from(server.addr(), greedy).await;
    assert!(
        closed_within(&mut fifth, PROMPTLY).await,
        "a fifth connection from one address was not closed promptly"
    );
    // ...while another address is served, since permits remain.
    let mut other = TestClient::connect_from(server.addr(), loopback(41)).await;
    assert_eq!(other.link(0, ChannelType::Main).await.error, SpiceError::Ok);
    other.auth(ticket()).await.unwrap();

    // Once one of its handshakes ends, the address may start another.
    drop(held.pop());
    wait_until("the address has a free slot", || {
        server.handle.handshakes_from(greedy) == MAX_HANDSHAKES_PER_PEER - 1
    })
    .await;
    let mut client = TestClient::connect_from(server.addr(), greedy).await;
    assert_eq!(
        client.link(0, ChannelType::Main).await.error,
        SpiceError::Ok
    );
}

/// An address's allowance shrinks as the pool fills, so that holding the
/// last permits costs an address each. `peer_allowance` is tested on its
/// own; this is that the accept path consults it, with the pool it draws
/// on as full as it really is.
#[tokio::test]
async fn a_nearly_full_pool_allows_one_address_fewer_handshakes() {
    // Long, so the silent connections below hold their permits throughout.
    let server = TestServer::start_with_timeouts(HandshakeTimeouts {
        first_stage: Duration::from_secs(30),
        ..HandshakeTimeouts::default()
    })
    .await;

    // Fill all but eight of the pool, one connection per address so that
    // none of them is near its own allowance.
    const LEFT: usize = 8;
    let mut held = Vec::new();
    for n in 0..(MAX_HANDSHAKES - LEFT) as u8 {
        held.push(tcp_from(server.addr(), loopback(64 + n)).await);
    }
    wait_until("the pool is nearly full", || {
        server.handle.handshakes_available() == LEFT
    })
    .await;

    // Now one address is allowed one handshake, not four...
    const { assert!(MAX_HANDSHAKES_PER_PEER > 1) };
    let crowded = loopback(220);
    let _first = tcp_from(server.addr(), crowded).await;
    wait_until("the address has its one handshake", || {
        server.handle.handshakes_from(crowded) == 1
    })
    .await;
    let mut second = tcp_from(server.addr(), crowded).await;
    assert!(
        closed_within(&mut second, PROMPTLY).await,
        "a second connection from one address was served with the pool nearly full"
    );

    // ...though the pool has room, as another address shows.
    let other = loopback(221);
    let _another = tcp_from(server.addr(), other).await;
    wait_until("another address is served", || {
        server.handle.handshakes_from(other) == 1
    })
    .await;
}

#[tokio::test]
async fn a_silent_client_is_closed_by_the_first_stage_limit() {
    let server = TestServer::start_with_timeouts(short_timeouts()).await;
    let started = std::time::Instant::now();
    let mut silent = TcpStream::connect(server.addr()).await.unwrap();
    assert!(
        closed_within(&mut silent, PROMPTLY).await,
        "a client that sent nothing was not closed"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(150),
        "closed before the first stage's limit"
    );
    still_serves(&server).await;
}

#[tokio::test]
async fn a_silent_tls_client_is_closed_by_the_first_stage_limit() {
    let server = TestServer::start_tls_with_timeouts(short_timeouts()).await;
    // TCP only: the TLS handshake never starts.
    let mut silent = TcpStream::connect(server.tls_addr()).await.unwrap();
    assert!(
        closed_within(&mut silent, PROMPTLY).await,
        "a client that sent nothing was not closed"
    );
    wait_until("every handshake permit is free", || {
        server.handle.handshakes_available() == MAX_HANDSHAKES
    })
    .await;
}

#[tokio::test]
async fn a_tls_client_silent_after_the_tls_handshake_is_closed() {
    let server = TestServer::start_tls_with_timeouts(short_timeouts()).await;
    let certificate = server.certificate.clone().unwrap();
    // The TLS handshake completes, then no link message follows.
    let mut silent = TestClient::connect_tls(server.tls_addr(), &certificate).await;
    let started = std::time::Instant::now();
    assert!(
        closed_within(silent.stream_mut(), PROMPTLY).await,
        "a TLS client that sent no link message was not closed"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "closed by a later stage's limit, not the first stage's"
    );
    wait_until("every handshake permit is free", || {
        server.handle.handshakes_available() == MAX_HANDSHAKES
    })
    .await;
}

/// A well-formed main-channel link message, as bytes to tamper with.
fn link_bytes() -> Vec<u8> {
    main_link(capabilities::DEFAULT_COMMON).serialize()
}

/// Send `bytes` raw, optionally half-close, and check the server closes
/// the connection without serving it, then still serves others. `case`
/// says what is wrong with the bytes, for a caller that has more than
/// one.
async fn refused_raw(case: &str, bytes: &[u8], half_close: bool) {
    let server = TestServer::start_with_timeouts(short_timeouts()).await;
    let mut stream = TcpStream::connect(server.addr()).await.unwrap();
    stream.write_all(bytes).await.unwrap();
    if half_close {
        stream.shutdown().await.unwrap();
    }
    assert!(
        closed_within(&mut stream, PROMPTLY).await,
        "the server did not close the connection on {case}"
    );
    assert_eq!(server.handle.session_id(), None, "{case} began a session");
    still_serves(&server).await;
}

#[tokio::test]
async fn bad_magic_is_closed() {
    let mut bytes = link_bytes();
    bytes[..4].copy_from_slice(b"QDER");
    refused_raw("bad magic", &bytes, false).await;
}

#[tokio::test]
async fn a_wrong_major_version_is_closed() {
    let mut bytes = link_bytes();
    bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
    refused_raw("a wrong major version", &bytes, false).await;
}

#[tokio::test]
async fn an_oversized_link_message_is_closed() {
    // Only the header: the declared size is refused before any body.
    let mut bytes = link_bytes();
    bytes[12..16].copy_from_slice(&4097u32.to_le_bytes());
    refused_raw("an oversized link message", &bytes[..16], false).await;
}

#[tokio::test]
async fn a_truncated_link_message_is_closed() {
    let bytes = link_bytes();
    refused_raw("a truncated link message", &bytes[..bytes.len() - 3], true).await;
}

#[tokio::test]
async fn a_second_link_of_a_type_replaces_the_first() {
    let server = TestServer::start().await;
    let (_main, session) = server.open_main().await;
    let mut first = server.open(session, ChannelType::Display).await;
    expect_set_ack(&mut first, DISPLAY_WINDOW).await;
    let mut inputs = server.open(session, ChannelType::Inputs).await;

    let mut second = server.open(session, ChannelType::Display).await;
    expect_set_ack(&mut second, DISPLAY_WINDOW).await;
    first.expect_closed().await;

    // The new display channel stays, and nothing else was disturbed.
    assert_eq!(server.session_id(), session);
    assert!(
        !closed_within(second.stream_mut(), Duration::from_millis(200)).await,
        "the new display channel closed"
    );
    assert!(
        !closed_within(inputs.stream_mut(), Duration::from_millis(200)).await,
        "the inputs channel closed"
    );
}

/// One byte over each channel's client message limit closes that channel.
#[tokio::test]
async fn an_oversized_message_closes_each_channel() {
    let cases = [
        (ChannelType::Display, DisplayOpcode::MAX_CLIENT_BODY),
        (ChannelType::Inputs, InputsOpcode::MAX_CLIENT_BODY),
        (ChannelType::Cursor, CursorOpcode::MAX_CLIENT_BODY),
        (ChannelType::Playback, PlaybackOpcode::MAX_CLIENT_BODY),
        // Last, because closing the main channel ends the session.
        (ChannelType::Main, MainOpcode::MAX_CLIENT_BODY),
    ];
    let server = TestServer::start().await;
    let (main, session) = server.open_main().await;
    let mut main = Some(main);
    for (channel_type, limit) in cases {
        let mut client = match channel_type {
            ChannelType::Main => main.take().unwrap(),
            _ => server.open(session, channel_type).await,
        };
        let mut message = Vec::new();
        MessageHeader {
            message_type: 60000,
            message_size: u32::try_from(limit + 1).unwrap(),
        }
        .write(&mut message)
        .unwrap();
        message.resize(message.len() + limit + 1, 0);
        // The server may close before the body is all written.
        let _ = client.stream_mut().write_all(&message).await;
        let _ = client.stream_mut().flush().await;
        assert!(
            closed_within(client.stream_mut(), WAIT).await,
            "{channel_type:?} stayed open"
        );
    }
    server.wait_for_no_session().await;
}

/// A link message whose capability counts or offset overflow its body
/// is refused. All three fields are 32-bit and sit in the first bytes
/// an unauthenticated peer sends, so a client that claims four billion
/// capability words, or puts them past the end of its own message, must
/// not be taken at its word.
///
/// The bounds are ryll's, in `SpiceLinkMess::parse`, and the three
/// cases do not reach the same one: `u32::MAX` counts are refused by
/// `MAX_CAP_WORDS` (16) before the body length is consulted at all,
/// while only `caps_offset` reaches the check against the body's
/// extent. So this pins that andris closes the connection on each of
/// the three rather than serving it -- not that each is refused for
/// being past the end.
#[tokio::test]
async fn an_overflowing_capability_count_or_offset_is_closed() {
    // The 16-byte header, then the body's fixed fields: the connection
    // id (4 bytes), the channel type and id (1 each), and then the two
    // counts and the offset, four bytes each.
    const NUM_COMMON_CAPS_AT: usize = 16 + 4 + 1 + 1;
    // Those offsets are derived by hand from `SpiceLinkMess`'s layout
    // in ryll, a pinned dependency this repository does not own, so
    // each field is read before it is overwritten. Without that, a
    // layout change would leave this test patching some other field:
    // the connection would still be refused, for an unrelated reason,
    // and all three cases would still pass under names that no longer
    // describe what they send. `main_link` carries one capability word
    // per set and ryll writes the words immediately after the fixed
    // fields, which is what the length and the offset of 18 say.
    assert_eq!(
        link_bytes().len(),
        16 + 18 + 8,
        "the link message is not a header, 18 bytes of fixed fields and \
         two capability words: SpiceLinkMess's layout moved"
    );
    for (field, at, before) in [
        ("num_common_caps", NUM_COMMON_CAPS_AT, 1u32),
        ("num_channel_caps", NUM_COMMON_CAPS_AT + 4, 1),
        ("caps_offset", NUM_COMMON_CAPS_AT + 8, 18),
    ] {
        let mut bytes = link_bytes();
        assert_eq!(
            u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()),
            before,
            "byte {at} is not {field}: SpiceLinkMess's layout moved"
        );
        bytes[at..at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        refused_raw(&format!("an overflowing {field}"), &bytes, false).await;
    }
}
