//! Prometheus metrics: a process-wide registry, the counters that carry
//! what the session summary leaves out, and a `/metrics` endpoint.
//!
//! The counters here are the process's, not a session's: they are
//! incremented by [`Stats`](super::stats::Stats)'s own methods, beside
//! the per-session atomics, so a counter cannot be added to a session
//! and forgotten here. Summing the live sessions at each scrape instead
//! would have been wrong: a session's totals leave with it, so every
//! session that ended would read as a counter going backwards, which
//! Prometheus takes for a process restart.
//!
//! Nothing here is labelled by session. A session id is random and a
//! desktop sees many, so a label of one would grow the series set
//! without bound for a figure already in the log summary.
//!
//! The endpoint is off unless `--metrics-address` is given; see
//! `docs/running.md` for what it exposes and where to bind it.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use prometheus::{
    Counter, Encoder, IntCounter, IntCounterVec, IntGauge, Opts, Registry, TextEncoder,
};
use shakenfist_spice_protocol::ChannelType;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tracing::{debug, warn};

use super::ACCEPT_ERROR_PAUSE;
use super::process;
use super::session::SessionRegistry;
use super::stats::{CHANNELS, ENCODINGS, channel_slot, encoding_slot};
use super::updates::Encoding;

/// How many connections the endpoint serves at once. A scraper needs
/// one. The cap bounds the descriptors a peer can hold; it is
/// [`SCRAPE_TIMEOUT`] that stops a peer holding all of them for good.
/// A refused connection is closed rather than queued, as a refused
/// SPICE link is.
const MAX_SCRAPES: usize = 8;

/// How long a scraper has to send its request head. hyper has a
/// default of its own, but applies it only when a timer is set, and
/// says so through a `warn!` that is compiled out here -- so without
/// the timer below there is no timeout at all.
const SCRAPE_HEAD_TIMEOUT: Duration = Duration::from_secs(30);

/// How long one connection may live in all, so a peer that sends a
/// request and then never reads the response gives its slot back.
const SCRAPE_TIMEOUT: Duration = Duration::from_secs(60);

/// The `encoding` label's values, in [`encoding_slot`] order.
const ENCODING_LABELS: [&str; ENCODINGS] = ["lz4", "bitmap", "jpeg"];

/// The `channel` label's values, in [`channel_slot`] order.
const CHANNEL_LABELS: [&str; CHANNELS] = ["main", "display", "inputs", "cursor", "playback"];

/// Every metric andris serves, and the registry they are gathered from.
///
/// One struct rather than a static for each, so that touching any of
/// them registers all of them: a metric registered only when something
/// first increments it would be missing from the exposition until then,
/// and a dashboard reading a series that does not yet exist cannot tell
/// a quiet andris from a broken one. [`Metrics::new`] registers the lot
/// at the first scrape or the first frame, whichever comes first.
struct Metrics {
    registry: Registry,
    /// Draws sent, by encoding. Indexed by [`encoding_slot`].
    draws: [IntCounter; ENCODINGS],
    /// Draw body bytes, by encoding, which the summary leaves out.
    /// Indexed by [`encoding_slot`].
    draw_bytes: [IntCounter; ENCODINGS],
    /// Bytes written, by channel, also left out of the summary, which
    /// gives display and playback bytes as rates. Indexed by
    /// [`channel_slot`].
    channel_bytes: [IntCounter; CHANNELS],
    frames: IntCounter,
    refreshes: IntCounter,
    streams_created: IntCounter,
    streams_destroyed: IntCounter,
    stream_frames: IntCounter,
    stream_bytes: IntCounter,
    stream_server_drops: IntCounter,
    audio_frames: IntCounter,
    audio_drops: IntCounter,
    audio_starts: IntCounter,
    audio_stops: IntCounter,
    sessions: IntCounter,
    /// Read from the registry at each scrape.
    sessions_live: IntGauge,
    /// Read from the process at each scrape; see [`CPU_REPORTED_US`].
    cpu_seconds: Counter,
    /// Read from the process at each scrape.
    resident_bytes: IntGauge,
}

