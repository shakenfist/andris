//! More than one client on one desktop: two clients holding it at once
//! and each seeing the same change, which client gives up its slot when
//! every slot is taken, that a shutdown still finishes while a client is
//! being told goodbye, and what becomes of the one thing two clients
//! cannot both have -- the desktop's size. Against an in-process andris
//! on the synthetic platform.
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

use andris::platform::{DisplayGeometry, Frame, Size};
use shakenfist_spice_protocol::constants::image_compression;
use shakenfist_spice_protocol::constants::vd_agent::VD_AGENT_ANNOUNCE_CAPABILITIES;
use shakenfist_spice_protocol::messages::{Disconnecting, Notify, WireType};
use shakenfist_spice_protocol::{
    ChannelType, NotifySeverity, SpiceError, SpiceVisibility, capabilities, main_server,
};

use support::agent::AgentClient;
use support::display::{Screen, expect_frame, rgba, start};
use support::{TestClient, TestServer, WAIT, loopback, opening_ping, pong, wait_until};

/// How long to wait before concluding a client is being sent nothing.
const QUIET: Duration = Duration::from_millis(300);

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

/// Two clients holding one desktop, each with a main channel speaking
/// the agent protocol and andris's opening announcement already read, so
/// that anything either of them is sent afterwards was sent for a
/// reason. The sessions they began come back with them, in order.
async fn two_agents(server: &TestServer) -> ((AgentClient, u32), (AgentClient, u32)) {
    let (mut first, first_id) = AgentClient::start_new(server, u32::MAX).await;
    let (mut second, second_id) = AgentClient::start_new(server, u32::MAX).await;
    first.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
    second.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
    assert_eq!(
        server.live_ids(),
        vec![first_id, second_id],
        "both clients hold the desktop"
    );
    ((first, first_id), (second, second_id))
}

/// Twice `size` in each direction: a size the desktop certainly does not
/// have, so asking for it is a change rather than a query.
fn doubled(size: Size) -> Size {
    Size {
        width: size.width * 2,
        height: size.height * 2,
    }
}

/// The `NOTIFY` messages read from `agent`'s main channel and not yet
/// taken. A refused resize's `NOTIFY` is sent before the reply that
/// answers the same request, so reading that reply has already read it;
/// taking rather than peeking lets a test tell one request's
/// notification from the next's.
fn notifies(agent: &mut AgentClient) -> Vec<Notify> {
    agent
        .take_others()
        .iter()
        .filter(|message| message.header.message_type == main_server::NOTIFY)
        .map(|message| Notify::decode(message.payload()).unwrap())
        .collect()
}

