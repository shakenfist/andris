# wayland-spike

A spike that asks a Wayland compositor whether it can serve a SPICE server
through `xdg-desktop-portal`, and reports what it answered.

Its central question is damage: when the compositor shares a screen, does the
damage metadata on the PipeWire buffers tell the truth about what changed?
That is `capture`, and the three numbers it reports are below. Four more
subcommands ask the rest of what a backend would need -- `input`, `clipboard`,
`cursor` and `persist` -- and each reports facts rather than a verdict.

Every subcommand opens a single session that is a
`org.freedesktop.portal.RemoteDesktop` session, and, where the question needs
pixels, an `org.freedesktop.portal.ScreenCast` session on the same handle.

This is not part of andris. It is not a member of the repository's cargo
workspace, has a `Cargo.lock` of its own, and nothing it depends on reaches
`andris/Cargo.toml`, `make`'s devcontainer, the default build or the published
wheel. The reason is the `pipewire` crate: it needs libpipewire and libspa
headers, `cc`, `system-deps` and libclang at build time, which is exactly what
andris avoids by loading `libpulse` at run time instead of linking it. `ashpd`
and `reis`, which carry the portal and libei sides, are pure Rust and need no C
library at build or run time -- so `libei1` and `libeis1` being installed is
beside the point.

## What it measures

| Number | What it is |
|--------|------------|
| Arrival | On how many of the measured buffers `SPA_META_VideoDamage` was present at all. |
| Coarseness | The area of the union of the reported damage rectangles over the negotiated stream area. At or near 1.0 for a small change means the compositor reported the whole screen. |
| Soundness | How many 64x64 tiles changed between consecutive buffers but lie outside every reported damage rectangle. |

Soundness is the number this exists for. Whole-screen damage is a cost
problem: a server pays for a capture and a compare it did not need, but the
client sees correct pixels. Damage that omits a changed region is a
correctness problem: a server that trusted it would never look at that region,
and the client would hold stale pixels. The number is zero or it is a bug.

Two things to know when reading it:

- **Arrival cannot tell the paths apart.** Mutter populates the metadata on
  every recorded frame from every source. Only the geometry differs, so
  "metadata present" is not evidence of real damage tracking.
- **A buffer with no damage metadata is read as the whole frame having been
  reported**, which is all a client could assume. It is counted in arrival
  separately, so "no metadata" is never read as "metadata saying everything
  changed".

### Damage slots

Mutter advertises `SPA_META_VideoDamage` as a choice range from 32 rectangles
down to 1, and collapses the array to a single whole-frame region when it has
more rectangles than slots. A client that negotiates one slot therefore sees
whole-frame damage from every source, including a virtual one, which looks
exactly like the bug under investigation. So the spike asks for all 32 and
reports both numbers: `damage_slots_requested` and `damage_slots_negotiated`,
the latter read off the buffer the compositor actually sent.

That is not the whole check. When the compositor runs out of slots it logs

```
Not enough buffers (%d) to accommodate damaged regions (%d)
```

as a `g_warning` before collapsing the array. That goes to the compositor's
own log, not to this process, so a reader seeing one whole-frame rectangle has
to look there to tell slot starvation from a source that never had a redraw
clip: `journalctl /usr/bin/gnome-shell`, or the stderr of a compositor started by
hand.

### Corrupted chunks

A cursor-only frame carries no pixels: the chunk size is zero and
`SPA_CHUNK_FLAG_CORRUPTED` is set, and the buffer's damage array still holds
whatever the previous frame on that buffer wrote. Such buffers are skipped and
counted as `corrupted_skipped`, never measured, so a stale damage array is
never attributed to a frame that changed nothing.

## Building it

Cargo never runs on the host. `build.sh` builds a Debian 13 image with the
PipeWire and libspa headers, `clang` and a Rust toolchain, resolves and
downloads the crates with the network up, then formats, lints, tests and
compiles with the network severed and the checkout read-only, and drops the
binary beside the crate:

```
scripts/wayland-spike/build.sh
```