/// The process's metrics.
static METRICS: LazyLock<Metrics> = LazyLock::new(Metrics::new);

/// Andris's own CPU time, in whole microseconds, as last reported.
///
/// [`process::cpu_time`] gives a total, and a counter only takes an
/// increment, so each scrape reports the difference since the one
/// before.
static CPU_REPORTED_US: AtomicU64 = AtomicU64::new(0);

/// An [`IntCounter`] named `name`, registered with `registry`.
///
/// A name or a help string Prometheus refuses, or two metrics of one
/// name, is a fault in this file rather than anything a run can
/// produce, so each panics here rather than failing every scrape.
fn counter(registry: &Registry, name: &str, help: &str) -> IntCounter {
    let counter = IntCounter::new(name, help).expect("a static name and help are valid");
    register(registry, counter.clone());
    counter
}

/// A floating-point [`Counter`] named `name`, registered with
/// `registry`. Only CPU seconds need one: everything else is counted in
/// whole things.
fn seconds_counter(registry: &Registry, name: &str, help: &str) -> Counter {
    let counter = Counter::new(name, help).expect("a static name and help are valid");
    register(registry, counter.clone());
    counter
}

/// An [`IntGauge`] named `name`, registered with `registry`.
fn gauge(registry: &Registry, name: &str, help: &str) -> IntGauge {
    let gauge = IntGauge::new(name, help).expect("a static name and help are valid");
    register(registry, gauge.clone());
    gauge
}

/// Register `metric`, which must be the only one of its name.
fn register(registry: &Registry, metric: impl prometheus::core::Collector + 'static) {
    registry
        .register(Box::new(metric))
        .expect("each metric registers once, under its own name");
}

/// One [`IntCounter`] for each of `values`, from a family named `name`
/// labelled by `label`, registered with `registry`.
///
/// The children are resolved here rather than at each increment:
/// looking a label up is a hash of its value, and these counters count
/// once per draw and once per message written.
fn labelled<const N: usize>(
    registry: &Registry,
    name: &str,
    help: &str,
    label: &str,
    values: [&str; N],
) -> [IntCounter; N] {
    let family = IntCounterVec::new(Opts::new(name, help), &[label])
        .expect("static metric options are valid");
    register(registry, family.clone());
    values.map(|value| {
        family
            .get_metric_with_label_values(&[value])
            .expect("one label value, as the family was declared with")
    })
}

impl Metrics {
    /// Build every metric and register it.
    fn new() -> Self {
        let registry = Registry::new();
        Self {
            cpu_seconds: seconds_counter(
                &registry,
                "andris_process_cpu_seconds_total",
                "CPU time andris has used, user and system",
            ),
            frames: counter(
                &registry,
                "andris_frames_total",
                "Frames sent for damage the platform reported",
            ),
            refreshes: counter(
                &registry,
                "andris_refreshes_total",
                "Lossless refreshes of areas previously sent as JPEG",
            ),
            streams_created: counter(
                &registry,
                "andris_streams_created_total",
                "Video streams started for a photographic area",
            ),
            streams_destroyed: counter(
                &registry,
                "andris_streams_destroyed_total",
                "Video streams ended",
            ),
            stream_frames: counter(
                &registry,
                "andris_stream_frames_total",
                "Video stream frames sent",
            ),
            stream_bytes: counter(
                &registry,
                "andris_stream_bytes_total",
                "Bytes of video stream frames sent",
            ),
            stream_server_drops: counter(
                &registry,
                "andris_stream_server_drops_total",
                "Video stream frames dropped before being sent",
            ),
            audio_frames: counter(
                &registry,
                "andris_audio_frames_total",
                "Audio frames sent to clients",
            ),
            audio_drops: counter(
                &registry,
                "andris_audio_drops_total",
                "Audio frames dropped because the playback channel fell behind",
            ),
            audio_starts: counter(
                &registry,
                "andris_audio_starts_total",
                "Times the playback stream started after silence",
            ),
            audio_stops: counter(
                &registry,
                "andris_audio_stops_total",
                "Times the playback stream stopped for silence",
            ),
            sessions: counter(
                &registry,
                "andris_sessions_total",
                "Sessions begun since andris started",
            ),
            sessions_live: gauge(
                &registry,
                "andris_sessions_live",
                "Sessions holding the desktop right now",
            ),
            resident_bytes: gauge(
                &registry,
                "andris_process_resident_memory_bytes",
                "Andris's resident set size",
            ),
            draws: labelled(
                &registry,
                "andris_draws_total",
                "Draws sent, by image encoding",
                "encoding",
                ENCODING_LABELS,
            ),
            draw_bytes: labelled(
                &registry,
                "andris_draw_bytes_total",
                "Bytes of draw bodies sent, by image encoding",
                "encoding",
                ENCODING_LABELS,
            ),
            channel_bytes: labelled(
                &registry,
                "andris_channel_bytes_total",
                "Bytes written to clients, by channel",
                "channel",
                CHANNEL_LABELS,
            ),
            registry,
        }
    }

