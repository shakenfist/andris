//! The deadline a session is held to: a client andris has not heard
//! from within `--client-timeout` loses its session, silently, while one
//! that is heard from on any of its channels keeps it. Against an
//! in-process andris on the synthetic platform.
//!
//! The rig talks to a real server over real sockets, so time cannot be
//! paused here: these tests run against a deadline of [`DEADLINE`], and
//! every assertion that waits is bounded by [`WAIT`], so a loaded host
//! makes them slower rather than red.

// Test helpers, where a failed unwrap is a failed test. clippy's
// allow-unwrap-in-tests covers only #[test] functions themselves.
#![allow(clippy::unwrap_used)]

mod support;

use std::time::{Duration, Instant};

use shakenfist_spice_protocol::messages::{MousePosition, ReceiveBuffer};
use shakenfist_spice_protocol::{ChannelType, inputs_client, main_server};
use tokio::io::AsyncReadExt;

use support::display::body;
use support::{Captured, TestClient, TestServer, WAIT, opening_ping, pong, wait_until};

/// The deadline these tests give a session: an order of magnitude above
/// the rig's scheduling noise on a loaded host, and well under [`WAIT`],
/// so that surviving [`DEADLINES`] of them is still a bounded wait.
const DEADLINE: Duration = Duration::from_secs(1);

/// How many deadlines a client that is heard from must survive.
const DEADLINES: u32 = 5;

/// How often a client that means to keep its session says something.
///
/// A tenth of the deadline, so that the session is at risk only once a
/// single send is late by nine times this gap. The deadline is measured
/// from the last message, not across a run of them, so what matters is
/// the longest gap between two sends rather than how many were slow:
/// one stalled sleep is enough if it stalls for long enough, and this
/// host has been seen at four times its core count.
const CADENCE: Duration = Duration::from_millis(100);

/// The largest message body these tests accept, as the rig's clients do.
const MAX_BODY: usize = 16 * 1024 * 1024;

/// Read everything the server sends on `main` until it closes the
/// channel, and return the message types in the order they arrived.
///
/// Written out rather than built on [`TestClient::recv_within`] because
/// the close is the expected end here, not a failure, and because what
/// matters is which messages arrived before it: a test that only waited
/// for a quiet period would pass for a server that said goodbye late.
async fn message_types_until_closed(main: &mut TestClient) -> Vec<u16> {
    let mut buf = ReceiveBuffer::new();
    let mut types = Vec::new();
    tokio::time::timeout(WAIT, async {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            while let Some(message) = buf.take_message(MAX_BODY).unwrap() {
                types.push(message.header.message_type);
            }
            match AsyncReadExt::read(main.stream_mut(), &mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(read) => buf.extend_from_slice(&chunk[..read]),
            }
        }
    })
    .await
    .expect("the server did not close the main channel");
    types
}

/// The milliseconds `line` reports a timed-out session had been quiet
/// for.
fn timed_out_quiet_for_ms(line: &str) -> u64 {
    let (_, rest) = line
        .split_once("timed_out_quiet_for_ms=")
        .unwrap_or_else(|| panic!("the summary line does not say how long it was quiet: {line}"));
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits
        .parse()
        .unwrap_or_else(|_| panic!("the quiet time is not a number of milliseconds: {line}"))
}

/// A client that reads its opening messages and then says nothing loses
/// its session: the slot is free, and its socket is closed, so a client
/// that was only sleeping finds out as soon as it looks.
#[tokio::test]
async fn a_client_that_says_nothing_loses_its_session() {
    let server = TestServer::start_with_client_timeout(DEADLINE).await;
    let (mut main, id) = server.open_main().await;
    let session = server.live_session(id);
    opening_ping(&mut main).await;

    wait_until("the quiet client's session ends", || {
        server.live_ids().is_empty()
    })
    .await;
    main.expect_closed().await;
    assert!(
        session.timed_out().is_some(),
        "the session ended without being recorded as having gone quiet"
    );
    assert!(
        !session.is_replaced(),
        "the session ended as though another client had taken it"
    );
}

/// The client is told nothing before its socket closes: no `NOTIFY` and
/// no `DISCONNECTING`. A farewell would put a client into the state in
/// which it stays away, and the laptop that slept must reconnect when it
/// wakes, which is the whole point of freeing its slot.
#[tokio::test]
async fn a_timed_out_client_is_told_nothing_before_the_close() {
    let server = TestServer::start_with_client_timeout(DEADLINE).await;
    let (mut main, _id) = server.open_main().await;
    opening_ping(&mut main).await;

    let sent = message_types_until_closed(&mut main).await;
    assert!(
        !sent.contains(&main_server::NOTIFY),
        "the timed-out client was sent a NOTIFY: {sent:?}"
    );
    assert!(
        !sent.contains(&main_server::DISCONNECTING),
        "the timed-out client was sent a DISCONNECTING: {sent:?}"
    );
    assert!(
        sent.is_empty(),
        "the timed-out client was sent {sent:?} before its channel closed"
    );
    assert!(server.live_ids().is_empty(), "the session did not end");
}

