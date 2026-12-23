use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context as TaskContext, Poll};

use super::*;
use crate::platform::Size;
use crate::platform::synthetic::SyntheticPlatform;
use crate::server::opcodes::{AckedOpcode, CursorOpcode, DisplayOpcode, InputsOpcode, MainOpcode};
use crate::server::session::SessionRegistry;
use shakenfist_spice_protocol::display_client;
use shakenfist_spice_protocol::messages::{MessageHeader, SetAck};
use tokio::io::{DuplexStream, ReadBuf};

const WAIT: Duration = Duration::from_secs(5);

fn session() -> Arc<Session> {
    SessionRegistry::new(NonZeroUsize::new(1).unwrap())
        .begin("192.0.2.1:5900".parse().unwrap())
        .unwrap()
}

fn pair<O: ServerOpcode>() -> (ChannelConn<O>, DuplexStream) {
    let (server, client) = tokio::io::duplex(1 << 20);
    (ChannelConn::new(server, session()), client)
}

/// A stream that records whether andris ended its side. Over TLS that
/// write is the close-notify, and a duplex pipe cannot tell an
/// orderly close from a dropped socket -- both read as end of file --
/// so the flag is what the shutdown tests assert on.
struct RecordsShutdown {
    inner: DuplexStream,
    shut_down: Arc<AtomicBool>,
    polled: AtomicBool,
}

impl AsyncRead for RecordsShutdown {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for RecordsShutdown {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        // Pending once, because a duplex pipe shuts down on the first
        // poll and a TLS stream does not: it has a close-notify to
        // write and flush. Without this a grace that only polls the
        // close would look like one that lets it finish.
        if !self.polled.swap(true, Ordering::SeqCst) {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let done = Pin::new(&mut self.inner).poll_shutdown(cx);
        // Recorded on completion, so the flag means the stream was
        // ended, not merely that ending it was begun.
        if matches!(done, Poll::Ready(Ok(()))) {
            self.shut_down.store(true, Ordering::SeqCst);
        }
        done
    }
}

/// A channel whose stream records its shutdown, with the session it
/// belongs to so that a test can cancel it.
fn pair_recording<O: ServerOpcode>() -> (ChannelConn<O>, DuplexStream, Arc<Session>, Arc<AtomicBool>)
{
    let (server, client) = tokio::io::duplex(1 << 20);
    let shut_down = Arc::new(AtomicBool::new(false));
    let session = session();
    let stream = RecordsShutdown {
        inner: server,
        shut_down: shut_down.clone(),
        polled: AtomicBool::new(false),
    };
    (
        ChannelConn::new(stream, session.clone()),
        client,
        session,
        shut_down,
    )
}

fn context(session: Arc<Session>) -> ChannelContext {
    let platform = SyntheticPlatform::new(Size {
        width: 16,
        height: 16,
    })
    .unwrap();
    ChannelContext {
        session,
        platform: platform.platform(),
        caps: ClientCaps::default(),
        channel_id: 0,
        display: DisplayOptions::default(),
        clients: Arc::new(SessionRegistry::new(NonZeroUsize::new(1).unwrap())).client_count(),
    }
}

/// Send empty `op` messages until `unacked` of them are
/// unacknowledged, counting `SET_ACK` and anything already sent.
async fn send_until_unacked<O: AckedOpcode>(conn: &mut ChannelConn<O>, op: O, unacked: u64) {
    while conn.unacked() < unacked {
        conn.send(op, &[]).await.unwrap();
    }
    assert_eq!(conn.unacked(), unacked);
}

async fn client_send(client: &mut DuplexStream, opcode: u16, body: &[u8]) {
    client.write_all(&make_message(opcode, body)).await.unwrap();
}

async fn client_send_msg<T: WireType>(client: &mut DuplexStream, opcode: u16, message: &T) {
    let mut body = Vec::new();
    message.write(&mut body);
    client_send(client, opcode, &body).await;
}

/// Read one framed message the server sent.
async fn client_recv(client: &mut DuplexStream) -> (u16, Vec<u8>) {
    let mut header = [0u8; MessageHeader::SIZE];
    client.read_exact(&mut header).await.unwrap();
    let header = MessageHeader::read(&header).unwrap();
    let mut body = vec![0; header.message_size as usize];
    client.read_exact(&mut body).await.unwrap();
    (header.message_type, body)
}

/// `close` ends andris's side at once, so the client reads what was
/// sent and then end of file. It discards what the client sends
/// meanwhile, even a message too large to accept, and returns only
/// once the client closes its side.
#[tokio::test]
async fn close_waits_for_the_client_to_close() {
    let (mut conn, mut client) = pair::<MainOpcode>();
    conn.send(MainOpcode::Ping, b"last").await.unwrap();
    let closing = tokio::spawn(async move { conn.close().await });

    assert_eq!(
        client_recv(&mut client).await,
        (MainOpcode::Ping.code(), b"last".to_vec())
    );
    let mut rest = [0u8; 1];
    let read = tokio::time::timeout(WAIT, client.read(&mut rest))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read, 0, "andris's side is not closed");