    /// Count a frame, or if `refresh`, a lossless refresh.
    fn frame_sent(&self, refresh: bool) {
        if refresh {
            self.refreshes.inc();
        } else {
            self.frames.inc();
        }
    }

    /// Count one draw of `encoding` whose body was `bytes` long.
    fn draw_sent(&self, encoding: Encoding, bytes: u64) {
        let slot = encoding_slot(encoding);
        self.draws[slot].inc();
        self.draw_bytes[slot].inc_by(bytes);
    }

    /// Count `bytes` written to a `channel` channel. Types andris does not
    /// serve are not counted, as they are not in `Stats` either.
    fn bytes_sent(&self, channel: ChannelType, bytes: u64) {
        if let Some(slot) = channel_slot(channel) {
            self.channel_bytes[slot].inc_by(bytes);
        }
    }

    /// Count one video stream started.
    fn stream_created(&self) {
        self.streams_created.inc();
    }

    /// Count one video stream ended.
    fn stream_destroyed(&self) {
        self.streams_destroyed.inc();
    }

    /// Count one stream frame of `bytes`.
    fn stream_frame_sent(&self, bytes: u64) {
        self.stream_frames.inc();
        self.stream_bytes.inc_by(bytes);
    }

    /// Count one stream frame dropped before it was sent.
    fn stream_server_drop(&self) {
        self.stream_server_drops.inc();
    }

    /// Count one audio frame sent.
    fn audio_frame_sent(&self) {
        self.audio_frames.inc();
    }

    /// Count `frames` of sound that capture dropped.
    fn audio_dropped(&self, frames: u64) {
        self.audio_drops.inc_by(frames);
    }

    /// Count one start of the playback stream.
    fn audio_started(&self) {
        self.audio_starts.inc();
    }

    /// Count one stop of the playback stream.
    fn audio_stopped(&self) {
        self.audio_stops.inc();
    }

    /// Count one session begun.
    fn session_begun(&self) {
        self.sessions.inc();
    }
}

/// Count on the process's metrics; see [`Metrics::frame_sent`].
pub(super) fn frame_sent(refresh: bool) {
    METRICS.frame_sent(refresh);
}

/// Count on the process's metrics; see [`Metrics::draw_sent`].
pub(super) fn draw_sent(encoding: Encoding, bytes: u64) {
    METRICS.draw_sent(encoding, bytes);
}

/// Count on the process's metrics; see [`Metrics::bytes_sent`].
pub(super) fn bytes_sent(channel: ChannelType, bytes: u64) {
    METRICS.bytes_sent(channel, bytes);
}

/// Count on the process's metrics; see [`Metrics::stream_created`].
pub(super) fn stream_created() {
    METRICS.stream_created();
}

/// Count on the process's metrics; see [`Metrics::stream_destroyed`].
pub(super) fn stream_destroyed() {
    METRICS.stream_destroyed();
}