It needs nothing on the host but Docker, and writes only
`scripts/wayland-spike/{target,.cargo-cache,wayland-spike}`, all of which are
git-ignored. The binary it produces links `libpipewire-0.3.so.0` and runs on
the host.

This is the only thing that checks the crate. The repository's `rust-check`
pre-commit hook excludes `scripts/wayland-spike/` -- `scripts/check-rust.sh`
runs `cargo fmt` and clippy over the workspace in the andris-dev image, and
this crate is in neither -- and no CI job builds the spike, so `cargo fmt
--check`, clippy with `-D warnings` and the tests run here or nowhere. Run it
before committing a change to the crate.

## Running it

The binary runs on the host, in the session being measured, because the host
is the subject. It needs a compositor session the portal can serve: with none,
`xdg-desktop-portal` exports neither ScreenCast nor RemoteDesktop, and every
subcommand says which interfaces are missing and exits 1 without touching
anything. Each subcommand asks only for the interfaces its own question needs,
so the diagnostic differs: `input` names RemoteDesktop alone, `clipboard` names
RemoteDesktop and Clipboard, and the three that want pixels also name
ScreenCast.

`session.sh` beside this README starts a headless session to measure against,
with the host's own X desktop walled off from the compositor. Start one by
hand instead and an X desktop exported from the same host silently stops
taking keyboard input; pass `none` as its second argument for a session with no pre-created monitor. The script's header and `docs/wayland.md` say why.

The JSON report goes to stdout and a human summary to stderr, so the two can
be separated. Exit codes are the same across subcommands: 0 when the question
was answered, 1 when something failed, 2 for a usage error, and 3 when it ran
but the answer was incomplete -- fewer frames than asked for, no input
injected, no cursor image, no restore token -- in which case the report is
still on stdout and says what it did see.

### At the console, in a session nobody here created

`session.sh` measures a compositor the spike started. The question a product
turns on is the opposite one: a session a person logged into at the machine's
own screen, on a physical monitor. `console.sh` runs the measurements against
whatever session it is launched from, and needs nothing but that session and
the binary from `build.sh`.

At the machine, with no second person or machine:

1. Log in at the physical monitor's login screen choosing **GNOME** (the
   Wayland one; not "GNOME on Xorg", not Xfce). Remote desktop and SSH logins
   are not this session and are refused.
2. Open a terminal in it, `cd` to this checkout, and type

   ```
   ./scripts/wayland-spike/console.sh
   ```

   A login starts in the home directory, so the path has to be the
   checkout's; the script finds the binary beside itself.

3. Answer the consent dialog that appears on that screen within a few
   seconds: share the screen, allow remote control. The cursor step says so on screen:
   move the pointer over windows with different cursors for a minute and a
   half. The clipboard step comes last and asks for a second consent
   dialog, because it runs without the stored token so as not to spend it;
   answer it too. Every other step runs unattended.

It prints the path of its report, which is under the state directory, not the
checkout. A step that fails does not stop the next: the clipboard is expected
to answer `Invalid state`, and that must not cost the damage numbers.

After a reboot, log in the same way and run `./scripts/wayland-spike/console.sh
replay` from the checkout. It reports whether the stored restore token survived before it
reports whether the portal honoured it, because a missing file and a refused
token are different answers. A dialog appearing means it was not honoured;
nothing in the protocol says so, so note it.

Three things the script checks or works around, because each wastes a trip:

- **It refuses anything but a seat0, Wayland session**, and says what it found
  instead. An X11 or RDP shell fails in seconds.
- **`systemd --user` is per user, not per session.** The console login and an
  RDP desktop of the same user share one session bus and one
  `xdg-desktop-portal`, so the spike needs no environment of its own. That
  portal was started before the console login, though, and exports
  ScreenCast and RemoteDesktop only if it found a backend then. The script
  checks for both and, if they are missing, says to run `systemctl --user
  restart xdg-desktop-portal` rather than failing later in every subcommand.
