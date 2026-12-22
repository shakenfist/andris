# Serving a Wayland desktop

Andris exports an X11 display. This page records what has been
established about serving a Wayland desktop instead: each finding
with what was run or read, the versions it was established against,
and the date.

## What Mutter's source says

**This is a source reading, not a measurement.** Nothing was built,
no session was started and no pixels were captured. It predicts what
a PipeWire client should see; it does not report what one saw.

Read on 2026-12-22, from the source package for the Mutter actually
installed on the dogfood host:

| What | Version | How it was obtained |
|------|---------|---------------------|
| `mutter` source | 48.7-0+deb13u1 | `apt-get source mutter`, which resolved to the same version as the installed `libmutter-16-0` |
| `pipewire` source | 1.4.2-1 | `apt-get source pipewire`, for the `SPA_META_VideoDamage` contract; the SPA headers are not installed on the host |

Debian applies seven patches to Mutter 48.7. None touches
`src/backends/`: the only one whose name mentions screencast,
`debian/tests-Do-not-run-screencast-tests.patch`, edits
`src/tests/meson.build` alone. So the code below is upstream 48.7 as
shipped.

All line numbers are in the unpacked source package, under
`src/backends/`.

### Damage is written in one place, from one field

Mutter has four screen-cast stream sources, one per D-Bus record
method (`meta-screen-cast-session.c:803-806`): monitor, window, area
and virtual. All four subclass `MetaScreenCastStreamSrc`, and all
four get their damage metadata from the same function,
`maybe_add_damaged_regions_metadata()` at
`meta-screen-cast-stream-src.c:849`. It reads one field,
`priv->redraw_clip`, which is accumulated by unioning whatever each
subclass hands up (`meta-screen-cast-stream-src.c:1074-1079`) and
cleared once written (`:916`).

So the whole question is what each subclass passes as its
`redraw_clip` argument.

### What each path passes

| Source | D-Bus method | What it passes | Where |
|--------|--------------|----------------|-------|
| Virtual | `RecordVirtual` | `redraw_clip`, unchanged | `meta-screen-cast-virtual-stream-src.c:155` (`on_after_paint`), `:175` (`on_skipped_paint`) |
| Monitor | `RecordMonitor` | `NULL`, on every path | `meta-screen-cast-monitor-stream-src.c:185`, `:229`, `:152`, `:313` |
| Window | `RecordWindow` | `NULL`, on every path | `meta-screen-cast-window-stream-src.c:437`, `:462`, `:549` |
| Area | `RecordArea` | `NULL`, on every path | `meta-screen-cast-area-stream-src.c:184`, `:258` |

The monitor source is handed the clip and discards it. Its
`stage_painted()` takes `const MtkRegion *redraw_clip` as its third
parameter (`meta-screen-cast-monitor-stream-src.c:158`), never reads
it, and passes `NULL` at `:185`; `before_stage_painted()` takes it
at `:201` and passes `NULL` at `:229`. The virtual source's
`on_after_paint()` takes the same parameter at
`meta-screen-cast-virtual-stream-src.c:143` and passes it through at
`:155`.

The area source is the one partial case: it reads the clip to decide
*whether* to record, testing it against the requested area
(`meta-screen-cast-area-stream-src.c:300-310`), then defers to an
idle callback that passes `NULL`.

This confirms a claim recovered from a pull request on another
project, which reported for GNOME 48 that the virtual source passes
`redraw_clip` through while the physical-monitor source supplies
`NULL`. That claim is a secondary source, marked as such; the code
above is the primary one. Two details the claim does not carry: the
monitor source passes `NULL` on *every* one of its four call sites,
not just the painted one, and window and area behave like monitor
rather than like virtual. The real division is virtual against
everything else, not physical against virtual.

### What the metadata then contains

`maybe_add_damaged_regions_metadata()`:

- Returns without writing anything if the client did not negotiate
  `SPA_META_VideoDamage` (`meta-screen-cast-stream-src.c:857-860`).
  On that path `priv->redraw_clip` is also left uncleared.
- With no clip -- `priv->redraw_clip == NULL` -- writes exactly one
  region, `SPA_REGION (0, 0, video_format.size.width,
  video_format.size.height)`, and breaks (`:863-871`). Note that is
  the negotiated stream size, not the logical monitor size.