/// Count on the process's metrics; see [`Metrics::stream_frame_sent`].
pub(super) fn stream_frame_sent(bytes: u64) {
    METRICS.stream_frame_sent(bytes);
}

/// Count on the process's metrics; see [`Metrics::stream_server_drop`].
pub(super) fn stream_server_drop() {
    METRICS.stream_server_drop();
}

/// Count on the process's metrics; see [`Metrics::audio_frame_sent`].
pub(super) fn audio_frame_sent() {
    METRICS.audio_frame_sent();
}

/// Count on the process's metrics; see [`Metrics::audio_dropped`].
pub(super) fn audio_dropped(frames: u64) {
    METRICS.audio_dropped(frames);
}

/// Count on the process's metrics; see [`Metrics::audio_started`].
pub(super) fn audio_started() {
    METRICS.audio_started();
}

/// Count on the process's metrics; see [`Metrics::audio_stopped`].
pub(super) fn audio_stopped() {
    METRICS.audio_stopped();
}

/// Count on the process's metrics; see [`Metrics::session_begun`].
pub(super) fn session_begun() {
    METRICS.session_begun();
}

/// Read the gauges, which are only true at the moment they are read:
/// how many sessions are live, and what the process itself costs.
fn read_gauges(registry: &SessionRegistry) {
    METRICS
        .sessions_live
        .set(i64::try_from(registry.len()).unwrap_or(i64::MAX));
    if let Some(cpu) = process::cpu_time() {
        let now = u64::try_from(cpu.as_micros()).unwrap_or(u64::MAX);
        let before = CPU_REPORTED_US.swap(now, Ordering::Relaxed);
        // CPU time is monotonic, so this is the time used since the last
        // scrape. Guarded all the same: a counter cannot take a negative
        // increment, and would panic on one.
        let since = now.saturating_sub(before);
        #[expect(
            clippy::cast_precision_loss,
            reason = "microseconds of CPU time, exact in f64 for 285 years"
        )]
        METRICS.cpu_seconds.inc_by(since as f64 / 1e6);
    }
    if let Some(resident) = process::resident_bytes() {
        METRICS
            .resident_bytes
            .set(i64::try_from(resident).unwrap_or(i64::MAX));
    }
}

/// The metrics in Prometheus text exposition format, with the gauges
/// read first.
fn gather_text(sessions: &SessionRegistry) -> Result<Vec<u8>> {
    read_gauges(sessions);
    let mut buffer = Vec::new();
    TextEncoder::new()
        .encode(&METRICS.registry.gather(), &mut buffer)
        .context("encoding the metrics")?;
    Ok(buffer)
}

/// Answer one request: `GET /metrics` is the exposition, and everything
/// else is a 404. Never fails, so that a bad scrape cannot stop the
/// listener: an encoding error becomes a 500.
async fn handle(
    req: Request<Incoming>,
    sessions: Arc<SessionRegistry>,
) -> std::result::Result<Response<Full<Bytes>>, Infallible> {
    let empty = |status| {
        Response::builder()
            .status(status)
            .body(Full::new(Bytes::new()))
            .expect("a status and an empty body make a valid response")
    };
    if req.method() != Method::GET || req.uri().path() != "/metrics" {
        return Ok(empty(StatusCode::NOT_FOUND));
    }
    let response = match gather_text(&sessions) {
        Ok(body) => Response::builder()
            .status(StatusCode::OK)
            .header("content-type", TextEncoder::new().format_type())
            .body(Full::new(Bytes::from(body)))
            .expect("a status, one header and a body make a valid response"),
        Err(error) => {
            warn!(error = format!("{error:#}"), "gathering the metrics failed");
            empty(StatusCode::INTERNAL_SERVER_ERROR)
        }
    };
    Ok(response)
}

