//! More than one client on one desktop: two clients holding it at once
//! and each seeing the same change, which client gives up its slot when
//! every slot is taken, that a shutdown still finishes while a client is
//! being told goodbye, and what becomes of the three things two clients
//! cannot both have -- the desktop's size, its clipboard and its lock
//! keys. Against an in-process andris on the synthetic platform.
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

use andris::config::DEFAULT_MAX_CLIENTS;
use andris::platform::{Button, DisplayGeometry, Frame, LockState, Size};
use shakenfist_spice_protocol::constants::vd_agent::{
    VD_AGENT_ANNOUNCE_CAPABILITIES, VD_AGENT_CLIPBOARD, VD_AGENT_CLIPBOARD_GRAB,
    VD_AGENT_CLIPBOARD_REQUEST, VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
    VD_AGENT_CLIPBOARD_UTF8_TEXT,
};
use shakenfist_spice_protocol::constants::{
    image_compression, keyboard_modifiers, mouse_button_id,
};
use shakenfist_spice_protocol::messages::vd_agent::{
    Clipboard, ClipboardGrab, ClipboardRequest, ClipboardWireType,
};
use shakenfist_spice_protocol::messages::{
    Disconnecting, InputsInit, KeyModifiers, Notify, WireType,
};
use shakenfist_spice_protocol::{
    ChannelType, NotifySeverity, SpiceError, SpiceVisibility, capabilities, inputs_client,
    inputs_server, main_server,
};

use support::agent::{AgentClient, ryll_caps};
use support::display::{Screen, body, expect_frame, rgba, start};
use support::input::{button, key, send_button, send_key, wait_for_events};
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

/// A key and a mouse button held on one desktop are one client's, and
/// the desktop must not keep them down once that client is evicted --
/// while the other client, which is still on it, goes on typing. The
/// one-slot test in `inputs.rs` shows the release when the new client
/// replaces the only one; here the evicted client is one of two, the
/// survivor's own input is the proof that the right session was taken,
/// and the survivor is made the busier so that it is not the one chosen.
#[tokio::test]
async fn evicting_a_client_releases_what_it_holds_and_leaves_the_other_typing() {
    let server = TestServer::start_with_max_clients(2).await;
    let (_quiet_main, quiet) = server.open_new_main().await;
    let (_busy_main, busy) = server.open_new_main().await;
    let quiet_session = server.live_session(quiet);
    let busy_session = server.live_session(busy);
    let (mut quiet_inputs, _) = open_inputs(&server, quiet).await;
    let (mut busy_inputs, _) = open_inputs(&server, busy).await;

    send_key(&mut quiet_inputs, inputs_client::KEY_DOWN, 0x4BE0).await;
    send_button(
        &mut quiet_inputs,
        inputs_client::MOUSE_PRESS,
        mouse_button_id::RIGHT,
    )
    .await;
    let held = wait_for_events(&server, |events| events.len() >= 2).await;
    assert_eq!(held, vec![key(105, true), button(Button::Right, true)]);

    // Sent after the quiet client's, so that the busy session is the one
    // heard from more recently.
    send_key(&mut busy_inputs, inputs_client::KEY_DOWN, 0x1E).await;
    send_key(&mut busy_inputs, inputs_client::KEY_UP, 0x1E | 0x80).await;
    let typed = wait_for_events(&server, |events| events.len() >= 2).await;
    assert_eq!(typed, vec![key(30, true), key(30, false)]);
    assert!(quiet_session.quiet_for() > busy_session.quiet_for());

    let (_newest_main, newest) = server.open_new_main_from(loopback(9)).await;

    let released = wait_for_events(&server, |events| events.len() >= 2).await;
    assert_eq!(
        released,
        vec![key(105, false), button(Button::Right, false)],
        "the evicted client's key and button were not released"
    );
    quiet_inputs.expect_closed().await;
    assert_eq!(server.live_ids(), vec![busy, newest]);
    assert!(!busy_session.is_replaced());

    send_key(&mut busy_inputs, inputs_client::KEY_DOWN, 0x1E).await;
    send_key(&mut busy_inputs, inputs_client::KEY_UP, 0x1E | 0x80).await;
    let typed = wait_for_events(&server, |events| events.len() >= 2).await;
    assert_eq!(
        typed,
        vec![key(30, true), key(30, false)],
        "the client that kept its slot could no longer type"
    );
}