- With a clip, writes one region per rectangle, up to the
  rectangle count (`:900-912`). If the negotiated array has fewer
  slots than there are rectangles it falls back to a single
  whole-frame region and logs `Not enough buffers (%d) to
  accommodate damaged regions (%d)` (`:887-899`).

The array is advertised for every stream (`:1666`) by
`add_video_damage_meta_param()` (`:1431-1448`), as a choice range
from `NUM_DAMAGED_RECTS` -- 32 (`:66`) -- down to 1. A client that
negotiates 1 slot therefore gets whole-frame damage from any source,
including virtual.

That artefact is distinguishable from a genuine whole-frame report,
which matters for anything measuring this: the starvation path logs
`Not enough buffers (%d) to accommodate damaged regions (%d)` as a
`g_warning` (`:891-892`) before it collapses the array, so a client
seeing one rectangle covering the frame can tell slot starvation from
a source that never had a clip by whether that warning was emitted.

### The prediction

For a client that negotiates `SPA_META_VideoDamage` with enough
slots:

| | Monitor, window, area | Virtual |
|---|---|---|
| Is `SPA_META_VideoDamage` populated? | Yes, on every recorded frame | Yes, on every recorded frame |
| Rectangles reported | Exactly one | One per rectangle in the compositor's accumulated redraw clip, up to 32 |
| Damage area over screen area | Exactly 1.0, on every frame, whatever changed | Tracks what the compositor repainted |
| Changed tiles outside all reported damage | Zero by construction -- the reported rectangle is the whole frame | Not predictable from this reading; see below |

So on a monitor stream a blinking terminal cursor and a full-screen
video are reported identically: one rectangle, the whole frame. The
cost is a full capture and a full tile compare per frame, but no
region can be missed, because none is excluded.

### What complicates it

Five things a measurement has to allow for.

**Arrival cannot distinguish the two paths.** Both populate the
metadata. The difference is the rectangle's size, not its presence,
so counting buffers that carried damage metadata says nothing about
which path produced them. Only the geometry does.

**Buffer type does not change the answer.** On the monitor path both
the DMA-BUF branch of `stage_painted`
(`meta-screen-cast-monitor-stream-src.c:175-186`) and the idle
fallback that runs when that branch recorded nothing (`:152`) pass
`NULL`. DMA-BUF against memfd is not the variable.

**Cursor mode does not change it either.** The cursor-mode switches
in each subclass govern cursor-overlay inhibition and cursor
metadata, not the clip.

**A cursor-only frame carries no fresh damage metadata.**
`maybe_add_damaged_regions_metadata()` is called only for a frame
that is not `META_SCREEN_CAST_RECORD_FLAG_CURSOR_ONLY` and whose
`do_record_frame()` succeeded
(`meta-screen-cast-stream-src.c:1151-1156`). A cursor-only frame
sets `chunk->size` to 0 and `SPA_CHUNK_FLAG_CORRUPTED` (`:1196-1200`)
and leaves the buffer's damage array holding whatever the previous
frame on that buffer wrote. A measurement that does not skip
corrupted chunks will attribute a stale damage array to a frame that
carries no pixels.

**Stale rectangles can survive in the tail of the array.** Mutter
writes the first *n* regions and neither zeroes nor terminates the
rest. PipeWire's contract is that the array runs to "an invalid entry
or end-of-array" (`spa/include/spa/buffer/meta.h:32` in pipewire
1.4.2), where valid means `width != 0 && height != 0`
(`meta.h:90-92`), and buffer memory is `calloc`'d once at allocation
(`spa/include/spa/buffer/alloc.h:317`) and not cleared between uses.
So on the virtual path, a frame reporting fewer rectangles than an
earlier frame on the same buffer leaves the earlier frame's
rectangles readable in the slots behind it, and a client iterating to
the first invalid entry will read them as current. That over-reports:
it inflates the damage-area ratio, but it cannot conceal a changed
region, so it does not threaten the question of whether damage is
sound.

### Unverified