- **The stimulus is `xterm`, not `gnome-terminal`.** `gnome-terminal` hands
  its window to the terminal server already on the user's bus, which belongs to
  the other desktop. The headless runs recorded in `docs/wayland.md` used
  `gnome-terminal`; an Xwayland window is a different client of the same
  compositor, so say so beside the numbers.

Environment variables:

- `CLIPBOARD_INBOUND_SECONDS` (default 0): the clipboard's inward half needs
  somebody to copy text while it waits, so it is skipped;
  `CLIPBOARD_INBOUND_SECONDS=20 ./scripts/wayland-spike/console.sh` runs it.
- `CURSOR_TIMEOUT_SECONDS` (default 90): how long the cursor step waits for a
  cursor image, which arrives only when the pointer changes shape.
- `RUN_CEILING` (default 1800 seconds): bounds a hang and is not a pace. A step
  killed at the ceiling has probably lost the stored grant, so re-run `persist`
  and answer its dialog before rebooting for the replay half; the token
  paragraphs below explain why.
- `CONSOLE_SKIP_SEAT_CHECK=1`: drops the whole logind-side block (seat0,
  Remote and Type=wayland). The environment-side Wayland and compositor checks still apply, and a run with it set is not the
  physical-monitor measurement.

`all` mode starts with `persist --no-replay`, so it always asks for a fresh
consent rather than replaying a token an earlier run left behind. Each step's
JSON report is also kept beside the text report as `<step>-<stamp>.json`.

### `capture`: the three damage numbers

```
scripts/wayland-spike/wayland-spike capture --frames 60
```

| Option | Default | What it does |
|--------|---------|--------------|
| `--frames N` | 60 | How many buffers carrying pixels to measure. Soundness needs two, since it compares consecutive buffers. |
| `--source monitor\|window\|virtual` | `monitor` | Which kind of source to ask the portal to share. |
| `--cursor hidden\|embedded\|metadata` | `hidden` | Where the cursor goes. |
| `--damage-slots N` | 32 | How many damage rectangles to negotiate room for. |
| `--buffers N` | 2 to 16 | Negotiate exactly N buffers. `--buffers 1` is the partial-write check for a non-zero soundness result: a compositor cannot be half way through filling a second buffer if there is none. |
| `--timeout-seconds N` | 30 | How long to wait for the frames before giving up. |
| `--token-path PATH` | the path `persist` writes | Replay a stored restore token, so a consent already given is reused rather than asked for again. |
| `--no-token` | off | Replay no token and ask for no persistence. Every such run needs its own consent. |
| `--pipewire-node ID` | - | Read this node on the user's own PipeWire daemon and open no portal session at all. |
| `--json PATH` | - | Write the JSON report here as well as to stdout. |

Leave `--cursor` at `hidden` unless the question is about the cursor. With the
cursor embedded in the stream, moving it puts pixels on the screen that the
compositor need not report as damage, and those show up as changed tiles
outside the reported damage -- a soundness failure manufactured by the
measurement rather than found by it.

```
scripts/wayland-spike/wayland-spike capture --frames 60 > capture.json
```

Every subcommand that opens a session takes `--token-path` and `--no-token`,
and by default they all replay the same token. That is the difference between
one consent dialog and one per run, and it matters more than it looks: the
portal deletes a replayed token's stored grant the moment `SelectDevices`
consumes it and writes one back only when the session is *closed*, so a run
that is killed between those two points loses the grant and the next run gets
a dialog. Let a run finish.

`--pipewire-node` is a self-test rather than a measurement. It connects to the
user's own PipeWire daemon the way the portal does -- a connected socket,
handed over as a file descriptor -- and reads the node named, with no portal
session, no consent and no compositor. Any video producer will do, and nothing
but a screen cast populates `SPA_META_VideoDamage`, so arrival will be zero and
coarseness will read as whole-frame. What it answers is whether buffers arrive
at all, which is the one question a portal failure cannot be asked.

### `input`: injection, and whether the lock keys can be read back

```
scripts/wayland-spike/wayland-spike input --toggle caps
```

