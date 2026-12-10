# Flow-control baseline on a shaped link

How andris behaves when the link between it and a client has a long
round trip and a narrow pipe, measured with the shaped-link rig from the
[kerbside](https://github.com/shakenfist/kerbside) repository. This page
is the runbook: it says how to build every input, how to run the rig, how
to read andris's own figures out of a run, and what each run recorded.

The rig is driven from a kerbside checkout rather than copied here. It
depends on kerbside's `tools/direct-qemu/` for TLS material and the mock
control plane, so a copy would not stand alone and would drift from the
kerbside figures this page is meant to be comparable with.

## What the rig does

`tools/shaped-link/run-matrix.sh` re-executes itself inside an
unprivileged user and network namespace. It starts qemu with a guest that
draws on a timer and reacts to key presses, kerbside's mock control
plane, a kerbside-proxy, and, for the helper display, andris attached to
qemu's D-Bus display through its QMP socket. A headless ryll client in a
second network namespace connects through the proxy. Only the veth pair
between the client and the proxy is shaped, with netem delay and rate in
both directions:

```
ryll --(veth, shaped)--> kerbside-proxy --(loopback)--> andris --(D-Bus)--> qemu
```

The measurement is keypress-to-draw latency: ryll presses a key, and the
rig times how long the guest's response takes to appear in ryll's
display. Each case presses 40 keys. The header comment of
`run-matrix.sh` documents every input variable.

## Host and versions

Everything here can move the figures.

| Item | Value |
|---|---|
| Date | 2026-12-11 |
| Host | kasm: 16 CPUs (AMD), 28 GiB, Debian 13, kernel 6.12.118+deb13-amd64, KVM available |
| qemu | 10.0.13 (Debian 1:10.0.13+ds-0+deb13u1), accel kvm |
| Docker | 29.9.3 |
| kerbside | `83cb949` (`develop`) |
| andris | `3cd90ad` (the flow-control branch: `develop` at `1e473f9` plus the ack-window wait counter and the session parser); reports `andris 0.2.0` |
| ryll | `0d140b3` with `ryll-surface-drawn-rect.patch` applied, as `build-ryll.sh` pins it. This is not the ryll that andris's `Cargo.lock` pins |
| kerbside-proxy | built from the kerbside checkout above (`kerbside-proxy 0.9.1.dev86`) |
| Python mock control plane | Python 3.13 venv, `grpcio` 1.85.4, `protobuf` 7.36.2, kerbside `0.9.1.dev83+g83cb949` |
| Guest | the host's own kernel, `/boot/vmlinuz-6.12.118+deb13-amd64`, with `keydraw` as `/init` |
| Congestion control | the kernel default, cubic |

The rig writes the same facts for each run to `host.txt` in the results
directory.

## Build the inputs

Set a scratch directory and the kerbside checkout, then build five
things. Nothing needs a Rust toolchain on the host: the Rust builds run in
Docker.

```
SCRATCH=/path/to/scratch
KERBSIDE=/path/to/kerbside          # a checkout at 83cb949
mkdir -p "$SCRATCH"
cd "$KERBSIDE"
```

1. **The guest** (kernel plus initrd, seconds):

   ```
   tools/shaped-link/build-guest.sh "$SCRATCH/guest"
   ```

2. **ryll** (clones, patches and builds in the `ryll-dev` image):

   ```
   tools/shaped-link/build-ryll.sh "$SCRATCH/ryll"
   ```

   The binary is `$SCRATCH/ryll/ryll/target/release/ryll`.

3. **andris**, from a sha, never a branch name. The script fetches heads
   into `refs/remotes/origin/*`, so a bare branch name is ambiguous:

   ```
   ANDRIS_REF=3cd90ad tools/shaped-link/build-andris.sh "$SCRATCH/andris"
   ```

   `ANDRIS_SRC` defaults to `../andris` beside the kerbside checkout. The
   script prints `[build-andris] andris <sha>`, which is the sha to
   record. The binary is `$SCRATCH/andris/andris/target/release/andris`.

4. **kerbside-proxy** (builds in kerbside's own container image):

   ```
   make -C rust/kerbside-proxy release
   ```

   The binary is `rust/kerbside-proxy/target/release/kerbside-proxy` in
   the kerbside checkout.

5. **The mock control plane's Python**. Debian forbids installing into
   the system Python, so use a venv, and install kerbside non-editable so
   the checkout gains no build artefacts:

   ```
   python3 -m venv "$SCRATCH/venv"
   "$SCRATCH/venv/bin/pip" install "$KERBSIDE" grpcio==1.85.4
   ```

   `run-matrix.sh` puts the checkout on `PYTHONPATH` as well, so the
   checkout's generated protobuf modules are the ones used.

## Run the rig

The smoke cell, one link and one repeat, takes about four minutes:

```
cd "$KERBSIDE"
WORKDIR="$SCRATCH/results" \
PROXY_BIN="$KERBSIDE/rust/kerbside-proxy/target/release/kerbside-proxy" \
RYLL_BIN="$SCRATCH/ryll/ryll/target/release/ryll" \
MOCK_PYTHON="$SCRATCH/venv/bin/python" \
ANDRIS_BIN="$SCRATCH/andris/andris/target/release/andris" \
PROFILES='80:10' ACTIVITIES='busy:30:3' \
DISPLAYS="helper:qemu-system-x86_64:helper:$SCRATCH/guest" \
CONFIGS='relay:0:0' REPEATS=1 \
timeout 45m tools/shaped-link/run-matrix.sh
```

`PROFILES` is `rtt_ms:rate_mbit`. `ACTIVITIES` is `name:fps:noise_bits`;
`heavy` is `heavy:30:8` and is not a default. The display
`streaming_video` field `helper` is what puts andris in front of qemu,
and it requires `ANDRIS_BIN`. Always run under `timeout`: stopping the
shell that started the rig does not stop qemu, ryll, the proxy or andris,
which the rig runs inside the namespace.

For the full matrix, change only `PROFILES`, `ACTIVITIES` and `REPEATS`:

```
PROFILES='20:50 80:10 80:5 150:2' \
ACTIVITIES='busy:30:3 heavy:30:8' \
CONFIGS='relay:0:0' REPEATS=2
```

with the same other variables, under `timeout 3h`. That is eight cells,
one more than the seven this page records (20 ms / 50 Mbit heavy comes
along), and takes roughly an hour and a half.

## Read the results

```
tools/shaped-link/summarise.py "$SCRATCH/results"     # in kerbside
tools/parse-andris-session.py CASE_DIR [CASE_DIR ...] # in andris
```

`summarise.py` gives the latency percentiles (`p50`, `p95`, `max`, with
the sample count and timeouts), the display rate seen by `ss` and by the
proxy, queue depths, and CPU and memory. It excludes repeats marked
`andris-died` or `setup-failed`.

`parse-andris-session.py` reads each case's `andris.log` and prints one
JSON record per case: the session-end line's `display kbit/s`, `ack lag`,
`jpeg=`, `lz4=`, `streams created`, `server drops`, the ack-window wait
count and total (`window waits N for M ms`), `kB written in all`, and a
count of periodic metrics lines. A case in which andris logged no session
end gets `status: no-session` rather than an error. Two things to keep in
mind when reading it:

- `server drops` counts stream-rate backoff and is zero by construction
  in any cell where no stream ever starts, which is every failing cell.
  `window waits` is the figure for time spent waiting on the client's
  ack window: how many times a due frame had to wait, and for how long
  in all.
- Andris does not report bytes sent in its summary. Any byte figure
  derived from `display kbit/s` is a rate multiplied by elapsed time and
  should be labelled so; `kB written in all` is the session-end total.

## Directory layout

A run writes:

```
WORKDIR/
  host.txt            kernel, sysctls, qemu, ryll, proxy and andris builds
  console.vv          the connection file ryll was given
  mock-grpc.log       the mock control plane
  tls/                generated certificates
  <rtt>ms-<rate>mbit/<activity>/<display>-<config>-r<N>/
    andris.log        andris's log (RUST_LOG=warn,andris=info)
    keydraw.csv       one row per key press: latency or timeout
    keydraw.json      the samples and draw counts
    keydraw.log       the sampler's own log
    metrics-0.txt, metrics-1.txt   proxy /metrics before and after
    ackwin.txt        the proxy's ack-window metrics, every 0.5 s
    ss.txt            ss -tinm on the server side, every 0.5 s
    proc.txt          CPU time and RSS of the proxy, qemu and andris
    tc.txt            qdisc statistics after the run
    proxy.log, qemu.log, ryll.out, ryll.err, serial.log, start-proxy.log
    t0, t1, proxy.pid
    andris-died, setup-failed   markers, present only on failure
```

For the smoke cell above the case directory is
`80ms-10mbit/busy/helper-relay-r1`.

## Smoke cell, 2026-12-11

One repeat of 80 ms / 10 Mbit, busy, andris behind the relay, built as
above. Kerbside's own pooled figure for the same cell, from
`docs/performance/dbus-helper/summary.md` in the kerbside repository, is
p50 106 ms, p95 119 ms, max 121 ms over 80 samples (two repeats) with no
timeouts, and 0.9 Mbit/s of display.

| Run | n (timeouts) | p50 ms | p95 ms | max ms | Display Mbit/s (ss) |
|---|---|---|---|---|---|
| kerbside, two repeats | 80 (0) | 106 | 119 | 121 | 0.9 |
| this run, one repeat | 40 (0) | 104 | 119 | 121 | 1.8 |

Andris's own figures for that case, from `parse-andris-session.py`:

```
{"case": "helper-relay-r1", "status": "ok", "sessions": 1, "duration_s": 42.0, "display_kbit_s": 1748, "ack_lag_ms": 203.9, "jpeg_draws": 56, "lz4_draws": 45, "streams_created": 1, "server_drops": 0, "window_waits": 3, "window_wait_ms": 445, "kb_written": 9170, "metrics_lines": 4}
```

The earlier measurement recorded andris's own figures for the same
case too, in `docs/performance/dbus-helper/andris-sessions.txt` in the
kerbside repository:

```
main-a/80ms-10mbit/busy/helper-relay-r1 jpeg=20 lz4=45 kbit=1045 ack_lag=97.3 streams=1 stream_kbit=544
```

The latency reproduces. The work andris does to earn it does not:

| | earlier, `440b782` | this run, `3cd90ad` |
|---|---|---|
| lz4 draws | 45 | 45 |
| jpeg draws | 20 | 56 |
| display kbit/s | 1045 | 1748 |
| ack lag ms | 97.3 | 203.9 |
| streams created | 1 | 1 |
| p50 / p95 / max ms | 106 / 119 / 121 | 104 / 119 / 121 |

Both runs used this same host and the same qemu, 10.0.13
(`1:10.0.13+ds-0+deb13u1`), the same pinned ryll and the same guest
builder; the guest's kernel was 6.12.113 then and 6.12.118 now. The
lz4 draw count is identical and the latency is within the rig's own
repeatability, so the rig reproduces. What moved is andris: for the
same desktop it now sends nearly three times the jpeg draws, two
thirds more bytes, and waits twice as long for its acks.

At 80 ms / 10 Mbit that costs nothing, because 1.7 Mbit/s of traffic
has nine tenths of the pipe spare. It will not be free on the cells
that had no headroom, which is the reason this baseline is taken
against the current code and not borrowed from the earlier figures.

## Results

The matrix has not been run yet. This table is filled from a full run,
with p50, p95 and max from `summarise.py` and andris's figures from
`parse-andris-session.py`.

| Link | Activity | n (timeouts) | p50 ms | p95 ms | max ms | Display kbit/s | Ack lag ms | Window waits (count, ms) | Reproduces kerbside? |
|---|---|---|---|---|---|---|---|---|---|
| 20 ms / 50 Mbit | busy | | | | | | | | |
| 20 ms / 50 Mbit | heavy | | | | | | | | |
| 80 ms / 10 Mbit | busy | | | | | | | | |
| 80 ms / 10 Mbit | heavy | | | | | | | | |
| 80 ms / 5 Mbit | busy | | | | | | | | |
| 80 ms / 5 Mbit | heavy | | | | | | | | |
| 150 ms / 2 Mbit | busy | | | | | | | | |
| 150 ms / 2 Mbit | heavy | | | | | | | | |