/// Serve `/metrics` on `listener` until the task is dropped.
///
/// Each connection is served in a task of its own, so one scraper that
/// stops reading cannot hold up another, and a connection that fails is
/// logged and left.
///
/// SECURITY: the endpoint is unauthenticated, and says how many clients
/// hold the desktop and how much andris is sending them. It binds
/// whatever `--metrics-address` names, which `config.rs` requires to be
/// loopback unless `--metrics-allow-remote` says otherwise.
pub(super) async fn serve(listener: TcpListener, sessions: Arc<SessionRegistry>) {
    let scrapes = Arc::new(Semaphore::new(MAX_SCRAPES));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                warn!(%error, "the metrics listener could not accept");
                // Running out of file descriptors must not become a
                // busy loop, as it would without this.
                tokio::time::sleep(ACCEPT_ERROR_PAUSE).await;
                continue;
            }
        };
        let Ok(permit) = scrapes.clone().try_acquire_owned() else {
            // Closed rather than queued, so a peer holding every
            // connection open holds no descriptor of andris's for
            // longer than this. At debug, because a peer provokes it
            // at will and the journal is the desktop's.
            debug!(%peer, "a scrape was refused: {MAX_SCRAPES} are already being served");
            drop(stream);
            continue;
        };
        let sessions = sessions.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let serve = service_fn(move |req| handle(req, sessions.clone()));
            let connection = http1::Builder::new()
                // One request per connection: a scraper holds its slot
                // only for the one scrape, and the cap counts scrapes.
                .keep_alive(false)
                // Without a timer hyper applies no timeout at all, so
                // a scraper that connects and says nothing would hold
                // its slot for as long as it liked.
                .timer(TokioTimer::new())
                .header_read_timeout(SCRAPE_HEAD_TIMEOUT)
                .serve_connection(TokioIo::new(stream), serve);
            match tokio::time::timeout(SCRAPE_TIMEOUT, connection).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => debug!(%peer, %error, "a metrics connection ended early"),
                Err(_) => debug!(%peer, "a metrics connection was dropped at its deadline"),
            }
        });
    }
}

