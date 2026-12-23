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

use andris::platform::{Button, InputEvent};
use shakenfist_spice_protocol::constants::mouse_button_id;
use shakenfist_spice_protocol::messages::{
    InputsInit, MouseButton, MousePosition, ReceiveBuffer, WireType,
};
use shakenfist_spice_protocol::{ChannelType, inputs_client, inputs_server, main_server};
use tokio::io::AsyncReadExt;

use support::display::body;
use support::input::{key, send_key, wait_for_events};
use support::{Captured, TestClient, TestServer, WAIT, opening_ping, pong, wait_until};

/// The deadline these tests give a session: an order of magnitude above
/// the rig's scheduling noise on a loaded host, and well under [`WAIT`],
/// so that surviving [`DEADLINES`] of them is still a bounded wait.
const DEADLINE: Duration = Duration::from_secs(1);

/// How many deadlines a client that is heard from must survive.
const DEADLINES: u32 = 5;

/// The deadline [`traffic_on_a_secondary_channel_keeps_the_session`]
/// gives a session, which has to be far longer than [`DEADLINE`].
///
/// Nothing in a secondary channel's handshake refreshes the session's
/// measure: `session.heard()` is reached only once the channel has been
/// linked, its ticket read and its session looked up, and the lookup is
/// what refuses a session that has already gone. So the whole open has
/// to fit inside one deadline, and in a debug build the open is
/// dominated by the RSA key generated for the link reply.
///
/// That open was measured at 174-516ms on an idle host, and the
/// refusals separate cleanly on it: with a 1s deadline, every open
/// slower than 1s was refused and every open faster than it was served.
/// Five seconds covers every open seen at the load this suite actually
/// runs under -- the whole file 40 times over in sequence, and eight
/// copies of it at once on a 16-core host, were clean, where the 1s
/// deadline failed 5 of those 24 concurrent runs.
///
/// It is a margin, not a guarantee: 24 copies at once have produced a
/// single open of 5.4s, which this deadline still loses. No fixed
/// deadline survives arbitrary load, so the rig reports an open's
/// duration and whether a session was left when it refuses, and that
/// report is what a future failure here should be read against.
const OPEN_DEADLINE: Duration = Duration::from_secs(5);

/// How many of [`OPEN_DEADLINE`] the secondary-channel test survives.
/// Fewer than [`DEADLINES`], because each one is five times as long and
/// the point is made by outliving the deadline more than once.
const OPEN_DEADLINES: u32 = 2;

/// How often a client that means to keep its session says something.
///
/// A tenth of [`DEADLINE`], so that the session is at risk only once a
/// single send is late by nine times this gap, and a fiftieth of
/// [`OPEN_DEADLINE`], where the margin is wider still. The deadline is
/// measured
/// from the last message, not across a run of them, so what matters is
/// the longest gap between two sends rather than how many were slow:
/// one stalled sleep is enough if it stalls for long enough, and this
/// host has been seen at four times its core count.
const CADENCE: Duration = Duration::from_millis(100);