    client_send(&mut client, 999, b"discarded").await;
    client_send(&mut client, 999, &vec![0; MainOpcode::MAX_CLIENT_BODY + 1]).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !closing.is_finished(),
        "close returned before the client closed"
    );

    drop(client);
    tokio::time::timeout(WAIT, closing)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// A session cancelled while a channel waits for its client ends
/// andris's side of the stream before the channel reports itself
/// closed, so that a client sees an orderly close.
#[tokio::test]
async fn a_cancelled_session_closes_its_stream_in_an_orderly_way() {
    let (mut conn, _client, session, shut_down) = pair_recording::<MainOpcode>();
    let waiting = tokio::spawn(async move { conn.recv().await });
    assert!(
        !shut_down.load(Ordering::SeqCst),
        "closed before cancelling"
    );

    session.cancel();

    let message = tokio::time::timeout(WAIT, waiting)
        .await
        .expect("the channel did not notice the cancellation")
        .unwrap()
        .unwrap();
    assert!(message.is_none(), "the channel reports itself closed");
    assert!(
        shut_down.load(Ordering::SeqCst),
        "andris ended its side of the stream"
    );
}

/// A stream whose shutdown never completes, as a client's socket that
/// will not drain.
struct StuckShutdown(DuplexStream);

impl AsyncRead for StuckShutdown {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for StuckShutdown {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Poll::Pending
    }
}

/// A shutdown that never finishes is abandoned after
/// `CLOSE_NOTIFY_TIMEOUT`, and the channel still reports itself
/// closed rather than holding the session open.
#[tokio::test(start_paused = true)]
async fn a_shutdown_that_never_finishes_is_abandoned() {
    let (server, _client) = tokio::io::duplex(1 << 20);
    let session = session();
    let mut conn = ChannelConn::<MainOpcode>::new(StuckShutdown(server), session.clone());
    session.cancel();

    let started = tokio::time::Instant::now();
    let message = tokio::time::timeout(CANCEL_CLOSE_GRACE, conn.recv())
        .await
        .expect("recv hung on a shutdown that never finishes")
        .unwrap();
    assert!(message.is_none(), "the channel reports itself closed");
    assert!(started.elapsed() >= CLOSE_NOTIFY_TIMEOUT);
}

/// A `recv` dropped part way through ending the stream, as a
/// `select!` whose timer arm won would drop it, must not leave the
/// stream unended: the next call finishes the shutdown.
#[tokio::test]
async fn a_dropped_recv_leaves_the_close_notify_to_the_next() {
    let (mut conn, _client, session, shut_down) = pair_recording::<MainOpcode>();
    session.cancel();
    // The first poll of the shutdown is Pending, so one poll of recv
    // is inside it when the future is dropped.
    tokio::select! {
        biased;
        _ = conn.recv() => panic!("the shutdown finished on its first poll"),
        () = std::future::ready(()) => {}
    }
    assert!(!shut_down.load(Ordering::SeqCst));

    let message = tokio::time::timeout(WAIT, conn.recv())
        .await
        .expect("the next recv did not finish")
        .unwrap();
    assert!(message.is_none());
    assert!(shut_down.load(Ordering::SeqCst), "the shutdown finished");
}