/// Assert that `who` is sent no `NOTIFY` in [`QUIET`], reading what does
/// arrive rather than concluding from a wait alone.
async fn expect_no_notify(agent: &mut AgentClient, who: &str) {
    agent.expect_quiet_for(QUIET).await;
    let told = notifies(agent);
    assert!(
        told.is_empty(),
        "{who} was sent {} NOTIFY: {told:?}",
        told.len()
    );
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

/// While two clients hold the desktop, a resize that would change its
/// size is refused: the desktop keeps the size it had, the request is
/// answered with an error, and a `NOTIFY` says why. The error reply is
/// eight bytes of numbers and cannot carry a reason, so without the
/// notice a user whose window will not resize has nothing to go on.
///
/// One resize request, because a refusal costs a resize token too and
/// the burst is three: a fourth request within a couple of seconds would
/// be refused by the throttle, which answers with the same error.
#[tokio::test]
async fn a_shared_desktop_refuses_a_resize_and_says_why() {
    let server = TestServer::start_with_max_clients(2).await;
    let ((mut first, _), (_second, _)) = two_agents(&server).await;
    let before = server.platform.size().unwrap();
    let wanted = doubled(before);

    assert!(
        !first.resize(wanted.width, wanted.height).await,
        "the client was told its resize succeeded"
    );
    assert_eq!(
        server.platform.size().unwrap(),
        before,
        "the desktop was resized while two clients held it"
    );

    let told = notifies(&mut first);
    assert_eq!(
        told.len(),
        1,
        "the client that asked was told {} times, not once",
        told.len()
    );
    assert_eq!(told[0].severity_kind(), NotifySeverity::Warn);
    assert_eq!(told[0].visibility_kind(), Some(SpiceVisibility::High));
    let text = told[0].message_text();
    assert!(
        text.contains("2 clients") && text.contains("size is fixed"),
        "the notice does not say the size is fixed while two clients share it: {text}"
    );
}

/// Only the client that asked is told. Nothing happened to the other
/// client's desktop, and a notification about a request it did not make
/// is noise it cannot act on.
///
/// One resize request, to stay well inside the burst of three that the
/// throttle allows, since a throttled refusal sends no `NOTIFY` and
/// would make this pass for the wrong reason.
#[tokio::test]
async fn only_the_client_that_asked_is_told_the_size_is_fixed() {
    let server = TestServer::start_with_max_clients(2).await;
    let ((mut first, _), (mut second, _)) = two_agents(&server).await;
    let wanted = doubled(server.platform.size().unwrap());

    assert!(!first.resize(wanted.width, wanted.height).await);
    assert_eq!(
        notifies(&mut first).len(),
        1,
        "the client that asked was not told"
    );

    expect_no_notify(&mut second, "the client that did not ask").await;
}

/// A client asking for the size the desktop already has is not refused,
/// however many clients hold it. Clients re-send their whole monitors
/// configuration on every window event and on reconnect, so refusing
/// those would tell a client off, repeatedly, for asking for what it
/// already has. This is the case that fails if the rule looks only at
/// how many clients are connected.
///
/// One resize request. An unchanged size is refunded, so it costs no
/// token, but one request is all this needs either way.
#[tokio::test]
async fn two_clients_may_ask_for_the_size_the_desktop_has() {
    let server = TestServer::start_with_max_clients(2).await;
    let ((mut first, _), (mut second, _)) = two_agents(&server).await;
    let size = server.platform.size().unwrap();

    assert!(
        first.resize(size.width, size.height).await,
        "asking for the size the desktop has was refused"
    );
    assert_eq!(server.platform.size().unwrap(), size);
    expect_no_notify(&mut first, "the client that asked for no change").await;
    expect_no_notify(&mut second, "the other client").await;
}

/// The refusal is not permanent. Once the second client has gone, the
/// next resize from the client that is left is applied: nothing restores
/// a departed client's size, so a client re-sending its configuration on
/// a window event or a reconnect is how the operator gets their size
/// back, and it has to work.
///
/// Two resize requests in all, inside the burst of three, so the second
/// one's outcome is the sharing rule's and not the throttle's.
#[tokio::test]
async fn a_resize_is_applied_once_the_second_client_has_gone() {
    let server = TestServer::start_with_max_clients(2).await;
    let ((mut first, first_id), (second, _)) = two_agents(&server).await;
    let before = server.platform.size().unwrap();
    let wanted = doubled(before);

    assert!(
        !first.resize(wanted.width, wanted.height).await,
        "two clients hold the desktop, so this is refused"
    );
    assert_eq!(notifies(&mut first).len(), 1);
    assert_eq!(server.platform.size().unwrap(), before);

    // The second client closes its main channel, which ends its session.
    drop(second);
    wait_until("the second client's session ends", || {
        server.live_ids() == vec![first_id]
    })
    .await;

    assert!(
        first.resize(wanted.width, wanted.height).await,
        "the resize was still refused with one client left"
    );
    assert_eq!(
        server.platform.size().unwrap(),
        wanted,
        "the desktop was not resized for the client that is left"
    );
}

/// A client is told once per spell of being refused, not once per
/// refused request: a window dragged across a shared desktop is a
/// monitors configuration per step, and every one of them is refused, so
/// a notification each would bury whatever else the client has to say.
///
/// Two resize requests, inside the burst of three, so both are refused
/// for the sharing rule and neither for arriving too fast -- a throttled
/// refusal is silent as well, and would make this pass for the wrong
/// reason.
#[tokio::test]
async fn a_second_refused_resize_is_silent() {
    let server = TestServer::start_with_max_clients(2).await;
    let ((mut first, _), (_second, _)) = two_agents(&server).await;
    let before = server.platform.size().unwrap();
    let wanted = doubled(before);

    assert!(!first.resize(wanted.width, wanted.height).await);
    assert_eq!(
        notifies(&mut first).len(),
        1,
        "the first refusal was not notified"
    );

    assert!(!first.resize(wanted.width + 8, wanted.height).await);
    assert_eq!(
        server.platform.size().unwrap(),
        before,
        "the desktop was resized while two clients held it"
    );
    expect_no_notify(&mut first, "a client that has already been told").await;
}
