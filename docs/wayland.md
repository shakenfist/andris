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