/// `drive` waits for a cancelled session's handler to return, so the
/// handler -- which owns the socket -- gets to close it. Dropping the
/// handler at once would truncate the stream instead.
#[tokio::test]
async fn drive_lets_a_cancelled_channel_close_itself() {
    let (conn, _client, session, shut_down) = pair_recording::<MainOpcode>();
    let returned = Arc::new(AtomicBool::new(false));
    let handler_returned = returned.clone();
    // `drive` does not start a handler for a session already cancelled, so
    // the test waits until the handler is running before cancelling.
    let (started_tx, started) = tokio::sync::oneshot::channel();
    let driving = tokio::spawn(drive(
        context(session.clone()),
        conn,
        |_ctx, mut conn| async move {
            started_tx.send(()).unwrap();
            while conn.recv().await?.is_some() {}
            handler_returned.store(true, Ordering::SeqCst);
            Ok(())
        },
    ));
    started.await.unwrap();

    session.cancel();
    tokio::time::timeout(WAIT, driving).await.unwrap().unwrap();

    assert!(
        returned.load(Ordering::SeqCst),
        "the handler returned rather than being dropped"
    );
    assert!(
        shut_down.load(Ordering::SeqCst),
        "andris ended its side of the stream"
    );
}

/// A handler that cannot notice the cancellation is dropped once the
/// grace is over, so one stuck channel cannot hold up the shutdown.
#[tokio::test(start_paused = true)]
async fn drive_drops_a_handler_that_does_not_close_in_time() {
    let (conn, _client, session, shut_down) = pair_recording::<MainOpcode>();
    let driving = tokio::spawn(drive(context(session.clone()), conn, |_ctx, _conn| async {
        std::future::pending::<()>().await;
        Ok(())
    }));
    tokio::task::yield_now().await;

    session.cancel();
    tokio::time::timeout(WAIT, driving).await.unwrap().unwrap();

    assert!(
        !shut_down.load(Ordering::SeqCst),
        "a handler that never reaches a read cannot close its stream"
    );
}

/// A session cancelled before its channel starts never opens one: the
/// handler is not polled, so nothing introduces itself to a client
/// andris has finished with.
#[tokio::test]
async fn drive_does_not_open_a_channel_for_an_already_cancelled_session() {
    let (conn, _client, session, shut_down) = pair_recording::<MainOpcode>();
    session.cancel();
    let polled = Arc::new(AtomicBool::new(false));
    let handler_polled = polled.clone();

    drive(context(session.clone()), conn, |_ctx, _conn| async move {
        handler_polled.store(true, Ordering::SeqCst);
        Ok(())
    })
    .await;

    assert!(!polled.load(Ordering::SeqCst), "the handler was not polled");
    assert!(
        shut_down.load(Ordering::SeqCst),
        "the stream was still ended in an orderly way"
    );
}

#[test]
fn implausible_round_trips_are_discarded() {
    let second = 1_000_000_000;
    assert_eq!(
        round_trip(5 * second, 4 * second),
        Some(Duration::from_secs(1))
    );
    assert_eq!(round_trip(5, 5), Some(Duration::ZERO));
    assert_eq!(round_trip(4 * second, 5 * second), None, "the future");
    assert_eq!(
        round_trip(61 * second, second),
        Some(MAX_PLAUSIBLE_RTT),
        "exactly the limit"
    );
    assert_eq!(round_trip(62 * second, second), None, "over a minute");
    assert_eq!(round_trip(u64::MAX, 0), None);
}