Calls `ConnectToEIS` on the started session and drives the socket it returns
with `reis`, a pure-Rust libei. It presses and releases one key, sends a
relative pointer motion and undoes it, and then reports the part that decides
whether a Wayland backend can satisfy andris's input seam.

**andris's `InputSink::lock_state` must *read* the desktop's caps, num and
scroll.** libei does report them, but not as a call that returns them: the
state arrives as the `ei_keyboard.modifiers` event, which `reis` surfaces as
`reis::event::EiEvent::KeyboardModifiers` with `depressed`, `latched`, `locked`
and `group`. Three consequences a backend has to live with, all reported in the
JSON under `lock_state`:

- There is no getter. A backend implementing a blocking read has to cache the
  last event it saw. The protocol offers `ei_connection.sync` and the matching
  `ei_callback.done` to be sure every key request sent so far has been
  processed, but says an indirectly triggered change -- a shortcut outside the
  keymap -- can still be reported after that.
- A quiet server is allowed. The event is sent when there is state to report:
  after a device resumes if any modifier is on, and whenever the state changes.
  On a desktop with no lock on, a run may legitimately see none. `--toggle`
  forces one: it presses the lock key, reads the state back, and presses it
  again, so the desktop is left as it was found.
- The event carries masks, not three booleans. Which bit is which belongs to
  the xkb keymap the server sends on `ei_keyboard.keymap`; only it says which
  real modifier `Num_Lock` and `Scroll_Lock` are bound to. The spike reports
  the `modifier_map` entries it found by scanning the keymap as text, and
  decodes the mask both through them and through the bindings a stock keymap
  uses, so the two can be compared. That scan is not a keymap parser -- a
  backend would use libxkbcommon -- and `--keymap-out` writes the keymap out
  for anything that is.

The key code is an evdev code, as `linux/input-event-codes.h` defines it and
`ei_keyboard.key` requires. andris's inputs channel already decodes the
client's PC set-1 scancodes to evdev codes before the platform seam, so this
path needs no further translation table.

| Option | Default | What it does |
|--------|---------|--------------|
| `--key N` | 42 | The evdev code to press and release. The default is left shift, which does nothing on its own. |
| `--dx F` / `--dy F` | 1 / 0 | A relative pointer motion, sent and then undone. |
| `--toggle caps\|num\|scroll` | - | Press a lock key, read the state back, and press it again. |
| `--with-screen-cast` | off | Put a ScreenCast half on the session too, which a backend would have. |
| `--settle-seconds N` | 2 | How long to keep reading events after each action. |
| `--timeout-seconds N` | 30 | How long the whole exchange may take. |
| `--keymap-out PATH` | - | Write the keymap the server sent here. |
| `--token-path PATH` | the path `persist` writes | Replay a stored restore token, so a consent already given is reused rather than asked for again. |
| `--no-token` | off | Replay no token and ask for no persistence. Every such run needs its own consent. |

### `clipboard`: a UTF-8 round trip

```
scripts/wayland-spike/wayland-spike clipboard --text 'hello from andris'
```

`RequestClipboard` goes on the session **before** `Start`, which is the only
time the portal accepts it; `Start` then says whether the clipboard is enabled.
Outward, `SetSelection` offers a MIME type rather than text -- the portal asks
for the bytes with a `SelectionTransfer` signal when something on the desktop
pastes, and the answer is a `SelectionWrite` file descriptor followed by
`SelectionWriteDone`. So `transfer_requested: false` means nothing pasted while
the spike waited, not that the offer failed: **paste somewhere while it runs.**

Inward needs somebody else to own the selection, which the spike cannot arrange
from inside itself: **copy text in another application while it waits.** It
waits for a `SelectionOwnerChanged` naming another owner, then reads with
`SelectionRead`.

What arrives is the desktop's real clipboard, so on a working desktop it may be
a password, a token or a private message. The report says how many bytes came
and whether they are valid UTF-8, which is all the round trip has to prove, and
not the text itself; `--echo-text` puts the text in the report for a run where
the operator knows what they copied. A `--json` file is created 0600 either
way, as the restore token is.