- **Whether the virtual path's damage is sound** -- whether the
  compositor's redraw clip covers every pixel that actually changed
  -- cannot be answered from these files. The clip arrives from the
  stage, and this reading did not follow it into Clutter's actor
  invalidation. The prediction above says what Mutter *reports*, not
  whether the report is complete.
- **Which record method a given session source drives.** Mutter shows
  only that `RecordVirtual` creates the virtual source
  (`meta-screen-cast-virtual-stream.c:158-165`) and `RecordMonitor`
  the monitor one (`meta-screen-cast-monitor-stream.c:153-160`).
  Which one `gnome-remote-desktop` headless, a console session or
  `mutter --headless --virtual-monitor` asks for is the client's
  choice and was not established here.
- **How many damage slots a client ends up with.** The range is 32
  down to 1 and the negotiated value depends on the client and on
  PipeWire, so the "not enough slots" fallback to whole-frame damage
  is reachable without any fault in Mutter.

## What the spike measured: a headless GNOME Shell session

**This is a measurement, not a source reading, and it is
incomplete.** The damage numbers the section above predicts were
**not obtained**: the portal would not start a screen-cast session
without a fresh consent dialog, and obtaining one was out of this
work's hands. What follows is what did run, what it found, and
exactly what stopped the rest. Nothing below is an estimate.

Run on 2026-12-22 against:

| Package | Version |
|---------|---------|
| `gnome-shell` | 48.7-0+deb13u2 |
| `libmutter-16-0` | 48.7-0+deb13u1 |
| `xdg-desktop-portal` | 1.20.3+ds-1 |
| `xdg-desktop-portal-gnome` | 48.0-2 |
| `pipewire` | 1.4.2-1 |
| `wireplumber` | 0.5.8-2 |
| `gnome-text-editor` | 48.3-3 |

### The session the measurement ran against

No Wayland session existed on this host, and `gnome-remote-desktop`
turned out not to create one: its daemon is a client of Mutter's
private `org.gnome.Mutter.ScreenCast`, so it attaches to a running
Mutter exactly as a SPICE server would. It is a consumer, not a
session source, and it was not exercised for that reason.

What was used instead needed no package installed and no unit
enabled:

```
scripts/wayland-spike/session.sh
```

which runs

```
env -u DISPLAY -u XAUTHORITY \
    gnome-shell --wayland --headless --no-x11 \
    --virtual-monitor 1920x1080 --wayland-display wayland-spike
```

**Start it through the script, not by hand.** Cleared `DISPLAY` and
`XAUTHORITY` are not tidiness: GNOME Shell starts an `ibus-daemon` of
its own, and ibus keys its published bus address file on the display
name. A compositor started from an ordinary shell inherits `DISPLAY`,
so that daemon rewrites the address file belonging to the inherited X
display -- a real desktop, if one is being exported -- and then dies
with the spike. The desktop's own ibus keeps running but is no longer
the published one, so every GTK application there hands each
keystroke to an input method nobody is answering for. The desktop
silently stops taking typing while its picture, its pointer and its
window manager go on working. That happened twice on 2026-12-22, to
the xfce desktop andris was exporting on `:20`, and took two
debugging sessions to attribute. `--no-x11` is not a substitute: it
stops Xwayland being started, not `DISPLAY` being inherited.

