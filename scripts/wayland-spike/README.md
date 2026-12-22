# wayland-spike

A spike that asks one question of a Wayland compositor: when it shares a
screen through `xdg-desktop-portal`, does the damage metadata on the PipeWire
buffers tell a SPICE server the truth about what changed?

It opens a single session that is both an
`org.freedesktop.portal.RemoteDesktop` session and an
`org.freedesktop.portal.ScreenCast` session, reads buffers off the PipeWire
stream that session hands back, and reports three numbers.

This is not part of andris. It is not a member of the repository's cargo
workspace, has a `Cargo.lock` of its own, and nothing it depends on reaches
`andris/Cargo.toml`, `make`'s devcontainer, the default build or the published
wheel. The reason is the `pipewire` crate: it needs libpipewire and libspa
headers, `cc`, `system-deps` and libclang at build time, which is exactly what
andris avoids by loading `libpulse` at run time instead of linking it.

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
clip: `journalctl --user -u gnome-remote-desktop-headless.service`,
`journalctl /usr/bin/gnome-shell`, or the stderr of a compositor started by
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

## Running it

The binary runs on the host, in the session being measured, because the host
is the subject. It needs a compositor session the portal can serve: with none,
`xdg-desktop-portal` exports neither ScreenCast nor RemoteDesktop, and the
spike says so and exits 1 without touching anything.

```
scripts/wayland-spike/wayland-spike capture --frames 60
```

| Option | Default | What it does |
|--------|---------|--------------|
| `--frames N` | 60 | How many buffers carrying pixels to measure. Soundness needs two, since it compares consecutive buffers. |
| `--source monitor\|window\|virtual` | `monitor` | Which kind of source to ask the portal to share. |
| `--cursor hidden\|embedded\|metadata` | `hidden` | Where the cursor goes. |
| `--damage-slots N` | 32 | How many damage rectangles to negotiate room for. |
| `--timeout-seconds N` | 30 | How long to wait for the frames before giving up. |
| `--json PATH` | - | Write the JSON report here as well as to stdout. |

Leave `--cursor` at `hidden` unless the question is about the cursor. With the
cursor embedded in the stream, moving it puts pixels on the screen that the
compositor need not report as damage, and those show up as changed tiles
outside the reported damage -- a soundness failure manufactured by the
measurement rather than found by it.

The JSON report goes to stdout and a human summary to stderr, so the two can
be separated:

```
scripts/wayland-spike/wayland-spike capture --frames 60 > capture.json
```

Exit codes: 0 when it measured what was asked for, 1 when something failed, 2
for a usage error, and 3 when it ran but measured fewer frames than asked --
in which case the report is still on stdout and says what it did measure.

### Reproducing a number in the findings

A run of `capture` reports what the session it ran in did, so a number is only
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
came from.

## What it is made of

| File | What is in it |
|------|---------------|
| `src/main.rs` | The command line, and the order the portal calls go in. |
| `src/portal.rs` | The combined RemoteDesktop and ScreenCast session, and the check that the interfaces exist before anything is asked of them. |
| `src/capture.rs` | The PipeWire stream: format and metadata negotiation, and what is read off each buffer. |
| `src/geometry.rs` | Rectangles, tiles, and the containment arithmetic the soundness number rests on. Pure, and unit tested against hand-built rectangle sets. |
| `src/report.rs` | The JSON report and the human summary. |

The arithmetic in `src/geometry.rs` is the part worth reviewing: a bug there
reports zero changed tiles outside the reported damage, which reads as
"damage is sound" and is indistinguishable from the hoped-for result. Its
tests cover a tile exactly on a rectangle boundary, a tile straddling two
adjacent rectangles that together cover it, an empty damage list, a rectangle
running past the framebuffer edge, a negative origin, a zero-sided rectangle,
overlapping rectangles, and a padded stride.