Only `text/plain;charset=utf-8` is offered and asked for, because andris's
clipboard seam carries an `Arc<str>` and nothing else. Whatever else the other
side advertises is recorded in `mime_types_advertised` without being fetched.

| Option | Default | What it does |
|--------|---------|--------------|
| `--text STRING` | a fixed string | The text to offer. |
| `--transfer-seconds N` | 10 | How long to wait for the portal to ask for the text. |
| `--inbound-seconds N` | 20 | How long to wait for another owner. Zero skips the inward half. |
| `--with-screen-cast` | off | Put a ScreenCast half on the session too. |
| `--echo-text` | off | Put the inbound selection itself in the report, rather than only its length and UTF-8 validity. |
| `--token-path PATH` | the path `persist` writes | Replay a stored restore token, so a consent already given is reused rather than asked for again. |
| `--no-token` | off | Replay no token and ask for no persistence. Every such run needs its own consent. |

### `cursor`: a bitmap and a hot spot

```
scripts/wayland-spike/wayland-spike cursor --frames 3
```

Asks the ScreenCast half for `CursorMode::METADATA`, negotiates
`SPA_META_Cursor` on the stream and reports whether what arrives could become
an andris `CursorShape`: a non-zero width and height, a hot spot strictly
inside them, and exactly `width * height` 32-bit ARGB words with rows top to
bottom and no padding. The report names the format, the size, the stride and
whether the rows are packed, where the hot spot fell, and what the portal
supplies that `CursorShape` has no field for -- the pointer's position, which
andris keeps on the inputs path instead.

Two things to know. An id of zero means "no new cursor data", and an update can
carry a position with no image: the image comes when the shape changes, so
**move the pointer over a window with a different cursor** to force one. And a
cursor update rides on a buffer with no pixels, which the damage measurement
skips as corrupted; this subcommand counts those buffers, which is why it has
its own frame count. `--frames` here counts images and nothing else: moving the
pointer repaints the screen, so a run that ended on painted frames would end
before it could answer. What ends a run that gets no image is `--timeout-seconds`.

This does not change `capture`, which still hides the cursor by default and
should stay that way: an embedded cursor puts pixels on the screen that the
compositor need not report as damage, which reads as a soundness failure the
measurement invented.

| Option | Default | What it does |
|--------|---------|--------------|
| `--frames N` | 3 | How many cursor images to wait for. |
| `--source monitor\|window\|virtual` | `monitor` | Which kind of source to ask the portal to share. |
| `--timeout-seconds N` | 30 | How long to wait before giving up. |
| `--token-path PATH` | the path `persist` writes | Replay a stored restore token, so a consent already given is reused rather than asked for again. |
| `--no-token` | off | Replay no token and ask for no persistence. Every such run needs its own consent. |
| `--json PATH` | - | Write the JSON report here as well as to stdout. |

### `persist`: a restorable session

```
scripts/wayland-spike/wayland-spike persist          # first run: consent, then a token
scripts/wayland-spike/wayland-spike persist          # later run: replays it
```

Asks for `PersistMode::ExplicitlyRevoked` on **`RemoteDesktop.SelectDevices`**,
stores the token the portal returns, and replays it on the next run.

The call matters. The portal frontend refuses persistence on
`ScreenCast.SelectSources` for a session that is also a remote-desktop session,
and `ashpd` offers `set_persist_mode` on both interfaces, so the mistake
compiles. `--wrong-call` makes it on purpose, so the refusal can be quoted
rather than asserted.

The token is kept at `$XDG_STATE_HOME/wayland-spike/restore-token`, or
`$HOME/.local/state/wayland-spike/restore-token` when that is unset, and the
absolute path is printed when one is stored. **It is deliberately not in a
scratch directory: the other half of this question is whether a token survives
a reboot, and that can only be answered by replaying a token stored before
one.** `--token-path` overrides it.

A token is nominally single use -- a restored session comes back with a fresh
one -- so each run overwrites the stored token, and the report says whether the
returned token differed from the one replayed. Nothing in the portal protocol
tells a client whether a consent dialog was shown; `start_elapsed_ms` is the
proxy, and whoever runs it records what they saw.

