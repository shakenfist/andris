//! The inputs channel's client side, shared by the tests that press
//! keys and buttons and read what reached the synthetic desktop: the
//! events a client sends, the events the platform records, and the
//! wait for them.
//!
//! Here rather than in `inputs.rs` because the multi-client and
//! liveness tests also need to hold keys and see them released, and
//! two idioms for the same wait would drift apart.

use std::time::Duration;

use andris::platform::{Button, EvdevCode, InputEvent};
use shakenfist_spice_protocol::messages::{KeyEvent, MouseButton};

use super::display::body;
use super::{TestClient, TestServer, WAIT};

pub fn key(code: u16, pressed: bool) -> InputEvent {
    InputEvent::Key {
        code: EvdevCode(code),
        pressed,
    }
}

pub fn button(button: Button, pressed: bool) -> InputEvent {
    InputEvent::Button { button, pressed }
}

pub async fn send_key(client: &mut TestClient, opcode: u16, scancode: u32) {
    client.send(opcode, &body(&KeyEvent { scancode })).await;
}

pub async fn send_button(client: &mut TestClient, opcode: u16, id: u8) {
    let message = MouseButton {
        button: id,
        buttons_state: 0,
    };
    client.send(opcode, &body(&message)).await;
}

/// Wait until the platform has recorded events that satisfy `done`, and
/// return them all, leaving none recorded.
pub async fn wait_for_events(
    server: &TestServer,
    done: impl Fn(&[InputEvent]) -> bool,
) -> Vec<InputEvent> {
    let mut events = Vec::new();
    tokio::time::timeout(WAIT, async {
        loop {
            events.extend(server.platform.take_input_events().unwrap());
            if done(&events) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the expected events never arrived; got {events:?}"));
    events
}