/// How long a test that measures silence stays silent for: long enough
/// that the measure cannot be read as scheduling noise, and well under
/// [`DEADLINE`].
const QUIET: Duration = Duration::from_millis(200);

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
    let ping = opening_ping(&mut main).await;
    // Answered before anything is read about the session, and sent
    // before each check below rather than after it: the deadline is
    // already running, and a read that lost the race to it would fail
    // as a panic instead of the bounded wait this module promises.
    pong(&mut main, &ping).await;
    let session = server.live_session(id);

    let started = Instant::now();
    let mut answers = 1;
    while started.elapsed() < DEADLINE * DEADLINES {
        pong(&mut main, &ping).await;
        answers += 1;
        assert_eq!(
            server.live_ids(),
            vec![id],
            "the session ended after {answers} answered pings, {:?} in",
            started.elapsed()
        );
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
///
/// The one `PONG` is not what keeps the session: it starts the measure
/// afresh before the inputs channel is opened. That open still has to
/// finish inside a single deadline, because nothing within it refreshes
/// the measure, which is why this test runs against [`OPEN_DEADLINE`]
/// rather than [`DEADLINE`]. Everything the session survives after that
/// is driven by the inputs channel alone.
#[tokio::test]
async fn traffic_on_a_secondary_channel_keeps_the_session() {
    let server = TestServer::start_with_client_timeout(OPEN_DEADLINE).await;
    let (mut main, id) = server.open_main().await;
    let ping = opening_ping(&mut main).await;
    pong(&mut main, &ping).await;
    let session = server.live_session(id);
    // From here the main channel is read no further and answered no
    // further: the inputs channel is the only one this client speaks on.
    let mut inputs = server.open(id, ChannelType::Inputs).await;

    let position = MousePosition {
        x: 1,
        y: 1,
        buttons_state: 0,
        display_id: 0,
    };
    let started = Instant::now();
    let mut sent = 0;
    while started.elapsed() < OPEN_DEADLINE * OPEN_DEADLINES {
        inputs
            .send(inputs_client::MOUSE_POSITION, &body(&position))
            .await;
        sent += 1;
        assert_eq!(
            server.live_ids(),
            vec![id],
            "the session ended after {sent} pointer positions, {:?} in",
            started.elapsed()
        );
        tokio::time::sleep(CADENCE).await;
    }

    assert_eq!(
        server.live_ids(),
        vec![id],
        "the session ended although its inputs channel was busy"
    );
    assert_eq!(session.timed_out(), None);
}

/// Linking a channel is the client talking, so it counts as the client
/// being heard from. Only messages on a channel already linked reach the
/// session's measure otherwise, so a client opening its display, cursor,
/// inputs and playback channels -- which is where a debug build spends
/// its time, generating an RSA key for each -- would be measured as
/// quiet throughout, and could lose its session mid-link.
///
/// Asserted as a fall in the measure rather than against a deadline, so
/// that the test says the same thing however slow the link was.
#[tokio::test]
async fn linking_a_channel_counts_as_being_heard_from() {
    let server = TestServer::start().await;
    let (mut main, id) = server.open_main().await;
    let session = server.live_session(id);
    opening_ping(&mut main).await;

    tokio::time::sleep(QUIET).await;
    let before = session.quiet_for();
    assert!(
        before >= QUIET,
        "the session was quiet for {before:?}, less than the {QUIET:?} nothing was sent in"
    );
    let _inputs = server.open(id, ChannelType::Inputs).await;

    let after = session.quiet_for();
    assert!(
        after < before,
        "linking a channel did not count as the client being heard from: quiet for {before:?}, \
         and {after:?} once the inputs channel was linked"
    );
}

/// The slot a timed-out session held is free for the next client, which
/// is the point of the deadline: not that the session goes, but that
/// somebody else can have the desktop. The deadline rig holds one client,
/// so the client arriving here is served only if the quiet one really has
/// let go -- and it takes the slot rather than replacing anyone, which is
/// read off the two sessions: the old one ended by its deadline and was
/// never replaced, and the new one has not been.
#[tokio::test(flavor = "current_thread")]
async fn the_slot_a_timed_out_session_held_is_free() {
    let server = TestServer::start_with_client_timeout(DEADLINE).await;
    let (mut quiet, quiet_id) = server.open_main().await;
    let quiet_session = server.live_session(quiet_id);
    opening_ping(&mut quiet).await;
    wait_until("the quiet client's session ends", || {
        server.live_ids().is_empty()
    })
    .await;

    let (mut arriving, id) = server.open_new_main().await;
    let ping = opening_ping(&mut arriving).await;
    pong(&mut arriving, &ping).await;
    let session = server.live_session(id);

    assert_eq!(
        server.live_ids(),
        vec![id],
        "the client that arrived after the deadline was not served"
    );
    assert!(
        quiet_session.timed_out().is_some(),
        "the quiet session ended without its deadline"
    );
    assert!(
        !quiet_session.is_replaced(),
        "the arriving client replaced a session instead of taking a free slot"
    );
    assert_eq!(session.timed_out(), None);
    assert!(!session.is_replaced());
}

/// An inputs channel on `session`, with its `INIT` read.
async fn open_inputs(server: &TestServer, session: u32) -> TestClient {
    let mut inputs = server.open(session, ChannelType::Inputs).await;
    let message = inputs.recv().await;
    assert_eq!(message.header.message_type, inputs_server::INIT);
    InputsInit::decode(message.payload()).unwrap();
    inputs
}

/// A session that ends because its client went quiet ends by being
/// cancelled, with nothing to replace it, which is not the path an
/// eviction takes; the desktop is still owed the key and button the
/// client was holding when it fell silent. Against [`OPEN_DEADLINE`]
/// because the client opens a channel after its last pong, and that open
/// has to fit inside one deadline.
#[tokio::test]
async fn a_timed_out_clients_held_keys_and_buttons_are_released() {
    let server = TestServer::start_with_client_timeout(OPEN_DEADLINE).await;
    let (mut main, id) = server.open_main().await;
    let ping = opening_ping(&mut main).await;
    pong(&mut main, &ping).await;
    let session = server.live_session(id);
    let mut inputs = open_inputs(&server, id).await;

    send_key(&mut inputs, inputs_client::KEY_DOWN, 0x4BE0).await;
    let mut press = Vec::new();
    MouseButton {
        button: mouse_button_id::RIGHT,
        buttons_state: 0,
    }
    .write(&mut press);
    inputs.send(inputs_client::MOUSE_PRESS, &press).await;
    let held = wait_for_events(&server, |events| events.len() >= 2).await;
    assert_eq!(
        held,
        vec![
            key(105, true),
            InputEvent::Button {
                button: Button::Right,
                pressed: true
            }
        ]
    );

    wait_until("the silent client's session ends", || {
        server.live_ids().is_empty()
    })
    .await;
    assert!(
        session.timed_out().is_some(),
        "the session was not timed out"
    );
    assert!(
        !session.is_replaced(),
        "the session was replaced, not timed out"
    );
    let released = wait_for_events(&server, |events| events.len() >= 2).await;
    assert_eq!(
        released,
        vec![
            key(105, false),
            InputEvent::Button {
                button: Button::Right,
                pressed: false
            }
        ],
        "the timed-out client's key and button were left held"
    );
}

/// One quiet client times out while another, on the same desktop, goes
/// on being served: the deadline is each session's own, and ending one
/// leaves the rest alone. The survivor is shown usable by what it does
/// after the other has gone -- a key it presses on its inputs channel
/// reaches the desktop -- not only by still being listed.
///
/// The survivor keeps its session by answering its ping, as in
/// [`a_client_that_keeps_answering_keeps_its_session`], and the
/// deadline is [`OPEN_DEADLINE`] because it opens a channel too.
#[tokio::test]
async fn one_session_timing_out_leaves_another_live_and_usable() {
    let server = TestServer::start_with_max_clients_and_timeout(2, OPEN_DEADLINE).await;
    let (mut quiet_main, quiet) = server.open_new_main().await;
    let (mut live_main, live) = server.open_new_main().await;
    let quiet_session = server.live_session(quiet);
    let live_session = server.live_session(live);
    assert_eq!(
        server.live_ids(),
        vec![quiet, live],
        "the rig did not hold two clients"
    );
    opening_ping(&mut quiet_main).await;
    let ping = opening_ping(&mut live_main).await;
    pong(&mut live_main, &ping).await;
    let mut live_inputs = open_inputs(&server, live).await;

    tokio::time::timeout(WAIT, async {
        while server.live_ids().contains(&quiet) {
            pong(&mut live_main, &ping).await;
            tokio::time::sleep(CADENCE).await;
        }
    })
    .await
    .expect("the quiet client's session did not end");

    assert_eq!(
        server.live_ids(),
        vec![live],
        "the session that kept answering ended with the quiet one"
    );
    assert!(quiet_session.timed_out().is_some());
    assert_eq!(live_session.timed_out(), None);
    send_key(&mut live_inputs, inputs_client::KEY_DOWN, 0x1E).await;
    send_key(&mut live_inputs, inputs_client::KEY_UP, 0x1E | 0x80).await;
    assert_eq!(
        wait_for_events(&server, |events| events.len() >= 2).await,
        vec![key(30, true), key(30, false)],
        "the surviving client could not type"
    );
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