The state it leaves behind is what andris now warns about as an
inputs channel opens (andris#217): `XIM_SERVERS` still advertising
`@server=ibus` on the root window, with nothing owning that
selection. To repair a desktop it has already caught, start a
replacement with `ibus-daemon --xim --replace --daemonize` in the
desktop's own environment, confirm `ibus address` resolves and the
selection has an owner, and only then kill the orphaned daemon --
whose exit would otherwise unlink the address file the replacement
just published.

That logs `Added virtual monitor Meta-0` and claims
`org.gnome.Shell`, `org.gnome.Mutter.ScreenCast` and
`org.gnome.Mutter.RemoteDesktop`. `org.gnome.Mutter.DisplayConfig`
reports one logical monitor, `('Meta-0', 'MetaVendor',
'MetaVirtualMonitor', '0x00')` at 1920x1080.

The GNOME portal backend will not start under systemd here -- its
unit has `Requisite=graphical-session.target`, which
`RefuseManualStart` blocks -- so it was run as a plain user process
with `XDG_SESSION_TYPE=wayland`, `XDG_CURRENT_DESKTOP=GNOME` and
`WAYLAND_DISPLAY=wayland-spike`. With it running the frontend
exports `ScreenCast`, `RemoteDesktop` and `Clipboard`, and reports
`AvailableSourceTypes` 7 (monitor, window, virtual),
`AvailableCursorModes` 7 and `AvailableDeviceTypes` 7. Without it
the frontend exports none of them, which is what this host looked
like before.

A nested session -- `gnome-shell --nested --wayland`, which would
put the portal's dialog on a desktop a person can see -- dumped core
after about three minutes, with `Xwayland glamor: GBM Wayland
interfaces not available`, `_amdgpu_device_initialize:
amdgpu_query_info(ACCEL_WORKING) failed (-13)` and then `(EE) failed
to read Wayland events: Broken pipe`. Headless with `--no-x11` ran
for half an hour at a time without trouble. Whether `--nested
--no-x11` avoids the crash, by leaving out the Xwayland that failed
first, was **not tried**.

### What stopped the damage measurement

`RemoteDesktop.Start` on a session that is not being restored puts a
consent dialog in front of the user, and on a headless session
nobody can see it. Each attempt hangs until the client gives up, and
the backend logs `Failed to associate portal window with parent
window` at the moment of the call -- 17:31:57 for a `capture
--source virtual` run started at 17:31:57, for instance. That is the
dialog being realised with no parent to attach to.

A consent given earlier in the day, by hand, in the nested session
before it crashed, produced a restore token
(`RemoteDesktop.SelectDevices` with `persist_mode` 2) that replayed
without a dialog. Three things were then established about what such
a token is worth, and the third is why no pixels were measured.

**A restored session brings back input devices and not the
screen cast.** Replaying the token returned `DeviceType(3)` -- the
keyboard and pointer -- and zero screen-cast streams, so
`RemoteDesktop.Start` answered with no stream to read. `--source
monitor`, `--source window` and `--source virtual` all behaved the
same way. The spike reported it as:

```
RemoteDesktop.Start returned no screen-cast streams. SelectSources
was called on the same session, so either the compositor shared
input devices only, or it has no source of the requested type to
share.
```

The reason is visible in the stored grant. The permission store
entry for the token held
`('GNOME', uint32 1, <(int64 0, int64 1797919390088347, uint32 3, false, @a(uuv) [])>)`,
read with `org.freedesktop.impl.portal.PermissionStore.Lookup` on
table `remote-desktop`. The `uint32 3` is the device-type mask and
the empty `a(uuv)` is the screen-cast stream list.
`xdg-desktop-portal-gnome` 48.0 serialises each restorable monitor
stream by its *match string*, `vendor:product:serial`
(`src/screencast.c:117-161`, `src/displaystatetracker.c:317`), and
on restore looks that string up among the monitors the compositor
currently has (`find_monitor_by_string`, `src/screencast.c:419`);
a stored monitor it cannot find makes
`restore_screen_cast_streams` return `NULL`
(`src/screencast.c:530-537`), and the session then starts with
input devices alone. Worse, the session is re-serialised when it
closes, with whatever streams it ended up with -- so a replay that
lost the screen cast writes the loss back, and no later replay can
recover it. By the time this was understood the stored grant held
an empty stream list and nothing could restore pixels from it.

**A replayed token is deleted at the moment it is replayed.**
`xdg-desktop-portal` 1.20.3 removes the permission-store entry as
soon as `SelectDevices` consumes the token and only writes one back
when the session is closed -- the comment at
`src/xdp-session-persistence.c:205-211` says so in those words
("Immediately delete them now as a safety measure, since they'll be
stored again when the session is closed"). A client that is killed,
or whose handshake fails, between those two points loses the grant
for good and the next run gets a dialog. That is how this
measurement finally ran out of consent: a clipboard run replayed the
token, failed in `RequestClipboard`, exited without closing the
session, and left table `remote-desktop` empty.

So **a question that mattered for the measurement also answers
itself for a backend**: a Wayland backend must close its portal
session cleanly on every exit path, including a crash, or the user
is asked again; and token replay is not a recovery mechanism after
an unclean stop.

### Damage: arrival, coarseness and soundness

| Session source | Record method | Arrival | Coarseness | Soundness | Slots negotiated |
|---|---|---|---|---|---|
| Headless virtual monitor, `--source monitor` | `RecordMonitor` | not measured | not measured | not measured | not measured |
| Headless virtual monitor, `--source virtual` | `RecordVirtual` | not measured | not measured | not measured | not measured |

Both rows are blocked on the same thing: a consent dialog that
nobody can answer on a headless session. Neither number was
estimated and no run produced a zero that could be mistaken for one.

**So the prediction above is neither confirmed nor contradicted.**
The source reading says a monitor stream reports exactly one
whole-frame rectangle and a virtual stream reports the compositor's
redraw clip. Nothing in this work tested it.

One thing worth recording for whoever takes the measurement: the
portal *can* reach the virtual path. `xdg-desktop-portal-gnome`
offers a "Virtual Monitor" tile in its dialog whenever the client
asked for `VIRTUAL` (`src/screencastwidget.c:287-300`) and turns a
selection of it into a `SCREEN_CAST_SOURCE_TYPE_VIRTUAL` stream
(`:726`), which is what drives `RecordVirtual`. The user has to pick
that tile; a client asking for both monitor and virtual gets both
tiles and whichever the user chooses. This is a source reading, not
something that was exercised.

### The PipeWire stream, which did not deliver a buffer

Before consent ran out, one `capture --source monitor` run reached a
stream: node 70, 800x600 (the nested session's size), format
`VideoFormat::BGRx`, max framerate 60/1. It then measured nothing.
The run reported `0 dequeued, 0 measured`, no stream error, `damage
slots 32 requested, none seen negotiated`, and the stream left in
`Paused`.

A format was negotiated, so the client and the compositor were
linked and had agreed on pixels; a stream that is linked and
formatted but stays `Paused` has not agreed on *buffers*. The spike
now reports three things that run did not, so the next attempt says
where it stopped rather than only that it stopped: every stream
state it passed through, in order; how many buffers the server
allocated, counted from `add_buffer`; and an explicit
`set_active(true)` after `connect`.

The spike can now also be pointed at a node on the user's own
PipeWire daemon, with no portal session and no consent, which is how
the plumbing is exercised when the portal will not cooperate.
Against an audio node -- the only producer this host had -- it
reported `Connecting -> Paused -> Error("no target node available")
-> Unconnected` and `0 allocated`, which is the right answer to a
wrong question and shows the socket, the stream and the new
reporting work. A video producer was not available: PipeWire's
`videotestsrc` SPA plugin is installed but no incantation of
`pw-cli create-node spa-node-factory` would instantiate it, and
`gst-launch-1.0` is not installed. So the plumbing has **not** been
shown to deliver a buffer from anything.

One change was made on the strength of Mutter's source rather than a
measurement, and it is **unverified**. Mutter offers two buffer
parameters for a screen-cast stream
(`src/backends/meta-screen-cast-stream-src.c:1591-1619`): the first
has three blocks and marks `SPA_META_SyncTimeline` mandatory, the
second is a plain single-block fallback. A client that does not wait
on timeline file descriptors must not accept the first, because it
would read pixels before the GPU had finished writing them. The
spike's buffer parameter now says `SPA_PARAM_BUFFERS_blocks` is 1,
which is true of what it reads and leaves only the fallback to agree
on. Whether that is what was wrong is not established: it needs a
live stream, and a live stream needs consent.

### Input injection, and the lock keys

`wayland-spike input --toggle caps`, replaying the restore token, on
the headless session. This worked, and went through a compositor
restart on a replayed token without a dialog.

`ConnectToEIS` returned a socket; `reis` 0.7 completed the handshake
as a sender context against `mutter default seat`, negotiating
`ei_device` 2, `ei_keyboard` 1, `ei_pointer` 1,
`ei_pointer_absolute` 1, `ei_touchscreen` 2 and the rest at 1. Three
devices arrived and all three resumed: a virtual pointer (pointer,
button, scroll), a virtual keyboard (keyboard, with a keymap), and a
shared virtual absolute pointer (pointer_absolute, button, scroll)
carrying one region, 1920x1080 at the origin. A key press and
release of evdev 42 and a relative pointer motion were both accepted.

**The lock-key state cannot be read.** There is no getter in the
protocol: the state arrives, if at all, as an `ei_keyboard.modifiers`
event carrying XKB masks. Over a run that pressed Caps Lock and
waited, **no `ei_keyboard.modifiers` event arrived at all** -- the
locked mask read 0x0 before, during and after. So a backend has
neither a synchronous read nor, here, an event to latch.

The keymap the server sent is 68402 bytes of XKB text with eight
`modifier_map` entries, and resolving the lock keysyms through it
gives:

| Lock key | Modifier | Bit | Through |
|---|---|---|---|
| Caps Lock | `Lock` | 1 | `<CAPS>` |
| Num Lock | `Mod2` | 4 | `<NMLK>` |
| Scroll Lock | none | -- | not in any `modifier_map` |

Scroll Lock is bound to no real modifier in this keymap, so even a
modifiers event would carry nothing about it. The keymap binds
`Caps_Lock` and `Num_Lock` where the stock convention expects them,
which is worth knowing because the conventional bits are what a
backend would otherwise guess.

### Clipboard: refused, and not explained

`wayland-spike clipboard` failed at the first call:

```
Clipboard.RequestClipboard before Start
  because: org.freedesktop.DBus.Error.Failed: Invalid state
```

The frontend raises that from `handle_request_clipboard`
(`src/clipboard.c:92-97`) when
`remote_desktop_session_can_request_clipboard` says no, which it
does if the clipboard has already been requested, if the session is
past `INIT`, or if the backend's `org.freedesktop.impl.portal.
RemoteDesktop` version is below 2
(`src/remote-desktop.c:148-166`). None of those should have held: it
was the session's first such call, only `CreateSession` and
`SelectDevices` had run and neither leaves `INIT`, and the backend
reports impl version 2. The leading suspicion is a stale property
cache on the frontend's proxy for a backend that had been restarted
under it, which fits the timing -- but it was **not confirmed**,
because retrying after restarting the frontend needed a session, and
by then the grant was gone. The UTF-8 round trip in both directions
is therefore **not answered**.

### Cursor metadata

**Not run.** It needs a screen-cast stream, and so is blocked on the
same consent.

### Persistence asked for on the wrong call

`wayland-spike persist --wrong-call` puts `persist_mode` on
`ScreenCast.SelectSources` rather than on
`RemoteDesktop.SelectDevices`. The portal refused it, as quoted from
the run:

```
ScreenCast.SelectSources on the remote-desktop session
  because: org.freedesktop.portal.Error.InvalidArgument: Remote
  desktop sessions cannot persist
```

So the string is now quoted from a live refusal rather than from
`strings` on the binary. `ashpd` 0.14 offers `set_persist_mode` on
both interfaces, so asking on the wrong one compiles.

### Gates, and what was not opened

| Gate | Status |
|---|---|
| A GNOME Wayland session at `seat0` | Not opened. The physical-monitor case is untested; every number here would have come from a virtual monitor. |
| `apt install mutter` | Not opened, and now redundant: the installed `gnome-shell` 48.7 offers `--headless --virtual-monitor`, so a headless virtual-monitor session needs no package. |
| Enable `gnome-remote-desktop-headless.service` | Deliberately skipped. It is a consumer of Mutter's private screen-cast API, not a session source. |
| Reboot the host | Not taken in this work. |
| A fresh portal consent for a screen cast | **Needed and not taken.** This is what blocks the damage numbers, the cursor answer and the clipboard round trip. |

### Still unverified

- The three damage numbers, for every session source.
- Whether step one's prediction from Mutter's source holds.
- What was wrong with the PipeWire stream, and whether asking for
  one block fixes it.
- The clipboard round trip, and the `Invalid state` refusal.
- Whether a cursor bitmap and hot spot arrive.
- Whether `gnome-shell --nested --no-x11` survives on this host,
  which matters only because a nested session is the one place the
  portal's dialog could be seen and answered.
- Mutter issue #4380 itself, which was read from search results
  rather than from `gitlab.gnome.org`; that site answers an
  automated fetch with HTTP 406.