/// A client that keeps answering its ping keeps its session, for five
/// deadlines together. It answers the one ping it is sent over and over
/// rather than waiting for more: the ping interval is thirty seconds, so
/// a client cannot be kept alive here by pings andris will not send
/// inside the test's life -- it has to keep speaking.
#[tokio::test]
async fn a_client_that_keeps_answering_keeps_its_session() {
    let server = TestServer::start_with_client_timeout(DEADLINE).await;
    let (mut main, id) = server.open_main().await;
    let session = server.live_session(id);
    let ping = opening_ping(&mut main).await;

    let started = Instant::now();
    let mut answers = 0;
    while started.elapsed() < DEADLINE * DEADLINES {
        assert_eq!(
            server.live_ids(),
            vec![id],
            "the session ended after {answers} answered pings, {:?} in",
            started.elapsed()
        );
        pong(&mut main, &ping).await;
        answers += 1;
        tokio::time::sleep(CADENCE).await;
    }

    assert_eq!(
        server.live_ids(),
        vec![id],
        "the session ended within five deadlines of being answered"
    );
    assert_eq!(session.timed_out(), None);
}

/// A client whose only traffic is on a secondary channel keeps its
/// session too. The deadline is measured on any message on any channel
/// of the session, so a user working the keyboard and mouse with nothing
/// changing on the main channel is never a candidate, and the pointer
/// positions below are not even acted on every time: being read at all
/// is what counts.
#[tokio::test]
async fn traffic_on_a_secondary_channel_keeps_the_session() {
    let server = TestServer::start_with_client_timeout(DEADLINE).await;
    let (mut main, id) = server.open_main().await;
    let session = server.live_session(id);
    let mut inputs = server.open(id, ChannelType::Inputs).await;
    // Read what the main channel opens with, and answer none of it: the
    // inputs channel is the only one this client speaks on.
    opening_ping(&mut main).await;

    let position = MousePosition {
        x: 1,
        y: 1,
        buttons_state: 0,
        display_id: 0,
    };
    let started = Instant::now();
    let mut sent = 0;
    while started.elapsed() < DEADLINE * DEADLINES {
        assert_eq!(
            server.live_ids(),
            vec![id],
            "the session ended after {sent} pointer positions, {:?} in",
            started.elapsed()
        );
        inputs
            .send(inputs_client::MOUSE_POSITION, &body(&position))
            .await;
        sent += 1;
        tokio::time::sleep(CADENCE).await;
    }

    assert_eq!(
        server.live_ids(),
        vec![id],
        "the session ended although its inputs channel was busy"
    );
    assert_eq!(session.timed_out(), None);
}

/// With no deadline configured, a silent client holds its session for as
/// long as it likes: the deadline is something an operator turns on, and
/// the rig leaves it off so that the rest of the suite proves what it
/// always proved.
#[tokio::test]
async fn without_a_deadline_a_silent_client_keeps_its_session() {
    let server = TestServer::start().await;
    let (mut main, id) = server.open_main().await;
    let session = server.live_session(id);
    opening_ping(&mut main).await;

    tokio::time::sleep(DEADLINE * DEADLINES).await;

    assert_eq!(
        server.live_ids(),
        vec![id],
        "a server with no deadline ended a quiet client's session"
    );
    assert_eq!(session.timed_out(), None);
}

/// The session summary says how long the session had been quiet, so that
/// an operator reading the log can tell a session that was dropped for
/// silence from one that ended any other way. On the test's own thread,
/// so that the server's tasks log into `logs`.
#[tokio::test(flavor = "current_thread")]
async fn the_session_summary_says_how_long_it_was_quiet() {
    let (logs, _guard) = Captured::start(tracing::Level::INFO);
    let server = TestServer::start_with_client_timeout(DEADLINE).await;
    let (mut main, _id) = server.open_main().await;
    opening_ping(&mut main).await;

    wait_until("the quiet client's session ends", || {
        server.live_ids().is_empty()
    })
    .await;
    // The summary is logged as the main channel's task ends, which is
    // after the session has left the registry.
    wait_until("the session summary is logged", || {
        logs.text().contains("session ends after")
    })
    .await;

    let text = logs.text();
    let summaries: Vec<&str> = text
        .lines()
        .filter(|line| line.contains("session ends after"))
        .collect();
    assert_eq!(summaries.len(), 1, "{text}");
    let quiet_for = timed_out_quiet_for_ms(summaries[0]);
    assert!(
        quiet_for >= DEADLINE.as_millis() as u64,
        "the session is reported as quiet for {quiet_for} ms, under its deadline: {}",
        summaries[0]
    );
}
