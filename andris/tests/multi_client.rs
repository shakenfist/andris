//! More than one client on one desktop: two clients holding it at once
//! and each seeing the same change, which client gives up its slot when
//! every slot is taken, and that a shutdown still finishes while a
//! client is being told goodbye. Against an in-process andris on the
//! synthetic platform.
//!
//! The registry's own semantics -- which session a secondary channel
//! attaches to, and what a channel naming a session that has ended is
//! told -- are in `link.rs`, beside the rest of the linking tests.

// Test helpers, where a failed unwrap is a failed test. clippy's
// allow-unwrap-in-tests covers only #[test] functions themselves.
#![allow(clippy::unwrap_used)]

mod support;

use std::net::IpAddr;
use std::time::Duration;

use andris::platform::Frame;
use shakenfist_spice_protocol::constants::image_compression;
use shakenfist_spice_protocol::messages::{Disconnecting, Notify, Ping, Pong, WireType};
use shakenfist_spice_protocol::{
    ChannelType, NotifySeverity, SpiceError, SpiceVisibility, capabilities, main_client,
    main_server,
};

use support::display::{Screen, body, expect_frame, rgba, start};
use support::{TestClient, TestServer, WAIT, loopback, wait_until};

/// How long to wait before concluding a client is being sent nothing.
const QUIET: Duration = Duration::from_millis(300);

/// Read a main channel's opening `INIT` and `PING`, and return the ping
/// so that a test can answer it.
async fn opening_ping(main: &mut TestClient) -> Ping {
    let init = main.recv().await;
    assert_eq!(init.header.message_type, main_server::INIT);
    let message = main.recv().await;
    assert_eq!(message.header.message_type, main_server::PING);
    Ping::decode(message.payload()).unwrap()
}

/// Answer `ping`, which is a message on one of the session's channels
/// and so records that the client was heard from.
async fn pong(main: &mut TestClient, ping: &Ping) {
    let pong = Pong {
        id: ping.id,
        timestamp: ping.timestamp,
    };
    main.send(main_client::PONG, &body(&pong)).await;
}

/// Read the farewell a client that has given up its slot is sent on its
/// main channel: a `NOTIFY` naming the address (not the port) that took
/// the slot, then `DISCONNECTING` with reason `OK`. This is the farewell
/// a replaced client has always had, which `main_channel.rs` asserts for
/// the one-client case; eviction is meant to reuse it rather than invent
/// a second way of saying goodbye.
async fn expect_farewell(main: &mut TestClient, by: IpAddr) {
    let message = main.recv().await;
    assert_eq!(message.header.message_type, main_server::NOTIFY);
    let notify = Notify::decode(message.payload()).unwrap();
    assert_eq!(notify.severity_kind(), NotifySeverity::Warn);
    assert_eq!(notify.visibility_kind(), Some(SpiceVisibility::High));
    assert_eq!(
        notify.message_text(),
        format!("another client ({by}) took over this session")
    );

    let message = main.recv().await;
    assert_eq!(message.header.message_type, main_server::DISCONNECTING);
    let disconnecting = Disconnecting::decode(message.payload()).unwrap();
    assert_eq!(disconnecting.reason_kind(), SpiceError::Ok);
}

/// Whether `screen` shows exactly `frame`: the answer rather than the
/// assertion [`Screen::assert_shows`] makes, so that a test can wait for
/// a change to arrive instead of failing on the first frame that does
/// not complete it.
fn shows(screen: &Screen, frame: &Frame) -> bool {
    if (screen.width, screen.height) != (frame.width(), frame.height()) {
        return false;
    }
    (0..frame.height()).all(|y| {
        let row = rgba(frame.row(y).unwrap());
        let at = y as usize * screen.width as usize * 4;
        screen.rgba[at..at + row.len()] == row[..]
    })
}

/// Read frames until `screen` shows the desktop as it is now, and return
/// how many were read. Frames are read until the screen matches rather
/// than counted up front, because the scrub can start a frame of its own
/// at any time and that is not what these tests are about; the count is
/// returned so that a caller can tell a change that arrived from a screen
/// that already matched.
async fn expect_the_desktop(
    server: &TestServer,
    client: &mut TestClient,
    screen: &mut Screen,
) -> usize {
    let desktop = server.platform.desktop().unwrap();
    let mut frames = 0;
    while !shows(screen, &desktop) {
        expect_frame(client, screen).await;
        frames += 1;
    }
    frames
}

/// Two clients hold the desktop at once, each with its own main and
/// display channel, and one change to the desktop reaches both of them.
/// This is the point of the whole exercise: the server captures once and
/// every display channel has its own pending damage, so neither client
/// can take the other's change away from it.
#[tokio::test]
async fn two_clients_each_see_one_desktop_change() {
    let server = TestServer::start_with_max_clients(2).await;
    let (_first_main, first) = server.open_new_main().await;
    let mut first_display = server
        .open_with_caps(first, ChannelType::Display, capabilities::DEFAULT_DISPLAY)
        .await;
    let (_second_main, second) = server.open_new_main().await;
    let mut second_display = server
        .open_with_caps(second, ChannelType::Display, capabilities::DEFAULT_DISPLAY)
        .await;
    assert_ne!(first, second);
    assert_eq!(
        server.live_ids(),
        vec![first, second],
        "both clients hold the desktop"
    );

    let mut first_screen = start(&server, &mut first_display, image_compression::AUTO_GLZ).await;
    let mut second_screen = start(&server, &mut second_display, image_compression::AUTO_GLZ).await;

    // One change to the desktop, which both clients must be shown.
    let before = server.platform.square_x().unwrap();
    server.platform.advance().unwrap();
    assert_ne!(
        server.platform.square_x().unwrap(),
        before,
        "the desktop did not change"
    );

    // Each client is sent the change, rather than one of them being sent
    // nothing because the other took the damage first.
    let first_frames = expect_the_desktop(&server, &mut first_display, &mut first_screen).await;
    let second_frames = expect_the_desktop(&server, &mut second_display, &mut second_screen).await;
    assert!(first_frames > 0, "the first client was sent no frame");
    assert!(second_frames > 0, "the second client was sent no frame");
    assert_eq!(
        server.live_ids(),
        vec![first, second],
        "serving both clients cost one of them its session"
    );
}