With the ScreenCast half on, which is the default, a replayed run also reports
`screen_cast_half_restored`: whether the stream came back from the
`SelectDevices` token alone, or whether the screen-cast half wants a token of
its own.

| Option | Default | What it does |
|--------|---------|--------------|
| `--token-path PATH` | the state directory | Where the token is kept. |
| `--no-replay` | off | Ask for a new token without replaying a stored one. |
| `--wrong-call` | off | Put the persistence options on `SelectSources` instead, to see the refusal. Implies `--no-replay`: the refusal comes after `SelectDevices` has consumed a replayed token, so replaying one would spend the stored grant. |
| `--no-screen-cast` | off | RemoteDesktop only, rather than the combined session the question is about. |

### Reproducing a number in the findings

Every subcommand reports what the session it ran in did, so a number is only
reproducible against the same session source. The report names the PipeWire
node, the negotiated format and size, the negotiated damage slots and the
environment variables that identify the session, but **not** the package
versions: record those beside the numbers with

```
dpkg-query -W -f '${Package} ${Version}\n' gnome-remote-desktop libmutter-16-0 \
    xdg-desktop-portal xdg-desktop-portal-gnome pipewire mutter
```

The `frames` array in the JSON carries a row per measured buffer, with its
reported rectangles, so a surprising aggregate can be traced to the buffer it
came from. Its `index` counts measured buffers only. A cursor update's
`dequeued_index` counts every buffer taken off the stream, including the
cursor-only and short ones the measurement skips, so the two numbers diverge
once anything is skipped and cannot be matched row for row.

## What it is made of

| File | What is in it |
|------|---------------|
| `src/main.rs` | The command line, and the order the portal calls go in. |
| `src/portal.rs` | The combined RemoteDesktop and ScreenCast session, which interfaces each question needs, and the check that they exist before anything is asked of them. |
| `src/capture.rs` | The PipeWire stream: format and metadata negotiation, and what is read off each buffer, damage and cursor alike. |
| `src/geometry.rs` | Rectangles, tiles, and the containment arithmetic the soundness number rests on. Pure, and unit tested against hand-built rectangle sets. |
| `src/report.rs` | `capture`'s JSON report and human summary, and the environment and timestamp the others share. |
| `src/input.rs` | libei: the handshake, the injection, and the lock-key read path with the keymap scan that decodes it. |
| `src/clipboard.rs` | The clipboard round trip, in both directions. |
| `src/cursor.rs` | What a cursor update has to carry to become an andris `CursorShape`, and whether it did. |
| `src/persist.rs` | The restore token: where it is kept, and what a replay reported. |

`Coverage` rasterises the reported damage into a bitset of one bit a pixel and
walks a changed tile pixel by pixel. That is sized for being obviously right
over tens of frames, not for throughput: a backend doing this per frame at 30 Hz
would allocate and clear 260 KB of bitset in the capture path. A backend taking
this on should inherit the containment reasoning rather than the allocation.

The arithmetic in `src/geometry.rs` is the part worth reviewing: a bug there
reports zero changed tiles outside the reported damage, which reads as
"damage is sound" and is indistinguishable from the hoped-for result. Its
tests cover a tile exactly on a rectangle boundary, a tile straddling two
adjacent rectangles that together cover it, an empty damage list, a rectangle
running past the framebuffer edge, a negative origin, a zero-sided rectangle,
overlapping rectangles, and a padded stride.

The other decision the soundness number rests on is which buffers reach the
comparison at all, which `usable()` in `src/capture.rs` answers and its tests
cover at the boundaries: a chunk exactly a frame, one byte short, one that
stops at the last pixel rather than at the end of the padded last row, a
corrupted chunk that is otherwise full, and a chunk of zero bytes. Every verdict
but `Yes` goes through `Measure::skip`, which is the only thing that clears the
comparison baseline, so a skip cannot forget to -- a baseline wrongly kept
across a skipped frame invents a soundness failure, and one wrongly cleared
drops comparisons without saying so.