/// Bind the metrics listener on `addr`.
pub(super) async fn bind(addr: SocketAddr) -> Result<TcpListener> {
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("--metrics-address {addr} cannot be bound"))?;
    Ok(listener)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    use super::*;

    /// Held by every test that reads the exposition.
    ///
    /// The registry and the counters below are the process's, and
    /// cargo runs these tests in threads of one process: two scrapes at
    /// once would each set the gauges from a registry of their own, and
    /// read the other's figure. Only a scrape touches a gauge, so
    /// taking this for the scrape is enough -- a test elsewhere that
    /// begins a session cannot disturb one held here.
    /// Tokio's rather than the standard library's, because the test
    /// that scrapes over a connection holds it across an await.
    static SCRAPE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// A registry holding no session.
    fn registry() -> Arc<SessionRegistry> {
        Arc::new(SessionRegistry::new(
            NonZeroUsize::new(2).expect("2 is not zero"),
        ))
    }

    /// The whole exposition, as a scrape would read it.
    fn exposition(registry: &SessionRegistry) -> String {
        String::from_utf8(gather_text(registry).expect("the registry encodes"))
            .expect("the exposition is UTF-8")
    }

    /// The value of `name`, which must appear exactly once and carry no
    /// labels.
    fn value(exposition: &str, name: &str) -> f64 {
        let mut found = exposition
            .lines()
            .filter_map(|line| line.strip_prefix(name)?.strip_prefix(' '));
        let value = found.next().unwrap_or_else(|| panic!("{name} is exposed"));
        assert!(found.next().is_none(), "{name} is exposed once");
        value.parse().expect("a metric value is a number")
    }

    /// Ask the endpoint for `path` over a real connection, and give back
    /// the status line and the body.
    async fn get(addr: SocketAddr, path: &str) -> (String, String) {
        let mut stream = TcpStream::connect(addr).await.expect("the endpoint is up");
        let request = format!("GET {path} HTTP/1.1\r\nHost: andris\r\nConnection: close\r\n\r\n");
        stream
            .write_all(request.as_bytes())
            .await
            .expect("the request is written");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .await
            .expect("the response is read");
        let (head, body) = response
            .split_once("\r\n\r\n")
            .expect("a header and a body");
        let status = head.lines().next().expect("a status line").to_string();
        (status, body.to_string())
    }

    /// Counting a draw moves the counters of that encoding alone, so a
    /// dashboard can tell LZ4 bytes from JPEG ones.
    ///
    /// Against a [`Metrics`] of this test's own, not the process's:
    /// every test in this binary shares those and cargo runs them at
    /// once, so only a private one can be asserted on exactly.
    #[test]
    fn a_draw_counts_against_its_own_encoding() {
        let metrics = Metrics::new();
        metrics.draw_sent(Encoding::Lz4, 900);
        metrics.draw_sent(Encoding::Lz4, 100);
        metrics.draw_sent(Encoding::Jpeg, 20);
        let bytes = |e| metrics.draw_bytes[encoding_slot(e)].get();
        let draws = |e| metrics.draws[encoding_slot(e)].get();
        assert_eq!((draws(Encoding::Lz4), bytes(Encoding::Lz4)), (2, 1000));
        assert_eq!((draws(Encoding::Jpeg), bytes(Encoding::Jpeg)), (1, 20));
        assert_eq!((draws(Encoding::Bitmap), bytes(Encoding::Bitmap)), (0, 0));
    }

    /// Each encoding and channel counts under its own label. A slot and
    /// a label that disagreed would put every figure under a
    /// neighbour's name, which the exposition's shape cannot show.
    #[test]
    fn every_slot_counts_under_its_own_label() {
        let metrics = Metrics::new();
        for (encoding, label) in [
            (Encoding::Lz4, "lz4"),
            (Encoding::Bitmap, "bitmap"),
            (Encoding::Jpeg, "jpeg"),
        ] {
            assert_eq!(ENCODING_LABELS[encoding_slot(encoding)], label);
        }
        for (channel, label) in [
            (ChannelType::Main, "main"),
            (ChannelType::Display, "display"),
            (ChannelType::Inputs, "inputs"),
            (ChannelType::Cursor, "cursor"),
            (ChannelType::Playback, "playback"),
        ] {
            let slot = channel_slot(channel).expect("andris serves this channel");
            assert_eq!(CHANNEL_LABELS[slot], label);
            metrics.bytes_sent(channel, 7);
            assert_eq!(metrics.channel_bytes[slot].get(), 7);
        }
    }

    /// A channel andris does not serve has no counter, and bytes on one
    /// are ignored rather than counted against another channel's.
    #[test]
    fn bytes_on_an_unserved_channel_are_not_counted() {
        let metrics = Metrics::new();
        metrics.bytes_sent(ChannelType::Record, 500);
        for counter in &metrics.channel_bytes {
            assert_eq!(counter.get(), 0);
        }
    }

    /// A `Stats` call, and the process counter it must move.
    type Forwarding<'a> = (
        &'a str,
        &'a IntCounter,
        &'a dyn Fn(&super::super::stats::Stats),
    );

    /// Every `Stats` method that counts forwards to the process's
    /// counters. The figures are only compared with themselves, since
    /// another test may move them in between.
    #[test]
    fn stats_methods_reach_the_process_counters() {
        use super::super::stats::Stats;
        let stats = Stats::default();
        let checks: [Forwarding; 12] = [
            ("frame_sent", &METRICS.frames, &|s| s.frame_sent(false)),
            ("frame_sent(refresh)", &METRICS.refreshes, &|s| {
                s.frame_sent(true)
            }),
            (
                "draw_sent",
                &METRICS.draws[encoding_slot(Encoding::Jpeg)],
                &|s| s.draw_sent(Encoding::Jpeg, 7),
            ),
            (
                "draw_sent bytes",
                &METRICS.draw_bytes[encoding_slot(Encoding::Jpeg)],
                &|s| s.draw_sent(Encoding::Jpeg, 7),
            ),
            (
                "bytes_sent",
                &METRICS.channel_bytes[channel_slot(ChannelType::Display).unwrap()],
                &|s| s.bytes_sent(ChannelType::Display, 7),
            ),
            ("stream_created", &METRICS.streams_created, &|s| {
                s.stream_created(1_000)
            }),
            ("stream_destroyed", &METRICS.streams_destroyed, &|s| {
                s.stream_destroyed()
            }),
            ("stream_frame_sent", &METRICS.stream_frames, &|s| {
                s.stream_frame_sent(64)
            }),
            ("stream_server_drop", &METRICS.stream_server_drops, &|s| {
                s.stream_server_drop()
            }),
            ("audio_frame_sent", &METRICS.audio_frames, &|s| {
                s.audio_frame_sent()
            }),
            ("audio_dropped", &METRICS.audio_drops, &|s| {
                s.audio_dropped(3)
            }),
            ("audio_started", &METRICS.audio_starts, &|s| {
                s.audio_started()
            }),
        ];
        for (name, counter, call) in checks {
            let before = counter.get();
            call(&stats);
            assert!(counter.get() > before, "{name} did not forward");
        }
        let before = METRICS.audio_stops.get();
        stats.audio_stopped();
        assert!(
            METRICS.audio_stops.get() > before,
            "audio_stopped did not forward"
        );
    }

    /// Every counter a session records is in the exposition, which is
    /// what makes `stats.rs`'s `LEFT_OUT` true: those figures leave the
    /// summary because they are here, not because they go nowhere.
    #[test]
    fn the_exposition_carries_the_counters_the_summary_leaves_out() {
        let _scraping = SCRAPE.blocking_lock();
        let text = exposition(&registry());
        for name in [
            "andris_draw_bytes_total",
            "andris_channel_bytes_total",
            "andris_draws_total",
            "andris_frames_total",
            "andris_sessions_total",
            "andris_sessions_live",
            "andris_process_resident_memory_bytes",
        ] {
            assert!(text.contains(name), "{name} is not in the exposition");
        }
        for label in ENCODING_LABELS {
            assert!(
                text.contains(&format!("andris_draw_bytes_total{{encoding=\"{label}\"}}")),
                "the {label} encoding has no series"
            );
        }
        for label in CHANNEL_LABELS {
            assert!(
                text.contains(&format!(
                    "andris_channel_bytes_total{{channel=\"{label}\"}}"
                )),
                "the {label} channel has no series"
            );
        }
    }

    /// The live gauge follows the registry, and the total does not fall
    /// back when a session ends: a counter that went backwards would
    /// read as a restart to whatever is scraping.
    ///
    /// The total is only ever compared with itself, never with a figure
    /// counted here, because every session any test begins counts
    /// towards it.
    #[test]
    fn the_session_gauge_falls_and_the_counter_does_not() {
        let _scraping = SCRAPE.blocking_lock();
        let registry = registry();
        let session = registry
            .begin("127.0.0.1:5900".parse().expect("a valid address"))
            .expect("a slot is free");
        let during = exposition(&registry);
        assert_eq!(value(&during, "andris_sessions_live"), 1.0);
        let begun = value(&during, "andris_sessions_total");
        assert!(begun >= 1.0, "a session began and was not counted");
        registry.end(&session);
        let after = exposition(&registry);
        assert_eq!(value(&after, "andris_sessions_live"), 0.0);
        assert!(
            value(&after, "andris_sessions_total") >= begun,
            "the sessions counter fell when a session ended"
        );
    }

    /// A scrape reads the exposition, and anything else is a 404 rather
    /// than the metrics under another name.
    #[tokio::test]
    async fn the_endpoint_serves_metrics_and_nothing_else() {
        let _scraping = SCRAPE.lock().await;
        let listener = bind("127.0.0.1:0".parse().expect("a valid address"))
            .await
            .expect("a loopback port is free");
        let addr = listener.local_addr().expect("the listener has an address");
        tokio::spawn(serve(listener, registry()));

        let (status, body) = get(addr, "/metrics").await;
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
        assert!(body.contains("andris_draw_bytes_total"), "{body}");

        let (status, body) = get(addr, "/").await;
        assert!(status.starts_with("HTTP/1.1 404"), "{status}");
        assert!(body.is_empty(), "{body}");
    }

    /// Only a GET is answered: a scrape is a read, and anything else
    /// gets the same 404 as an unknown path rather than the metrics.
    #[tokio::test]
    async fn only_a_get_is_answered() {
        let _scraping = SCRAPE.lock().await;
        let listener = bind("127.0.0.1:0".parse().expect("a valid address"))
            .await
            .expect("a loopback port is free");
        let addr = listener.local_addr().expect("the listener has an address");
        tokio::spawn(serve(listener, registry()));

        let mut stream = TcpStream::connect(addr).await.expect("the endpoint is up");
        stream
            .write_all(b"POST /metrics HTTP/1.1\r\nHost: andris\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .expect("the request is written");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .await
            .expect("the response is read");
        assert!(response.starts_with("HTTP/1.1 404"), "{response}");
        assert!(
            !response.contains("andris_draw_bytes_total"),
            "a POST was served the metrics: {response}"
        );
    }

    /// Rubbish on one connection does not stop the listener answering
    /// the next, and a connection that says nothing is closed rather
    /// than held: without a timer hyper applies no timeout at all.
    #[tokio::test(start_paused = true)]
    async fn a_silent_scraper_is_closed_and_the_listener_carries_on() {
        let _scraping = SCRAPE.lock().await;
        let listener = bind("127.0.0.1:0".parse().expect("a valid address"))
            .await
            .expect("a loopback port is free");
        let addr = listener.local_addr().expect("the listener has an address");
        tokio::spawn(serve(listener, registry()));

        let mut idle = TcpStream::connect(addr).await.expect("the endpoint is up");
        // The clock is paused, so this is the deadline passing rather
        // than half a minute of waiting.
        tokio::time::sleep(SCRAPE_HEAD_TIMEOUT + Duration::from_secs(1)).await;
        let mut drained = Vec::new();
        idle.read_to_end(&mut drained)
            .await
            .expect("the idle connection is readable");
        assert!(
            drained.is_empty() || drained.starts_with(b"HTTP/1.1 408"),
            "a silent scraper was neither closed nor told it timed out: {:?}",
            String::from_utf8_lossy(&drained)
        );

        let (status, body) = get(addr, "/metrics").await;
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
        assert!(body.contains("andris_draw_bytes_total"), "{body}");
    }

    /// The cap holds: with every slot taken by a connection that says
    /// nothing, the next is closed unanswered, and a freed slot serves.
    #[tokio::test]
    async fn connections_beyond_the_cap_are_closed_unanswered() {
        let _scraping = SCRAPE.lock().await;
        let listener = bind("127.0.0.1:0".parse().expect("a valid address"))
            .await
            .expect("a loopback port is free");
        let addr = listener.local_addr().expect("the listener has an address");
        tokio::spawn(serve(listener, registry()));

        let mut held = Vec::new();
        for _ in 0..MAX_SCRAPES {
            held.push(TcpStream::connect(addr).await.expect("the endpoint is up"));
        }
        // The accept loop is single-threaded in order, so once a probe
        // beyond the cap is closed every held slot has been taken.
        let mut refused = TcpStream::connect(addr)
            .await
            .expect("the kernel accepts it");
        // Prompt closure is the point: a probe that was admitted would
        // sit until the head timeout.
        let mut drained = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), refused.read_to_end(&mut drained))
            .await
            .expect("the refused connection was held rather than closed")
            .expect("the refused connection is readable");
        assert!(
            drained.is_empty(),
            "a refused scrape was answered: {drained:?}"
        );

        drop(held.pop());
        // The permit returns when the server notices the close.
        let mut status = String::new();
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            status = get(addr, "/metrics").await.0;
            if status.starts_with("HTTP/1.1 200") {
                break;
            }
        }
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
    }
}