#[tokio::test]
async fn only_plausible_pongs_are_recorded() {
    let (mut conn, mut client) = pair::<DisplayOpcode>();
    for (id, timestamp) in [(1, u64::MAX), (2, 0)] {
        client_send_msg(&mut client, main_client::PONG, &Pong { id, timestamp }).await;
    }
    client_send(&mut client, display_client::INIT, &[0; 14]).await;
    let message = tokio::time::timeout(WAIT, conn.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(message.header.message_type, display_client::INIT);
    // Only the second: the session began moments ago.
    assert_eq!(conn.session().stats().ping.count, 1);
}

/// Anything the client sends says it is still there, so a message
/// received stamps the session -- including a `PONG`, which is
/// handled here and never reaches a handler, and is all a client
/// watching an unchanging desktop sends.
#[tokio::test(start_paused = true)]
async fn a_message_received_stamps_the_session() {
    let quiet = Duration::from_secs(30);
    let (mut conn, mut client) = pair::<DisplayOpcode>();
    tokio::time::advance(quiet).await;
    assert_eq!(conn.session().quiet_for(), quiet, "nothing heard yet");

    let pong = Pong {
        id: 1,
        timestamp: 0,
    };
    client_send_msg(&mut client, main_client::PONG, &pong).await;
    let event = tokio::time::timeout(WAIT, conn.next_event())
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(event, Event::Common),
        "a PONG is handled here, not returned"
    );
    assert_eq!(conn.session().quiet_for(), Duration::ZERO);

    tokio::time::advance(quiet).await;
    client_send(&mut client, display_client::INIT, &[0; 14]).await;
    let message = tokio::time::timeout(WAIT, conn.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(message.header.message_type, display_client::INIT);
    assert_eq!(conn.session().quiet_for(), Duration::ZERO);
}

#[test]
fn client_caps_bits() {
    let caps = ClientCaps {
        common: vec![0b1011],
        channel: vec![1 << 5, 1 << 1],
    };
    assert!(caps.has_common_cap(0));
    assert!(!caps.has_common_cap(2));
    assert!(caps.has_common_cap(3));
    assert!(!caps.has_common_cap(64));
    assert!(caps.has_channel_cap(5));
    assert!(caps.has_channel_cap(33));
    assert!(!caps.has_channel_cap(32));
    assert!(caps.has_channel_mask(1 << 5));
    assert!(!caps.has_channel_mask((1 << 5) | 1));
}

#[tokio::test]
async fn send_frames_with_the_opcode() {
    let (mut conn, mut client) = pair::<InputsOpcode>();
    conn.send(InputsOpcode::MouseMotionAck, &[]).await.unwrap();
    conn.send(InputsOpcode::Init, &[1, 2, 3, 4]).await.unwrap();
    assert_eq!(
        client_recv(&mut client).await,
        (InputsOpcode::MouseMotionAck.code(), vec![])
    );
    assert_eq!(
        client_recv(&mut client).await,
        (InputsOpcode::Init.code(), vec![1, 2, 3, 4])
    );
}

#[tokio::test]
async fn recv_handles_common_messages_and_returns_the_rest() {
    let (mut conn, mut client) = pair::<DisplayOpcode>();
    client_send_msg(
        &mut client,
        main_client::PONG,
        &Pong {
            id: 1,
            timestamp: 0,
        },
    )
    .await;
    client_send(&mut client, main_client::ACK, &[]).await;
    client_send_msg(
        &mut client,
        main_client::ACK_SYNC,
        &AckSync { generation: 1 },
    )
    .await;
    client_send(&mut client, display_client::INIT, &[9; 14]).await;
    client_send(&mut client, 999, &[]).await;

    let message = tokio::time::timeout(WAIT, conn.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(message.header.message_type, display_client::INIT);
    assert_eq!(message.payload(), &[9; 14]);
    let message = tokio::time::timeout(WAIT, conn.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(message.header.message_type, 999);
    conn.ignore(&message);

    drop(client);
    assert!(conn.recv().await.unwrap().is_none(), "EOF closes");
}

#[tokio::test]
async fn disconnecting_closes_the_channel() {
    let (mut conn, mut client, _session, shut_down) = pair_recording::<InputsOpcode>();
    client_send_msg(
        &mut client,
        main_client::DISCONNECTING,
        &Disconnecting {
            timestamp: 0,
            reason: 0,
        },
    )
    .await;
    client_send(&mut client, 101, &[]).await;
    assert!(conn.recv().await.unwrap().is_none());
    assert!(conn.recv().await.unwrap().is_none(), "stays closed");
    assert!(
        shut_down.load(Ordering::SeqCst),
        "DISCONNECTING ends andris's side of the stream"
    );
}

/// The cursor and playback channels notice cancellation only here.
#[tokio::test]
async fn recv_and_ignore_ends_the_stream_when_the_session_is_cancelled() {
    let (mut conn, _client, session, shut_down) = pair_recording::<CursorOpcode>();
    let waiting = tokio::spawn(async move { conn.recv_and_ignore().await });
    session.cancel();
    let more = tokio::time::timeout(WAIT, waiting)
        .await
        .expect("the channel did not notice the cancellation")
        .unwrap()
        .unwrap();
    assert!(!more, "the channel reports itself closed");
    assert!(shut_down.load(Ordering::SeqCst), "the stream was ended");
}

#[tokio::test]
async fn an_oversized_message_is_an_error() {
    let (mut conn, mut client) = pair::<CursorOpcode>();
    // Only the header: the limit is checked before the body arrives.
    let mut header = Vec::new();
    MessageHeader {
        message_type: 101,
        message_size: 4 * 1024 + 1,
    }
    .write(&mut header)
    .unwrap();
    client.write_all(&header).await.unwrap();
    assert!(conn.recv().await.is_err());
}

#[tokio::test]
async fn recv_is_cancel_safe() {
    let (mut conn, mut client) = pair::<InputsOpcode>();
    // Half a message, then a cancelled recv, then the rest.
    let message = make_message(101, &[1, 2, 3]);
    client.write_all(&message[..4]).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), conn.recv())
            .await
            .is_err()
    );
    client.write_all(&message[4..]).await.unwrap();
    let got = tokio::time::timeout(WAIT, conn.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(got.payload(), &[1, 2, 3]);
}

/// What `send` charges the window is the framed length it wrote,
/// `SET_ACK`'s own included, and the total returns to zero once the
/// client has acknowledged every window.
#[tokio::test]
async fn unacked_bytes_counts_framed_lengths_and_returns_to_zero() {
    let header = MessageHeader::SIZE as u64;
    let (mut conn, mut client) = pair::<CursorOpcode>();
    assert_eq!(conn.unacked_bytes(), 0, "nothing counts before SET_ACK");
    conn.start_acks(2).await.unwrap();
    assert_eq!(conn.unacked_bytes(), header + SetAck::SIZE as u64);

    // Two windows of mixed sizes: a draw-sized message, a small one
    // and an empty one.
    for body in [vec![0; 200_000], vec![0; 300], Vec::new()] {
        conn.send(CursorOpcode::Set, &body).await.unwrap();
    }
    assert_eq!(conn.unacked(), 4);
    assert_eq!(
        conn.unacked_bytes(),
        4 * header + SetAck::SIZE as u64 + 200_000 + 300
    );

    // Both windows acknowledged, read by one recv.
    client_send_msg(
        &mut client,
        main_client::ACK_SYNC,
        &AckSync { generation: 1 },
    )
    .await;
    for _ in 0..2 {
        client_send(&mut client, main_client::ACK, &[]).await;
    }
    client_send(&mut client, 101, &[7]).await;
    let kept = tokio::time::timeout(WAIT, conn.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(kept.payload(), &[7]);
    assert_eq!(conn.unacked(), 0);
    assert_eq!(conn.unacked_bytes(), 0);
}

#[tokio::test]
async fn wait_for_room_waits_for_acks_and_keeps_messages() {
    let (mut conn, mut client) = pair::<CursorOpcode>();
    conn.start_acks(2).await.unwrap();
    let (opcode, body) = client_recv(&mut client).await;
    assert_eq!(opcode, CursorOpcode::SetAck.code());
    assert_eq!(
        SetAck::decode(&body).unwrap(),
        SetAck {
            generation: 1,
            window: 2
        }
    );
    // SET_ACK counts towards the ceiling, so it is one of the
    // messages this fills to it.
    send_until_unacked(&mut conn, CursorOpcode::Set, MAX_UNACKED_MESSAGES).await;
    assert!(!conn.may_send());

    // A channel message, then the ACK_SYNC and an ACK, arrive while
    // the server waits.
    let waiter = tokio::spawn(async move {
        conn.wait_for_room().await.unwrap();
        conn
    });
    client_send(&mut client, 101, &[7]).await;
    client_send_msg(
        &mut client,
        main_client::ACK_SYNC,
        &AckSync { generation: 1 },
    )
    .await;
    client_send(&mut client, main_client::ACK, &[]).await;
    let mut conn = tokio::time::timeout(WAIT, waiter).await.unwrap().unwrap();
    assert!(conn.may_send());
    assert_eq!(
        conn.unacked(),
        MAX_UNACKED_MESSAGES - 2,
        "one ACK retired the window of two"
    );
    let kept = conn.recv().await.unwrap().unwrap();
    assert_eq!(kept.payload(), &[7], "the message that arrived is kept");
    let waits = conn.session().stats().window_wait;
    assert_eq!(waits.count, 1, "the wait was recorded");
    assert!(waits.total > Duration::ZERO);
}

/// One wait is one episode however many times it is cancelled and
/// resumed, however many `ACK`s arrive before the window opens, and
/// whoever reads the `ACK` that opens it -- which is why its start is
/// kept on the connection rather than in `wait_for_room`'s frame, and
/// why it is the `ACK` that records it.
#[tokio::test]
async fn a_wait_is_one_episode_ended_by_the_ack_that_opens_the_window() {
    let (mut conn, mut client) = pair::<CursorOpcode>();
    conn.start_acks(1).await.unwrap();
    client_recv(&mut client).await;
    // Two over the ceiling, so that the first two ACKs each retire
    // one message and leave the window full.
    send_until_unacked(&mut conn, CursorOpcode::Set, MAX_UNACKED_MESSAGES + 2).await;
    assert!(!conn.may_send());
    client_send_msg(
        &mut client,
        main_client::ACK_SYNC,
        &AckSync { generation: 1 },
    )
    .await;

    // A wait that blocks with nothing to read, cancelled. Then two
    // more, each reading an ACK that frees one message and leaves
    // the window full, so neither ends the wait.
    let slice = Duration::from_millis(50);
    let mut slices = 1;
    assert!(
        tokio::time::timeout(slice, conn.wait_for_room())
            .await
            .is_err()
    );
    for expect in [MAX_UNACKED_MESSAGES + 1, MAX_UNACKED_MESSAGES] {
        client_send(&mut client, main_client::ACK, &[]).await;
        assert!(
            tokio::time::timeout(slice, conn.wait_for_room())
                .await
                .is_err(),
            "{expect} unacked is still at the ceiling"
        );
        slices += 1;
        assert_eq!(conn.unacked(), expect, "the ACK was read");
        assert_eq!(
            conn.session().stats().window_wait.count,
            0,
            "the window has not opened, so nothing is recorded yet"
        );
    }
    client_send(&mut client, main_client::ACK, &[]).await;

    // The ACK that does open it is read by recv, not wait_for_room,
    // and records the whole wait even so.
    client_send(&mut client, 101, &[7]).await;
    let kept = tokio::time::timeout(WAIT, conn.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(kept.payload(), &[7]);
    assert_eq!(conn.unacked(), MAX_UNACKED_MESSAGES - 1);
    assert!(conn.may_send());
    let waits = conn.session().stats().window_wait;
    assert_eq!(waits.count, 1, "one episode, not none and not three");
    assert!(
        waits.total >= slice * slices,
        "every cancelled slice counts: {:?}",
        waits.total
    );

    // A later wait that never blocks records nothing more.
    conn.wait_for_room().await.unwrap();
    assert_eq!(conn.session().stats().window_wait.count, 1);
}

#[tokio::test]
async fn wait_for_room_caps_what_it_keeps() {
    let (mut conn, mut client) = pair::<CursorOpcode>();
    conn.start_acks(0).await.unwrap();
    send_until_unacked(&mut conn, CursorOpcode::Set, MAX_UNACKED_MESSAGES).await;
    assert!(
        !conn.may_send(),
        "a zero window never retires what it sends"
    );
    for _ in 0..=MAX_PENDING {
        client_send(&mut client, 101, &[]).await;
    }
    let result = tokio::time::timeout(WAIT, conn.wait_for_room())
        .await
        .unwrap();
    assert!(result.is_err());
    assert_eq!(
        conn.session().stats().window_wait.count,
        0,
        "a wait the client never ends is not recorded"
    );
}

/// A display channel waiting for acks when the session ends fails
/// with the session-ended message, and ends its stream.
#[tokio::test]
async fn wait_for_room_ends_the_stream_when_the_session_is_cancelled() {
    let (mut conn, _client, session, shut_down) = pair_recording::<DisplayOpcode>();
    conn.start_acks(0).await.unwrap();
    send_until_unacked(&mut conn, DisplayOpcode::Mark, MAX_UNACKED_MESSAGES).await;
    session.cancel();
    let error = conn.wait_for_room().await.unwrap_err();
    assert!(
        format!("{error:#}").contains("session"),
        "names the session ending: {error:#}"
    );
    assert!(shut_down.load(Ordering::SeqCst), "the stream was ended");
}

#[tokio::test]
async fn wait_for_room_fails_if_the_client_leaves() {
    let (mut conn, client) = pair::<DisplayOpcode>();
    conn.start_acks(0).await.unwrap();
    send_until_unacked(&mut conn, DisplayOpcode::Mark, MAX_UNACKED_MESSAGES).await;
    drop(client);
    assert!(conn.wait_for_room().await.is_err());
    assert_eq!(
        conn.session().stats().window_wait.count,
        0,
        "a wait the client never ends is not recorded"
    );
}

/// Which close a failed wait reports is the channel's own and not the
/// session's. A client that closes its channels ends the session
/// through its main channel, so a secondary channel whose wait then
/// fails is in a cancelled session however the channel closed.
#[tokio::test]
async fn a_wait_names_the_client_that_left_though_the_session_is_cancelled_too() {
    let (mut conn, client) = pair::<DisplayOpcode>();
    conn.start_acks(0).await.unwrap();
    send_until_unacked(&mut conn, DisplayOpcode::Mark, MAX_UNACKED_MESSAGES).await;

    // End of file closes the channel while the session is still live;
    // the session is cancelled only afterwards, as its main channel
    // closing does.
    drop(client);
    assert!(conn.recv().await.unwrap().is_none());
    conn.session().cancel();

    let error = conn.wait_for_room().await.unwrap_err();
    assert!(
        format!("{error:#}").contains("the client closed"),
        "names the client leaving, not the session ending: {error:#}"
    );
}

/// A new generation starts with nothing unacknowledged, so a wait in
/// progress is over without an `ACK` -- and must not be charged to
/// the new window by the first `ACK` that happens to arrive under it.
#[tokio::test]
async fn start_acks_discards_a_wait_in_progress() {
    let (mut conn, mut client) = pair::<CursorOpcode>();
    conn.start_acks(1).await.unwrap();
    client_recv(&mut client).await;
    send_until_unacked(&mut conn, CursorOpcode::Set, MAX_UNACKED_MESSAGES).await;
    assert!(!conn.may_send());

    // A wait that blocks with nothing to read, then cancelled, so a
    // start is marked and no ACK has ended it.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), conn.wait_for_room())
            .await
            .is_err()
    );

    // The new generation clears it. Its SET_ACK is the only message
    // unacknowledged, so there is room and nothing waits.
    conn.start_acks(1).await.unwrap();
    client_recv(&mut client).await;
    assert!(conn.may_send());
    client_send_msg(
        &mut client,
        main_client::ACK_SYNC,
        &AckSync { generation: 2 },
    )
    .await;
    client_send(&mut client, main_client::ACK, &[]).await;
    client_send(&mut client, 101, &[7]).await;
    let kept = tokio::time::timeout(WAIT, conn.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(kept.payload(), &[7], "the ACK before it was read");
    assert_eq!(
        conn.session().stats().window_wait.count,
        0,
        "the discarded wait was not charged to the new window"
    );
}