/// At capacity it is the client that has been quiet longest that gives up
/// its slot, not the oldest and not the newest, and it is told why. The
/// quietest client here is the one that began second, so an eviction that
/// went by connection order would pick the wrong one: this is the failure
/// that matters, because evicting a client in use is visible to its user
/// where evicting an abandoned one is not.
#[tokio::test]
async fn at_capacity_the_quietest_client_is_evicted() {
    let server = TestServer::start_with_max_clients(2).await;
    let (mut chatty_main, chatty) = server.open_new_main().await;
    let (mut quiet_main, quiet) = server.open_new_main().await;
    let chatty_session = server.live_session(chatty);
    let quiet_session = server.live_session(quiet);

    // Both clients read their opening messages; only one answers the
    // ping, which is all it takes to be the client heard from more
    // recently. Before it does, the older session is the quieter of the
    // two, so the wait below is for the order to reverse.
    let ping = opening_ping(&mut chatty_main).await;
    opening_ping(&mut quiet_main).await;
    assert!(
        chatty_session.quiet_for() > quiet_session.quiet_for(),
        "the older session was not the quieter before any traffic"
    );
    pong(&mut chatty_main, &ping).await;
    wait_until("the chatty client's pong is heard", || {
        chatty_session.quiet_for() < quiet_session.quiet_for()
    })
    .await;

    // A third client, from an address of its own so that the farewell
    // can be checked to name it.
    let newest_peer = loopback(9);
    let (_newest_main, newest) = server.open_new_main_from(newest_peer).await;

    expect_farewell(&mut quiet_main, newest_peer).await;
    assert_eq!(
        server.live_ids(),
        vec![chatty, newest],
        "the quietest client's slot went to the new one"
    );
    assert!(quiet_session.is_replaced());
    assert_eq!(
        quiet_session.replaced_by().map(|peer| peer.ip()),
        Some(newest_peer)
    );
    assert!(
        !chatty_session.is_replaced(),
        "the client that was heard from lost its slot"
    );
    assert!(
        chatty_main.recv_within(QUIET).await.is_none(),
        "the client that kept its slot was told something"
    );
}

/// With one slot, a second client still takes the desktop from the
/// first, which is what andris has always done: the farewell, the other
/// channels closing, and the session ending once the replaced client
/// closes its main channel. Eviction is meant to be that path with a cap
/// of one, not a second path beside it.
#[tokio::test]
async fn one_slot_still_means_a_second_client_replaces_the_first() {
    let server = TestServer::start_with_max_clients(1).await;
    let (mut old_main, old) = server.open_new_main().await;
    opening_ping(&mut old_main).await;
    let mut old_inputs = server.open(old, ChannelType::Inputs).await;
    let old_session = server.live_session(old);

    let (_new_main, new) = server.open_new_main().await;
    assert_ne!(new, old);
    expect_farewell(&mut old_main, loopback(1)).await;
    old_inputs.expect_closed().await;
    assert_eq!(
        server.live_ids(),
        vec![new],
        "the new client is the only one"
    );

    drop(old_main);
    wait_until("the replaced session ends", || old_session.is_cancelled()).await;
    assert_eq!(server.live_ids(), vec![new]);
}

/// A shutdown finishes with two clients served and a third still being
/// told goodbye. The registry keeps the live sessions and the ones saying
/// goodbye apart, so a shutdown that drained only one of the two would
/// leave a channel task running and hang the wait for it.
#[tokio::test]
async fn a_shutdown_with_a_farewell_in_flight_finishes() {
    let mut server = TestServer::start_with_max_clients(2).await;
    let (mut evicted_main, evicted) = server.open_new_main().await;
    opening_ping(&mut evicted_main).await;
    let _evicted_inputs = server.open(evicted, ChannelType::Inputs).await;
    let (_second_main, second) = server.open_new_main().await;
    let evicted_session = server.live_session(evicted);

    // Neither client has said anything, so the one that began first is
    // the one that has been quiet longest, and the one evicted.
    let (_third_main, third) = server.open_new_main().await;
    assert_eq!(server.live_ids(), vec![second, third]);
    assert!(evicted_session.is_replaced());

    // The evicted client keeps its main channel open, so its farewell is
    // still in flight: the session is neither live nor gone.
    expect_farewell(&mut evicted_main, loopback(1)).await;
    assert!(!evicted_session.is_cancelled());

    assert!(
        server.handle.stop(WAIT).await,
        "the shutdown did not finish"
    );
    assert!(
        evicted_session.is_cancelled(),
        "the shutdown left the session that was saying goodbye"
    );
    assert!(server.live_ids().is_empty());
}