/// The shipped default is three clients, so three live clients and a
/// fourth arriving is what an operator who changed nothing gets. The cap
/// is [`DEFAULT_MAX_CLIENTS`] rather than a number written here, so that
/// moving the default is felt by this test: a lower one would evict
/// while the third client was still arriving, and a higher one would
/// evict nobody for the fourth.
///
/// The quiet client is the second to connect, as in the two-slot test,
/// so that neither the oldest nor the newest is the right answer.
#[tokio::test]
async fn at_the_default_cap_a_fourth_client_evicts_the_quietest_of_three() {
    assert_eq!(
        DEFAULT_MAX_CLIENTS, 3,
        "the test below is written for three"
    );
    let server = TestServer::start_with_max_clients(DEFAULT_MAX_CLIENTS).await;
    let (mut first_main, first) = server.open_new_main().await;
    let (mut quiet_main, quiet) = server.open_new_main().await;
    let (mut third_main, third) = server.open_new_main().await;
    assert_eq!(
        server.live_ids(),
        vec![first, quiet, third],
        "a third client at the default cap cost one of the three its slot"
    );
    let quiet_session = server.live_session(quiet);
    let heard = [server.live_session(first), server.live_session(third)];

    let first_ping = opening_ping(&mut first_main).await;
    opening_ping(&mut quiet_main).await;
    let third_ping = opening_ping(&mut third_main).await;
    pong(&mut first_main, &first_ping).await;
    pong(&mut third_main, &third_ping).await;
    wait_until(
        "both other clients have been heard since the quiet one",
        || {
            heard
                .iter()
                .all(|session| session.quiet_for() < quiet_session.quiet_for())
        },
    )
    .await;

    let fourth_peer = loopback(9);
    let (mut fourth_main, fourth) = server.open_new_main_from(fourth_peer).await;

    expect_farewell(&mut quiet_main, fourth_peer).await;
    assert_eq!(
        server.live_ids(),
        vec![first, third, fourth],
        "the fourth client did not take the quietest client's slot"
    );
    assert!(quiet_session.is_replaced());
    assert!(
        heard.iter().all(|session| !session.is_replaced()),
        "a client that was heard from lost its slot"
    );
    opening_ping(&mut fourth_main).await;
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

/// A clipboard message body, with the selection header ryll's
/// capabilities ask for. The same helper `agent.rs` uses, since both
/// files speak to the same two layouts and these clients announce
/// `CLIPBOARD_SELECTION`.
fn clip<T: ClipboardWireType>(message: &T) -> Vec<u8> {
    let mut out = Vec::new();
    message.write_with(&mut out, true);
    out
}

/// A grab of `CLIPBOARD` offering text, which is what a client sends
/// when its own clipboard has text to share.
fn text_grab() -> ClipboardGrab {
    ClipboardGrab {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        types: vec![VD_AGENT_CLIPBOARD_UTF8_TEXT],
    }
}

/// A request for `CLIPBOARD` as text.
fn text_request() -> ClipboardRequest {
    ClipboardRequest {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
    }
}

/// `text` as `CLIPBOARD` data.
fn text_data(text: &str) -> Clipboard {
    Clipboard {
        selection: VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
        clipboard_type: VD_AGENT_CLIPBOARD_UTF8_TEXT,
        data: text.as_bytes().to_vec(),
    }
}

/// [`two_agents`] with each client's capabilities announced, since
/// andris holds clipboard traffic back until a client has said which of
/// the two clipboard layouts it speaks. The desktop has no text yet, so
/// neither client has been offered anything.
///
/// Each announcement asks for andris's in return, and the reply is read
/// before the next step, so a caller knows the announcement has been
/// handled rather than only sent: a copy on one client and an
/// announcement on another are on separate connections, with no order
/// between them, so a test that copies straight after announcing would
/// otherwise be asserting on a race. Asking for the reply is the sync
/// point rather than [`AgentClient::sync`] because it costs only the
/// agent round trip the test is waiting on, with no resize request that
/// the tests counting those would have to account for.
async fn two_clipboard_agents(server: &TestServer) -> (AgentClient, AgentClient) {
    let ((mut first, _), (mut second, _)) = two_agents(server).await;
    for agent in [&mut first, &mut second] {
        announce_clipboard(agent).await;
    }
    (first, second)
}

/// Announce `agent`'s clipboard capabilities and read andris's
/// announcement back, which is what proves andris has handled them. See
/// [`two_clipboard_agents`].
async fn announce_clipboard(agent: &mut AgentClient) {
    agent
        .send_agent(VD_AGENT_ANNOUNCE_CAPABILITIES, &body(&ryll_caps(1)))
        .await;
    agent.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
}

/// The desktop's text is offered to every client, not to whichever one
/// andris notices first: one capture, one clipboard, and a grab per
/// session. Each client is also answered with the text, so what it is
/// offered is text it can actually paste.
#[tokio::test]
async fn the_desktops_clipboard_text_is_offered_to_both_clients() {
    let server = TestServer::start_with_max_clients(2).await;
    let (mut first, mut second) = two_clipboard_agents(&server).await;
    let copied = "copied on the desktop";

    server.platform.copy_text(Some(copied));
    for (agent, who) in [
        (&mut first, "the first client"),
        (&mut second, "the second client"),
    ] {
        let grab =
            ClipboardGrab::decode_with(&agent.expect(VD_AGENT_CLIPBOARD_GRAB).await, true).unwrap();
        assert_eq!(
            grab.selection, VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD,
            "{who}"
        );
        assert!(
            grab.offers(VD_AGENT_CLIPBOARD_UTF8_TEXT),
            "{who} was offered a clipboard with no text in it"
        );
        agent
            .send_agent(VD_AGENT_CLIPBOARD_REQUEST, &clip(&text_request()))
            .await;
        let data = Clipboard::decode_with(&agent.expect(VD_AGENT_CLIPBOARD).await, true).unwrap();
        assert_eq!(data.clipboard_type, VD_AGENT_CLIPBOARD_UTF8_TEXT, "{who}");
        assert_eq!(
            data.data,
            copied.as_bytes(),
            "{who} was answered with other text"
        );
    }
}

/// The clipboard is read while any client shares it, so the count is
/// per client and not a latch: one of two clients leaving leaves the
/// reading in place for the other, and the second leaving stops it.
#[tokio::test]
async fn the_clipboard_is_read_until_the_last_of_two_clients_goes() {
    let server = TestServer::start_with_max_clients(2).await;
    let (first, mut second) = two_clipboard_agents(&server).await;
    assert_eq!(
        server.platform.clipboard_followers().unwrap(),
        2,
        "each client holds its own share of the clipboard"
    );

    drop(first);
    wait_until("the first client's share of the clipboard to go", || {
        server.platform.clipboard_followers().unwrap() == 1
    })
    .await;

    // The client that stays is still offered what is copied next, which
    // is the reading carrying on rather than the count being right.
    server
        .platform
        .copy_text(Some("copied after the first left"));
    let grab =
        ClipboardGrab::decode_with(&second.expect(VD_AGENT_CLIPBOARD_GRAB).await, true).unwrap();
    assert!(
        grab.offers(VD_AGENT_CLIPBOARD_UTF8_TEXT),
        "the client that stayed was offered a clipboard with no text in it"
    );

    drop(second);
    wait_until("the last client's share of the clipboard to go", || {
        server.platform.clipboard_followers().unwrap() == 0
    })
    .await;
}

/// Send `text` from `client` as its clipboard, the way a client does:
/// grab `CLIPBOARD` offering text, answer the request that comes back,
/// and wait until the desktop holds it.
async fn put_on_the_desktop(server: &TestServer, client: &mut AgentClient, text: &str) {
    client
        .send_agent(VD_AGENT_CLIPBOARD_GRAB, &clip(&text_grab()))
        .await;
    let request =
        ClipboardRequest::decode_with(&client.expect(VD_AGENT_CLIPBOARD_REQUEST).await, true)
            .unwrap();
    assert_eq!(request.selection, VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD);
    assert_eq!(request.clipboard_type, VD_AGENT_CLIPBOARD_UTF8_TEXT);
    client
        .send_agent(VD_AGENT_CLIPBOARD, &clip(&text_data(text)))
        .await;

    let platform = server.platform.clone();
    let wanted = text.to_string();
    wait_until("the client's text reaches the desktop", || {
        platform.clipboard_set().unwrap().as_deref() == Some(wanted.as_str())
    })
    .await;
}

/// Text from one of two clients goes to the desktop, and does not come
/// back to the client that sent it: andris records what crossed as it
/// hands it over, so the sender is not offered its own text.
///
/// One resize request, which [`AgentClient::sync`] makes: an unchanged
/// size is refunded, so it spends no resize token.
#[tokio::test]
async fn one_clients_clipboard_text_reaches_the_desktop_and_not_its_sender() {
    let server = TestServer::start_with_max_clients(2).await;
    let (mut first, _second) = two_clipboard_agents(&server).await;

    put_on_the_desktop(&server, &mut first, "copied on the first client").await;
    assert_eq!(
        server.platform.clipboard_sets().unwrap(),
        1,
        "the text was put on the desktop more than once"
    );

    // The sender is sent no grab of its own text back. The sync answers
    // after everything andris had to do, so the quiet is andris having
    // nothing to say and not andris still working.
    first.expect_quiet().await;
    first.sync(&server).await;
}

/// Text one client puts on the desktop is offered to the other client.
/// The desktop cannot carry it there -- andris is not told about text it
/// set itself, so the desktop reports the text another program had as
/// gone -- and andris therefore hands it to the other sessions directly.
#[tokio::test]
async fn one_clients_clipboard_text_is_offered_to_the_other_client() {
    let server = TestServer::start_with_max_clients(2).await;
    let (mut first, mut second) = two_clipboard_agents(&server).await;

    put_on_the_desktop(&server, &mut first, "copied on the first client").await;

    // The second client is offered the text, and answered with it when
    // its user presses paste.
    let grab =
        ClipboardGrab::decode_with(&second.expect(VD_AGENT_CLIPBOARD_GRAB).await, true).unwrap();
    assert_eq!(grab.selection, VD_AGENT_CLIPBOARD_SELECTION_CLIPBOARD);
    assert_eq!(grab.types, vec![VD_AGENT_CLIPBOARD_UTF8_TEXT]);
    second
        .send_agent(VD_AGENT_CLIPBOARD_REQUEST, &clip(&text_request()))
        .await;
    let data = Clipboard::decode_with(&second.expect(VD_AGENT_CLIPBOARD).await, true).unwrap();
    assert_eq!(data.clipboard_type, VD_AGENT_CLIPBOARD_UTF8_TEXT);
    assert_eq!(data.data, b"copied on the first client");
}

/// A text standing on the desktop does not cost the crossing. Andris
/// taking the clipboard for the copying client reports the desktop's own
/// text gone, and whether the other client's agent sees that before or
/// after the text it is offered is not fixed, so what that client ends
/// up holding must not depend on it: it may be sent a release for the
/// desktop's text first, but it holds the new text either way.
#[tokio::test]
async fn a_crossing_outlives_the_desktops_text_going_away() {
    let server = TestServer::start_with_max_clients(2).await;
    let (mut first, mut second) = two_clipboard_agents(&server).await;

    server.platform.copy_text(Some("copied on the desktop"));
    first.expect(VD_AGENT_CLIPBOARD_GRAB).await;
    second.expect(VD_AGENT_CLIPBOARD_GRAB).await;

    put_on_the_desktop(&server, &mut first, "copied on the first client").await;

    second.expect_eventually(VD_AGENT_CLIPBOARD_GRAB).await;
    second
        .send_agent(VD_AGENT_CLIPBOARD_REQUEST, &clip(&text_request()))
        .await;
    let data = Clipboard::decode_with(&second.expect(VD_AGENT_CLIPBOARD).await, true).unwrap();
    assert_eq!(
        data.clipboard_type, VD_AGENT_CLIPBOARD_UTF8_TEXT,
        "the second client was left with no text"
    );
    assert_eq!(data.data, b"copied on the first client");
}

/// The text goes to every other client, not to whichever andris reaches
/// first, and the one that copied it is still not sent its own text
/// back.
#[tokio::test]
async fn one_clients_text_reaches_both_the_other_clients() {
    let server = TestServer::start_with_max_clients(3).await;
    let (mut first, mut second) = two_clipboard_agents(&server).await;
    let (mut third, _) = AgentClient::start_new(&server, u32::MAX).await;
    third.expect(VD_AGENT_ANNOUNCE_CAPABILITIES).await;
    announce_clipboard(&mut third).await;

    put_on_the_desktop(&server, &mut first, "copied on the first client").await;

    for (client, who) in [(&mut second, "the second"), (&mut third, "the third")] {
        let grab = ClipboardGrab::decode_with(&client.expect(VD_AGENT_CLIPBOARD_GRAB).await, true)
            .unwrap();
        assert_eq!(
            grab.types,
            vec![VD_AGENT_CLIPBOARD_UTF8_TEXT],
            "{who} client was not offered the text"
        );
    }
    first.expect_quiet().await;
    first.sync(&server).await;
}

/// A crossing that arrives before the client has announced waits for the
/// announcement rather than being lost.
///
/// A client can link its main channel and start its agent a while before
/// it announces its clipboard capabilities, and andris can send it no
/// clipboard message until it has. The desktop's clipboard recovers from
/// that by itself -- its channel holds a standing text, which announcing
/// re-reads -- but a crossing is an event, and a session's mailbox
/// carries nothing from before the session began, so a crossing read
/// during that window and dropped would be gone for good: on the desktop
/// to paste there, but never reaching the client that was connecting.
#[tokio::test]
async fn text_crossing_before_a_client_announces_reaches_it_once_it_does() {
    let server = TestServer::start_with_max_clients(2).await;
    let ((mut first, _), (mut second, _)) = two_agents(&server).await;
    // Only the first client announces, so the second is one andris
    // cannot yet send anything to.
    announce_clipboard(&mut first).await;
    let copied = "copied before the second client announced";

    put_on_the_desktop(&server, &mut first, copied).await;
    second.expect_quiet().await;

    // And now it can be sent something, which is the text it missed.
    announce_clipboard(&mut second).await;
    let grab = ClipboardGrab::decode_with(
        &second.expect_eventually(VD_AGENT_CLIPBOARD_GRAB).await,
        true,
    )
    .unwrap();
    assert_eq!(
        grab.types,
        vec![VD_AGENT_CLIPBOARD_UTF8_TEXT],
        "the crossing was dropped while the second client was still announcing"
    );
    second
        .send_agent(VD_AGENT_CLIPBOARD_REQUEST, &clip(&text_request()))
        .await;
    let data = Clipboard::decode_with(&second.expect(VD_AGENT_CLIPBOARD).await, true).unwrap();
    assert_eq!(data.clipboard_type, VD_AGENT_CLIPBOARD_UTF8_TEXT);
    assert_eq!(data.data, copied.as_bytes());
}

/// Text crossing between clients cannot loop. The client it is offered
/// to may hand it straight back, as a clipboard manager that takes a
/// grab and offers what it now holds does; andris recognises the text it
/// offered coming home, so it is neither put on the desktop again nor
/// crossed back to the client that copied it.
#[tokio::test]
async fn text_crossing_between_clients_does_not_loop() {
    let server = TestServer::start_with_max_clients(2).await;
    let (mut first, mut second) = two_clipboard_agents(&server).await;
    let copied = "copied on the first client";

    put_on_the_desktop(&server, &mut first, copied).await;
    second.expect(VD_AGENT_CLIPBOARD_GRAB).await;

    // The second client's clipboard manager offers the text back.
    second
        .send_agent(VD_AGENT_CLIPBOARD_GRAB, &clip(&text_grab()))
        .await;
    let request =
        ClipboardRequest::decode_with(&second.expect(VD_AGENT_CLIPBOARD_REQUEST).await, true)
            .unwrap();
    assert_eq!(request.clipboard_type, VD_AGENT_CLIPBOARD_UTF8_TEXT);
    second
        .send_agent(VD_AGENT_CLIPBOARD, &clip(&text_data(copied)))
        .await;

    // Nothing comes back to either client, and the desktop was set once.
    second.expect_quiet().await;
    second.sync(&server).await;
    first.expect_quiet().await;
    first.sync(&server).await;
    assert_eq!(
        server.platform.clipboard_sets().unwrap(),
        1,
        "the text went to the desktop more than once"
    );
}

/// The loop two clipboard bridges on one desktop would otherwise make:
/// andris offers the desktop's text to both clients, each client's
/// clipboard manager takes it and offers it back, and if andris took
/// that back the text would cross again and again. It does not, because
/// `offer` records the text as it offers it, so each agent recognises
/// the text it handed out coming home.
///
/// Two resize requests per client, as [`AgentClient::sync`] makes one
/// each time: an unchanged size is refunded, so neither spends a resize
/// token and the throttle cannot answer in the sharing rule's place.
#[tokio::test]
async fn text_offered_to_two_clients_does_not_loop_back_to_the_desktop() {
    let server = TestServer::start_with_max_clients(2).await;
    let (mut first, mut second) = two_clipboard_agents(&server).await;
    let copied = "copied on the desktop";

    server.platform.copy_text(Some(copied));
    first.expect(VD_AGENT_CLIPBOARD_GRAB).await;
    second.expect(VD_AGENT_CLIPBOARD_GRAB).await;
    assert_eq!(
        server.platform.clipboard_sets().unwrap(),
        0,
        "offering the desktop's own text put it on the desktop"
    );

    for (agent, who) in [
        (&mut first, "the first client"),
        (&mut second, "the second client"),
    ] {
        agent
            .send_agent(VD_AGENT_CLIPBOARD_GRAB, &clip(&text_grab()))
            .await;
        agent.expect(VD_AGENT_CLIPBOARD_REQUEST).await;
        agent
            .send_agent(VD_AGENT_CLIPBOARD, &clip(&text_data(copied)))
            .await;
        // A resize to the size the desktop has is answered after
        // everything sent before it, so the clipboard message has been
        // handled by the time the count is read.
        agent.sync(&server).await;
        assert_eq!(
            server.platform.clipboard_sets().unwrap(),
            0,
            "the text andris offered {who} came back from it and crossed to the desktop again"
        );
    }
}

/// An inputs channel on `session`, with its `INIT` read, and the lock
/// state that `INIT` told the client the desktop had.
async fn open_inputs(server: &TestServer, session: u32) -> (TestClient, u16) {
    let mut inputs = server.open(session, ChannelType::Inputs).await;
    let message = inputs.recv().await;
    assert_eq!(message.header.message_type, inputs_server::INIT);
    let init = InputsInit::decode(message.payload()).unwrap();
    (inputs, init.keyboard_modifiers)
}

/// Send `modifiers` as a client does on connect (and, for ryll, on focus).
async fn send_modifiers(client: &mut TestClient, modifiers: u16) {
    client
        .send(
            inputs_client::KEY_MODIFIERS,
            &body(&KeyModifiers { modifiers }),
        )
        .await;
}

/// The desktop's lock keys.
fn locks(server: &TestServer) -> LockState {
    server.platform.platform().input.lock_state().unwrap()
}

/// The lock keys belong to whichever client synchronised last, and
/// a client's state replaces the other's rather than merging with it:
/// the second client here asks for Caps Lock alone, which turns off the
/// Num Lock the first client had asked for. One desktop has one set of
/// locks, so there is nothing else it could mean.
///
/// Neither channel is sent anything afterwards, and the locks stay where
/// the second client put them: andris never asks a client for its lock
/// state, so nothing here makes the two exchange it. Ryll does re-send on
/// connect and on window focus, neither of which this in-process test
/// exercises.
#[tokio::test]
async fn the_client_that_synchronised_last_sets_the_locks() {
    let server = TestServer::start_with_max_clients(2).await;
    let (_first_main, first) = server.open_new_main().await;
    let (_second_main, second) = server.open_new_main().await;
    let (mut first_inputs, first_told) = open_inputs(&server, first).await;
    let (mut second_inputs, second_told) = open_inputs(&server, second).await;
    assert_eq!(first_told, 0, "the first client was told a lock was on");
    assert_eq!(second_told, 0, "the second client was told a lock was on");

    let first_wanted = LockState {
        caps: false,
        num: true,
        scroll: false,
    };
    send_modifiers(&mut first_inputs, keyboard_modifiers::NUM_LOCK).await;
    wait_until("the first client's locks reach the desktop", || {
        locks(&server) == first_wanted
    })
    .await;

    let second_wanted = LockState {
        caps: true,
        num: false,
        scroll: false,
    };
    send_modifiers(&mut second_inputs, keyboard_modifiers::CAPS_LOCK).await;
    wait_until("the second client's locks reach the desktop", || {
        locks(&server) == second_wanted
    })
    .await;

    assert!(
        first_inputs.recv_within(QUIET).await.is_none(),
        "the first client's idle inputs channel was sent something"
    );
    assert!(
        second_inputs.recv_within(QUIET).await.is_none(),
        "the second client's idle inputs channel was sent something"
    );
    assert_eq!(
        locks(&server),
        second_wanted,
        "something undid the locks the client that synchronised last asked for"
    );
}
