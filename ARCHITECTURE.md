# Architecture

This document is the map of andris: its components and how data
moves between them, how it relates to the repositories around it, and
the design commitments behind it. The documentation index is
[`docs/index.md`](docs/index.md); how to run andris is in
[`docs/running.md`](docs/running.md), and how to build, test and land
a change is in [`docs/development.md`](docs/development.md).
[`docs/reading-guide.md`](docs/reading-guide.md) gives an order to read
the code in, and what to look at in each file.

## Components

Andris is one crate, `andris`: a library with a thin binary
(`main.rs`) that parses the command line and logs to stderr. The
server (`andris/src/server/`) knows SPICE and nothing of X11; the
platform (`andris/src/platform/`) knows the desktop and nothing of
SPICE.

| Component | Where | What it does |
|-----------|-------|--------------|
| Configuration | `config.rs` | Command-line options and the checks across them: the TLS options go together, a plain listener must be loopback, the ticket file and TLS key must be private to andris's user, and the ticket at most 60 bytes |
| Listener and link | `server/mod.rs`, `link.rs`, `tls.rs` | One accept task per listener. A connection holds a handshake permit and a slot for its source address while it links and authenticates with the ticket, with a time limit on every step and a delay before a wrong ticket is refused. How many slots one address may hold shrinks as the permit pool fills, so holding the pool closed costs an attacker many addresses rather than two; `docs/running.md` has the numbers. With TLS configured the plain listener only redirects clients to the TLS listener, under its own permits |
| Session registry | `server/session.rs` | Holds the sessions being served, up to `--max-clients`. A main-channel link that authenticates begins a session; at the cap it evicts the one quiet longest, whose main channel tells its client why before the session ends; secondary channels must name the session's id. The session carries the mouse mode and a cancel signal every channel task races against, and holds one channel of each type: a new link of a type replaces the old channel. [`docs/several-clients.md`](docs/several-clients.md) has the rules that hold once more than one client is being served |
| Channel framing | `server/channel/`, `opcodes.rs` | Mini-header message framing, the messages every channel shares, and the ack window (`channel/ack.rs`). Each channel sends only variants of its own opcode enum |
| Main channel | `server/main_channel.rs`, `server/agent.rs` | `INIT`, the channel list, mouse mode and pings. `agent.rs` plays the guest agent on the main channel, since andris runs inside the desktop it exports: agent flow control, the clipboard (`CLIPBOARD` as UTF-8 text, both ways, and from one client to the others through each session's own mailbox, since the desktop cannot report back text andris put there) and monitors config, which becomes a resize request to the platform, refused while more than one client holds the desktop |
| Display channel | `server/display.rs`, `stats.rs` | The primary surface; the loop that turns damage into frames under the frame-rate cap, the ack window and the byte budget (see `docs/running.md#pacing-a-slow-link`); the scrub; the lossless refresh of JPEG areas; the video stream's lifecycle; the client's compression preference; and the per-session metrics |
| Metrics | `server/metrics.rs` | The process-wide Prometheus counters and the `/metrics` endpoint `--metrics-address` opens, on a listener of its own because the exposition is unauthenticated. `stats.rs`'s methods increment both a session's counters and these, so what a session records is what a scrape reads, summed over every session the process has had; nothing is labelled by session. [`docs/running.md`](docs/running.md) lists the metrics |
| Updates | `server/updates/` | Keeps a shadow of what the client was last sent, compares each capture with it tile by tile, merges the changed tiles into a capped number of rectangles, splits any too large to draw in one message, cuts a rectangle along its tiles where their content differs so that no draw sends text as part of a photograph, and encodes each part from the shadow as JPEG (photographic areas, when the client leaves the choice to the server), LZ4 or an uncompressed bitmap. Its heat map finds the area that keeps changing like a photograph, and its stream module owns the H.264 stream for that area: the frames, the encoder and its rate control. [`docs/running.md`](docs/running.md) has the tile size and the caps |
| Inputs channel | `server/inputs.rs`, `keymap.rs` | Decodes set-1 scancodes to evdev codes, tracks lock keys, applies pointer events according to the mouse mode |
| Cursor channel | `server/cursor.rs` | Sends each cursor shape the platform reports as an alpha cursor |
| Playback channel | `server/playback.rs` | Sends the desktop's sound: `MODE` first, then `START`, `DATA` and `STOP`, as Opus or raw PCM by the client's capabilities. A gate that watches for digital silence starts and stops the stream. Frames are stamped on the clock the video uses. It opens capture when the channel links, and a failed capture leaves the channel linked and silent |
| Platform traits | `platform/mod.rs`, `damage.rs`, `input.rs`, `resize.rs` | `DisplayGeometry`, `ScreenSource`, `InputSink`, `CursorSource`, `DisplayControl` (resize the desktop, or refuse), `Clipboard` (the desktop's clipboard text, read only while a client is asking for it: `Clipboard::follow` and `Clipboard::unfollow`, paired as a `ClipboardLease` the session's agent holds, so nothing is read before the first client or after the last; absent under `--no-clipboard`, where the X11 platform does not start its clipboard connection at all) and `AudioSource` (the desktop's sound, as 10 ms frames of 48 kHz stereo; absent under `--no-audio`), bundled as a `Platform`. They use no SPICE types, and keys cross them as Linux evdev codes. `ScreenSource` captures rectangles or the whole desktop, and hands each subscriber the damage reported since it last took some, as a region of tiles. Beside the traits sit the two pieces every backend needs and none should hold its own copy of: the bound on an input queue (`input.rs`) and what a resize decides before anything is asked of a desktop (`resize.rs`) |
| PulseAudio capture | `platform/pulse/` | The X11 platform's `AudioSource`: records a sink's monitor (by default `@DEFAULT_MONITOR@`) over the PulseAudio protocol, which PipeWire's `pipewire-pulse` also serves, on its own thread. It stamps each frame with its capture time, never earlier than the one before, and queues eight frames, dropping the oldest when full. It loads `libpulse0` at run time, through hand-written bindings (`ffi.rs`, another of the crate's `unsafe` modules), rather than linking it, so andris without libpulse starts and serves without sound |
| Synthetic platform | `platform/synthetic/` | A deterministic test pattern that reports damage as it moves, an input sink that records events, one cursor shape, a resizable pattern that can be made to refuse resizes, an in-memory clipboard, and a tone that is on for two seconds and off for two; for tests, load testing and `--platform synthetic` |
| qemu platform | `platform/qemu/` | Behind the `qemu` cargo feature, off by default: a qemu guest's screen from qemu's D-Bus display. Attaches over QMP, then registers a display listener that takes the screen as shared memory or as pixels in each message, copies each change into its own framebuffer and reports it as damage, and takes the guest's cursor shape. Sends keys and mouse events back to the console's keyboard and mouse. A watchdog thread of its own re-registers the listener when the copies stop keeping up, since qemu queues display messages to a listener that is not draining them without bound, in its own memory. One head, no GPU scanout, and no resize, clipboard or sound. [`docs/running.md`](docs/running.md) covers running it, and [`docs/reading-guide.md`](docs/reading-guide.md) the code and its `unsafe` mapping |
| X11 platform | `platform/x11/` | XDamage on the root window, MIT-SHM capture through a shared memfd with `GetImage` as the fallback, XTEST input, XFIXES cursor and XKB key names, each on its own connection and thread; the clipboard's thread is not started under `--no-clipboard`. The MIT-SHM mapping is one of andris's three `unsafe` modules, because mapping memory that other processes write into cannot be expressed in safe Rust. The input queue is bounded, with room kept for releases, and an X server andris cannot read as BGRX is refused. [`docs/running.md`](docs/running.md) covers the capture paths, and [`docs/reading-guide.md`](docs/reading-guide.md) the threads and the `unsafe` |

Around the code: `Makefile` and `.devcontainer/` run cargo in a
container; `scripts/e2e.sh` drives the end-to-end test, and
`scripts/e2e-kerbside.sh` (`make e2e-kerbside`, with
`scripts/kerbside-lane/`) runs it through kerbside's demo stack;
`scripts/build-andris-wheel.sh` builds the manylinux wheel that
`pipx install andris` installs, and `andris install-unit`
(`andris/src/install.rs`) writes the systemd user unit from
`packaging/systemd/` for whichever binary runs it;
`.github/workflows/` holds the two-tier CI and the release workflow,
whose scripts [`docs/releasing.md`](docs/releasing.md) describes;
`docs/plans/` holds the plans; `AGENTS.md` carries conventions for AI
coding assistants; `PLAN-TEMPLATE.md` and `PUSH-AUDIT.md` are the
planning template and the pre-push audit runbook.

### How a frame reaches the wire

1. **Damage.** The X11 platform subscribes to XDamage on the root
   window. Each subscriber (the display channel is one) is handed the
   damage reported since it last took some, as a region of tiles.
   Damage that arrives while a frame cannot start merges into
   the pending region; pixels are never queued.
2. **When to capture.** The display channel starts a frame only when
   damage is pending, at least `--frame-interval-ms` has passed since
   the last frame, the ack window has room, and the byte budget has room
   for a frame of the last one's size. A still desktop
   captures no frames.
3. **Capture.** It captures the region's rectangles through
   `ScreenSource`, on a blocking thread, as BGRX: with `ShmGetImage`
   into a shared memfd when MIT-SHM 1.2 is available, otherwise with
   `GetImage`.
4. **Shadow comparison.** The update encoder compares the capture,
   one tile at a time, with its shadow of what the client was last
   sent, and copies the changed tiles into the shadow.
5. **Rectangles and encoding.** It merges the changed tiles into a
   capped number of rectangles, and cuts a rectangle along its tiles
   where their content differs, so that no draw sends text as part of
   a photograph. Each part becomes one `DRAW_COPY` from the shadow, as
   JPEG when its tiles look photographic and the client leaves
   compression to the server, otherwise as LZ4, or as an uncompressed
   bitmap when LZ4 would not help or the client asked for none.
6. **Frame end.** A `MARK` ends the frame. The ack window counts
   messages and holds back the next frame while the client is too far
   behind; changes merge meanwhile, and one frame then catches it up.

Two background jobs feed the same loop. The scrub re-reads the desktop
a slice at a time, compares it with the shadow, and adds any
difference to the pending damage, catching changes the X server did
not report. The lossless refresh resends, as a frame of its own, tiles
that went out as JPEG once they have been still for a while, so a still
screen ends up exact. A capture of a new size re-creates the surface
first. [`docs/running.md`](docs/running.md) describes what an operator
sees of all this.

**The stream path.** The heat map (`server/updates/heat.rs`) records per
tile when it changed and whether it went out as JPEG, and the two come
from different places: the change times are the platform's, drained from
the damage hub at the rate the platform reports them, while each frame
the display channel sends supplies the JPEG verdict, settling in place
the change the platform had already recorded. A frame records
a change of its own only where no platform damage preceded it: the tiles
the scrub found, and the first frame of a new or resized surface. Counting
the changes rather than the frames is what lets a desktop changing faster
than andris can send start a stream at all. A cluster of tiles that has
changed often enough within the window without a long gap, partly as
JPEG, becomes a stream (`server/updates/stream.rs`) if the client has the
H.264 capabilities. [`docs/running.md`](docs/running.md) has the
trigger's numbers. While it lives, damage inside its
rectangle is not encoded as draws: the whole rectangle is captured
into the shadow and sent as one H.264 `STREAM_DATA`, the encoding run
on the blocking pool, while damage outside takes the path above.
The client's reports and the ack window adjust the bitrate. After a
second without change, or when the changing area outgrows the
rectangle, the stream is destroyed and its tiles are due at once for
the lossless refresh, so the area is exact again.
[Video streams](docs/running.md#video-streams) gives the rules and
numbers.

### How sound reaches the wire

1. **Link.** A client links the playback channel. Andris picks Opus if
   the client has the capability and raw PCM if not, sends `MODE`, and
   opens the platform's `AudioSource`.
2. **Capture.** The PulseAudio thread reads the sink's monitor in
   fixed frames and pushes them, stamped, into a short queue. When the
   queue is full the oldest frame is dropped.
3. **Gate.** The channel task takes frames as they arrive. A run of
   silent frames ends the stream with `STOP`; the next frame with
   sound begins it again with `START`.
4. **Send.** Each frame goes out as `DATA`, encoded or raw. There is
   no ack window and no timer: the sound server's clock paces it, and
   a client that falls behind loses frames rather than gaining delay.

[Audio](docs/running.md#audio) gives the rules and numbers.

### How a key reaches the X server

The inputs channel receives set-1 scancode bytes, and its `KeyDecoder`
turns them into evdev key codes, handling the `E0` and `E1` prefixes.
They cross the platform seam as `InputEvent`s to the `InputSink`, which
only queues them. The X11 backend's input thread maps each evdev code to
an XKB key name through a table generated from xkeyboard-config, finds
the keycode the attached X server uses for that name (read once with
XKB `GetNames` at startup), and sends the press or release to the
server with XTEST. Using names rather than numbers is what makes keys
land correctly whichever keycode set the server was configured with.

A key that reaches the server can still be dropped by the desktop's
input method, so as the inputs channel opens it reads the methods the
desktop advertises and warns about any that nothing owns; see
[running.md](docs/running.md).

When the platform reports the desktop gone, as the X11 platform does
when its connection to the X server drops, the process closes its
clients and exits with a non-zero status, so a supervisor can restart
it against the next session.

## Relationship to ryll and kerbside

Andris is the third member of a SPICE trio in the shakenfist
organisation, and most of its protocol knowledge is meant to come
from the other two rather than be written again here.

| Repository | Role | What andris takes from it |
|------------|------|---------------------------|
| [ryll](https://github.com/shakenfist/ryll) | SPICE client, and the home of the shared `shakenfist-spice-*` crates | `shakenfist-spice-protocol`: the link handshake and ticket authentication, which already implement the server role; message constants; the `logging::message_names` tables. `shakenfist-spice-compression`: the LZ4 image encoder. Ryll is also the reference client andris is tested against, by `make e2e`. |
| [kerbside](https://github.com/shakenfist/kerbside) | SPICE proxy | The constraints on what andris may say. Kerbside authenticates to a backend with SPICE ticket auth, offers clients spice-server's channel capability set, and terminates a session on any message type absent from ryll's `logging::message_names`. Its proxy already consumes `shakenfist-spice-protocol` for the server role. |

The boundaries that follow from this:

- **Wire types live in ryll, not here.** Andris must not depend on
  `shakenfist-spice-renderer`, ryll's client substrate, so the message
  structures it needs live in `shakenfist-spice-protocol`, with
  writers, where kerbside can use them too.
- **Encoders live in ryll, not here.** An encoder belongs beside the
  decoder it round-trips against, in `shakenfist-spice-compression`.
- **Kerbside compatibility is by construction.** Because andris only
  emits what ryll models, a message andris can send is one kerbside
  already accepts.

The intended deployment is ryll connecting to kerbside, and kerbside
connecting to andris, which is attached to the X server of an
existing desktop session. Kerbside's static console source can front
andris today; [`docs/running.md`](docs/running.md) shows how. Ryll
also connects to andris directly.

Andris pins ryll's crates to one revision in `Cargo.toml`, and
`make ryll-headless` builds the client for the end-to-end test at the
same revision.

## Design commitments

These are the commitments of
[`docs/plans/PLAN-x11-desktop.md`](docs/plans/PLAN-x11-desktop.md),
which is the authority for the reasoning and for what is still to be
built.

- **Attach, do not own.** Andris connects to a running X server as
  an ordinary client of the session user's display. It never starts
  or configures the desktop.
- **Pixels, not draw ops.** Capture is pixel reads, sent as
  `DRAW_COPY` images, with no QXL draw-op emulation. Damage says
  where to look, and comparing with what the client was last sent
  says what to send. An area that keeps changing like a video is the
  exception: it goes as an H.264 stream.
- **Platform seams.** Capture, input injection, the cursor, display
  control, the clipboard and audio sit behind traits, with an X11
  implementation, a qemu one behind the `qemu` feature, and a
  synthetic one used by the tests, so that a Wayland backend can be
  added later without restructuring.
- **Ryll is the reference client.** Images are JPEG, LZ4 or
  uncompressed, and video streams are H.264; other SPICE clients work
  only where they support those encodings.
- **A bounded number of clients.** At most `--max-clients` hold the
  desktop, three by default; past that, the longest-quiet is evicted
  for the new one, and a client that stops answering loses its slot
  on a deadline. What the clients then share, and how, is in
  [`docs/several-clients.md`](docs/several-clients.md).
- **Linux only.** A single binary crate with a module per backend.
