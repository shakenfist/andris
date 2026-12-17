#!/bin/bash
# What a desktop costs andris: the CPU of a still session, and the frame
# rate of a scrolling terminal.
#
# The still figure comes from /proc and only from /proc. Andris logs a
# metrics line for an interval only when it sent something in it, so a
# session watching a still desktop logs nothing at all, and the figure
# scripts/client-cost.sh is built to parse does not exist here.
#
# A client is connected for it all the same: the scrub, and every other
# piece of capture, runs inside the display channel's own loop, so an
# andris nobody is watching is an andris doing nothing and a figure from
# it would be a figure about nothing.
#
# There is no zero, either. The scrub re-reads the whole desktop over
# its period, a slice of tile rows each tick, and costs that slice's
# capture and comparison whether or not anything changed. So the still
# figure is a floor rather than a cost, and it has three terms. A
# connected client opens a playback channel, and the capture of the
# run's own silent null sink runs for as long as it listens. The rig
# prices the scrub by measuring at two scrub periods, the sound capture
# by a pass with andris --no-audio, and reports what is neither.
#
# The frame rate is read at the far end, where a frame rate is what
# somebody sees: ryll counts the MARK that ends each frame as
# marks_received on its control socket, and the rate is the difference
# between two polls over the time between them. Andris's own fps field
# counts the same MARKs at the sending end, so the two must agree; when they do not, the rig
# measured the link or the client rather than the desktop, and the pass
# is reported as failed rather than averaged. Andris's own CPU figure is
# held to /proc the same way, as client-cost.sh holds it.
#
# The rate is capped by --frame-interval-ms, so the scroll is measured
# at both the shipped default and the shortest interval andris accepts.
# At the default the only answer available is "the cap"; what the
# pipeline can carry is a question only the shortest interval answers.
#
# The workload sets its own rate, as scripts/e2e-video.py does for
# client-cost.sh, and one written line scrolls the terminal by one row
# -- so the line rate is also how often the desktop changes, and it is
# set above the frame rate being measured. A measured frame rate that
# tracks the line rate rather than the cap is a measurement of the
# workload, so the report prints the cap, the line rate achieved and the
# frame rate together, and says which of the two the figure sits nearer.
#
# Every figure it prints carries the window it was measured over, the
# geometry, the frame cap and the scrub period. A figure whose
# conditions are unrecorded cannot be compared with a later one, and
# comparing it with a later one is the only reason to keep it. The
# geometry is this script's own statement, never inherited.
#
# It never touches a display it did not start. DISPLAY, XAUTHORITY and
# PULSE_SERVER are dropped before anything runs, and the X server is an
# Xvfb of this run's own on a display it chooses itself.
#
# Environment:
#   RYLL    the ryll binary, built by `make ryll-headless` (required)
#   ANDRIS  the andris binary (default target/release/andris)
#   PORT    the port andris listens on, on 127.0.0.1 (default 5941)

set -euo pipefail

usage() {
    cat <<'EOF'
Usage: desktop-cost.sh [options]

Measure what a desktop costs andris: the CPU of a session watching a
still desktop, and the frame rate a scrolling full-screen terminal
reaches, each against this run's own Xvfb and one headless client.

Options:
  --geometry WxH       the Xvfb screen the client watches, which is also
                       the size of the terminal (default 1024x768)
  --duration SECS      the measurement window per pass, at least 20
                       (default 60). A scroll window is rounded down to
                       whole 10 s metrics intervals; a still window is
                       exactly this long, and is printed beside each
                       still figure
  --warmup SECS        seconds discarded after the client is watching and
                       before a window opens, at least 20 so the
                       first frame's metrics line is logged first
                       (default 20)
  --rate LINES_PER_SEC lines a second the scroll workload writes, which
                       is also how often the desktop changes (default 60)
  --scrub-periods LIST comma-separated scrub periods in seconds, one
                       still pass each with sound on, the first being
                       andris's shipped period (default 4,60)
  --silent-scrub-periods LIST
                       the same again with andris started --no-audio, so
                       that the sound capture can be told from the scrub;
                       empty for none (default 4)
  --frame-caps LIST    comma-separated frame intervals in milliseconds,
                       one scroll pass each (default 33,20)
  --min-idle-cores N   how much of the machine must be idle at every
                       sample through a window, counted in cores, for
                       that window's figure to count (default 2)
  --help               print this and exit

A pass fails, and the run exits non-zero, if the client never reaches
the desktop at the stated geometry, if the client drops during the
window, if andris's count of the frames it marked disagrees with ryll's
count of the marks it received, if andris's own CPU figure disagrees
with /proc, if ryll's counters change display channel mid-window, if
the desktop was not still in a still pass, or if the machine as a
whole (this run included) was short of idle cores while a window was open.

Environment: RYLL (required), ANDRIS (default target/release/andris),
PORT (default 5941).
EOF
}

GEOMETRY=1024x768
DURATION=60
WARMUP=20
RATE=60
# andris/src/server/display.rs's SCRUB_PERIOD, which is also
# --scrub-period's default, and a period long enough that the scrub
# costs almost nothing over a window. Both are passed to andris
# explicitly: a figure's scrub period is this script's statement.
SHIPPED_SCRUB_SECS=4
LONG_SCRUB_SECS=60
SCRUB_PERIODS=$SHIPPED_SCRUB_SECS,$LONG_SCRUB_SECS
# The same at the shipped period with andris started --no-audio: one
# still pass is all it takes to price the sound capture, since it is the
# same capture whatever the scrub is doing.
SILENT_SCRUB_PERIODS=$SHIPPED_SCRUB_SECS
# andris/src/config.rs's DEFAULT_FRAME_INTERVAL_MS and
# MIN_FRAME_INTERVAL_MS: the cap as shipped, and the shortest andris
# accepts.
FRAME_CAPS=33,20
# How much of the machine must be idle at every sample through a window
# for its figure to be a figure about andris. A machine with nothing
# spare does not inflate andris's CPU, it starves it: andris waits for a
# core, takes less time than its work wanted, and the window reads low.
# Counted in cores rather than as a share of the machine, so that the
# bar does not move with how many cores there are.
MIN_IDLE_CORES=2

while [ $# -gt 0 ]; do
    case "$1" in
        --geometry) GEOMETRY=${2:?--geometry needs a WxH}; shift 2 ;;
        --duration) DURATION=${2:?--duration needs a number of seconds}; shift 2 ;;
        --warmup) WARMUP=${2:?--warmup needs a number of seconds}; shift 2 ;;
        --rate) RATE=${2:?--rate needs a number of lines a second}; shift 2 ;;
        --scrub-periods) SCRUB_PERIODS=${2:?--scrub-periods needs a list of seconds}; shift 2 ;;
        --silent-scrub-periods)
            SILENT_SCRUB_PERIODS=${2?--silent-scrub-periods needs a list of seconds}
            shift 2
            ;;
        --frame-caps) FRAME_CAPS=${2:?--frame-caps needs a list of milliseconds}; shift 2 ;;
        --min-idle-cores)
            MIN_IDLE_CORES=${2:?--min-idle-cores needs a number of cores}
            shift 2
            ;;
        --help | -h) usage; exit 0 ;;
        *) echo "desktop-cost.sh: unknown option '$1'" >&2; usage >&2; exit 2 ;;
    esac
done

RYLL=${RYLL:?RYLL must name the ryll binary; run this through make desktop-cost}
ANDRIS=${ANDRIS:-target/release/andris}
PORT=${PORT:-5941}
# One client, stated rather than inherited: the still figure is a
# figure about one session and nothing else may connect.
MAX_CLIENTS=1
# The null sink the sound server plays into, as in scripts/e2e.sh.
SINK=desktop-cost
# andris/src/server/stats.rs's STATS_INTERVAL, in seconds: the period of
# the metrics line, and so the unit a scroll window is counted in.
STATS_INTERVAL=10
# The frame cap the still passes run at. A still desktop sends no
# frames, so the cap changes nothing there, but every figure states the
# cap it was measured under.
STILL_FRAME_INTERVAL_MS=33
# andris/src/config.rs's MIN_FRAME_INTERVAL_MS: a shorter cap is refused
# by andris, so refuse it here rather than after the Xvfb is up.
MIN_FRAME_INTERVAL_MS=20
# How far apart andris's count of the frames it marked and ryll's count
# of the marks it received may be before the pass is treated as failed:
# whichever of these is larger. The two windows are aligned to within a
# tenth of a second but are not the same window, and ryll's counters
# trail the wire by up to one batch.
FPS_TOLERANCE_FRAMES=2.0
FPS_TOLERANCE_SHARE=0.15
# The same, in points of a core, for andris's own CPU figure against
# /proc for the same pid; as scripts/client-cost.sh's.
CPU_TOLERANCE_POINTS=2.0
CPU_TOLERANCE_SHARE=0.15
# How many frames a still desktop may be marked in its window and still
# count as still. A marked frame also makes andris log a metrics line for
# its interval, and the check that no metrics line appeared in the window
# fails the pass first, so this allowance only covers a mark whose line is
# logged after that check reads the log. It is not room for a desktop that
# is quietly moving.
STILL_MARKS_ALLOWED=2
# How often MIN_IDLE_CORES is checked while a window is open.
IDLE_SAMPLE_SECS=5
# Readings a window needs before the rig will speak for the machine
# being quiet through it.
IDLE_SAMPLES_NEEDED=3
# How many times one term of the still floor must be the other before the
# report calls it the bigger part of what a still desktop costs. Below
# it the run has not separated them, and saying which is larger would be
# reporting the noise.
DOMINANT_FACTOR=2

# Bounds, in seconds, on each wait.
XVFB_BOUND=10
PULSE_BOUND=10
WORKLOAD_BOUND=30
ANDRIS_BOUND=10
SESSION_BOUND=60
# A session needs a metrics line showing frames going out, and a line
# covers a whole interval.
SCROLLING_BOUND=60
STOP_BOUND=15

if ! [ "$DURATION" -ge $((2 * STATS_INTERVAL)) ] 2>/dev/null; then
    echo "desktop-cost.sh: --duration must be a whole number of seconds, at least 20" >&2
    exit 2
fi
# The client's first frame is always sent at session start, and the metrics
# line covering it is logged up to one interval later. A window opening
# at that moment would contain that line and a still pass would refuse
# itself, so the floor is two intervals.
if ! [ "$WARMUP" -ge $((2 * STATS_INTERVAL)) ] 2>/dev/null; then
    echo "desktop-cost.sh: --warmup must be a whole number of seconds, at least $((2 * STATS_INTERVAL))" >&2
    exit 2
fi
if ! awk -v r="$RATE" 'BEGIN { exit !(r > 0) }'; then
    echo "desktop-cost.sh: --rate must be a positive number of lines a second" >&2
    exit 2
fi
if ! awk -v c="$MIN_IDLE_CORES" 'BEGIN { exit !(c == c + 0 && c >= 0) }'; then
    echo "desktop-cost.sh: --min-idle-cores must be a number of cores, zero or more; \
got '$MIN_IDLE_CORES'" >&2
    exit 2
fi
if ! [[ $GEOMETRY =~ ^[0-9]+x[0-9]+$ ]]; then
    echo "desktop-cost.sh: --geometry must be a WxH, for example 1024x768; got '$GEOMETRY'" >&2
    exit 2
fi
IFS=, read -r -a scrub_periods <<<"$SCRUB_PERIODS"
if [ "${#scrub_periods[@]}" -eq 0 ]; then
    echo "desktop-cost.sh: --scrub-periods needs at least one period" >&2
    exit 2
fi
for period in "${scrub_periods[@]}"; do
    if ! [ "$period" -ge 1 ] 2>/dev/null; then
        echo "desktop-cost.sh: --scrub-periods must be whole seconds, one or more; got '$period'" >&2
        exit 2
    fi
done
silent_scrub_periods=()
if [ -n "$SILENT_SCRUB_PERIODS" ]; then
    IFS=, read -r -a silent_scrub_periods <<<"$SILENT_SCRUB_PERIODS"
fi
for period in ${silent_scrub_periods[@]+"${silent_scrub_periods[@]}"}; do
    if ! [ "$period" -ge 1 ] 2>/dev/null; then
        echo "desktop-cost.sh: --silent-scrub-periods must be whole seconds, one or more; \
got '$period'" >&2
        exit 2
    fi
done
IFS=, read -r -a frame_caps <<<"$FRAME_CAPS"
if [ "${#frame_caps[@]}" -eq 0 ]; then
    echo "desktop-cost.sh: --frame-caps needs at least one cap" >&2
    exit 2
fi
for cap in "${frame_caps[@]}"; do
    if ! [ "$cap" -ge "$MIN_FRAME_INTERVAL_MS" ] 2>/dev/null; then
        echo "desktop-cost.sh: --frame-caps must be whole milliseconds, at least \
$MIN_FRAME_INTERVAL_MS, which is the shortest andris accepts; got '$cap'" >&2
        exit 2
    fi
done

# Whole metrics intervals in a scroll window.
WINDOW_TICKS=$((DURATION / STATS_INTERVAL))
WINDOW_SECONDS=$((WINDOW_TICKS * STATS_INTERVAL))
WIDTH=${GEOMETRY%x*}
HEIGHT=${GEOMETRY#*x}

# Nothing here may reach the desktop this was run from: the client
# watches the Xvfb this run starts and nothing else, and the sound server
# is this run's own. Dropping these means no later change can reach the
# operator's session by inheriting a variable.
unset DISPLAY XAUTHORITY PULSE_SERVER PULSE_COOKIE

here=$(cd "$(dirname "$0")" && pwd)
# Under /tmp, not beside the sources: this runs in the devcontainer
# against a read-only checkout, as scripts/e2e.sh does.
work=$(mktemp -d /tmp/desktop-cost.XXXXXX)

TAG=desktop-cost
# Logs no process this script started writes: the control-socket
# helper's, one per pass, appended as each pass names it.
EXTRA_LOGS=()
# shellcheck source=scripts/e2e-lib.sh
. "$here/e2e-lib.sh"

# What each pass measured, keyed "<pass>:<field>".
declare -A measured=()
# The newest andris log being read, and how many metrics lines it held
# when the current window opened.
log=
window_first=0

# Ryll's display counters, read through the control socket. The client
# lives in scripts/e2e-drive.py and there is one of it: this is a few
# lines around that client, not a second one.
#
# `ready` waits for a surface of the stated size, which is also the
# check that the client is watching the desktop this run started rather
# than answering from somewhere else. `stats` prints one line of
# counters, timestamped at the middle of the call, since what the shell
# wants from two of them is a rate.
cat >"$work/ryll-stats.py" <<'PY'
#!/usr/bin/env python3
"""Ryll's display counters, for scripts/desktop-cost.sh.

Usage: ryll-stats.py SCRIPTS ready SOCKET WIDTH HEIGHT BOUND [NAME=PID...]
       ryll-stats.py SCRIPTS stats SOCKET [NAME=PID...]

SCRIPTS is the directory holding e2e-drive.py, whose Control class, connect()
and display_stats() this borrows; the file itself is written into the run's
working directory, so it cannot find its sibling by its own path. Each
NAME=PID is a process whose death ends the wait at once.

`stats` prints one line:

    marks=N channel=C at=SECONDS connected=0|1

where SECONDS is the monotonic clock at the middle of the call that read the
counters, so that two of these difference into a rate (the clock is
system-wide, so readings from separate invocations difference correctly), and channel is -1 when
no display channel has published yet. The counters count from the session's
start, so each call opening its own connection reads the same totals.
"""

import importlib.util
import os
import subprocess
import sys
import time

CONNECT_BOUND = 15.0


def load_drive(scripts):
    path = os.path.join(scripts, 'e2e-drive.py')
    spec = importlib.util.spec_from_file_location('e2e_drive', path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def main():
    scripts, command = sys.argv[1], sys.argv[2]
    drive = load_drive(scripts)
    control = None
    try:
        if command == 'ready':
            sock, width, height, bound = sys.argv[3], int(sys.argv[4]), int(sys.argv[5]), float(sys.argv[6])
            watch = drive.Watch(sys.argv[7:])
            deadline = time.monotonic() + bound
            control = drive.connect(sock, deadline, watch)
            drive.wait_surface(control, deadline, width, height, watch)
            print('READY', flush=True)
        elif command == 'stats':
            sock = sys.argv[3]
            watch = drive.Watch(sys.argv[4:])
            control = drive.connect(sock, time.monotonic() + CONNECT_BOUND, watch)
            before = time.monotonic()
            display = drive.display_stats(control)
            after = time.monotonic()
            connected = 1 if control.call('status').get('spice_connected') else 0
            print(f'marks={display["marks_received"]} channel={display.get("channel_id", -1)} '
                  f'at={(before + after) / 2:.6f} connected={connected}', flush=True)
        else:
            print(f'FAIL: no such command {command!r}', flush=True)
            return 2
    except (drive.Failure, RuntimeError, EOFError, OSError, KeyError,
            subprocess.SubprocessError) as e:
        print(f'FAIL: {e}', flush=True)
        return 1
    finally:
        if control is not None:
            control.close()
    return 0


if __name__ == '__main__':
    sys.exit(main())
PY

# The field readers the awk programs below share. A metrics line names
# its own fields, so they are read by name rather than by position and a
# field added to the line later does not move them. The frame rate is
# the number the line opens with, so "metrics: " is its name.
read_fields='
    function after(s, pre,    p) {
        p = index(s, pre)
        if (p == 0) return ""
        return substr(s, p + length(pre))
    }
    # The number beginning the text after pre, or 0 where the field is
    # "-", which is how an unavailable reading prints.
    function num(s, pre,    t, i, c, out) {
        t = after(s, pre)
        out = ""
        for (i = 1; i <= length(t); i++) {
            c = substr(t, i, 1)
            if (c ~ /[0-9.]/) out = out c
            else break
        }
        return out + 0
    }
'

# The arithmetic the shell cannot do, since every figure here is a
# fraction. calc FORMAT EXPR prints EXPR in FORMAT; at_least A B exits
# zero when A is at least B.
calc() {
    awk -v fmt="$1" "BEGIN { printf fmt, ($2) }"
}

at_least() {
    awk -v a="$1" -v b="$2" 'BEGIN { exit !(a >= b) }'
}

# The machine's cores, and its total and idle jiffies, from the
# kernel's own counters. A container shares the host's /proc/stat, so
# all three are the whole machine's: that is the point of reading them,
# since the cores andris competes for are the host's. proc(5) puts idle
# in field 5 and iowait, which is also not work, in field 6.
host_cpu() {
    awk '/^cpu[0-9]/ { cores++ }
         $1 == "cpu" { for (i = 2; i <= NF; i++) total += $i; idle = $5 + $6 }
         END { print cores, total, idle }' /proc/stat
}

# idle_cores: how many cores were idle over each IDLE_SAMPLE_SECS slice,
# one a line, until killed. Run in the background for the length of a
# window, so that a figure can be refused for the machine it was taken
# on rather than published with a caveat about it.
idle_cores() {
    local cores total_open idle_open total_close idle_close
    read -r cores total_open idle_open < <(host_cpu)
    while sleep "$IDLE_SAMPLE_SECS"; do
        read -r _ total_close idle_close < <(host_cpu)
        if [ "$total_close" -gt "$total_open" ]; then
            calc '%.2f' "($idle_close - $idle_open) / ($total_close - $total_open) * $cores"
            echo
        fi
        total_open=$total_close
        idle_open=$idle_close
    done
}

# machine_was_quiet PASS: fails, with a FAIL line, unless the machine
# kept MIN_IDLE_CORES spare at every sample while the window was open.
# This is a validity check and not a figure: a window the machine was
# busy through measures how little CPU andris was given, not how much
# its work costs.
machine_was_quiet() {
    local pass=$1 samples min mean
    read -r samples min mean < <(awk 'NF { n++; sum += $1; if (n == 1 || $1 < min) min = $1 }
        END { printf "%d %s %.2f\n", n, (n ? min : "-"), (n ? sum / n : 0) }' \
        "$work/idle-$pass.log")
    measured[$pass:idle_min]=$min
    measured[$pass:idle_mean]=$mean
    if [ "$samples" -lt "$IDLE_SAMPLES_NEEDED" ]; then
        say "FAIL: the window took $samples readings of how busy the machine was, under the \
${IDLE_SAMPLES_NEEDED} it takes to speak for the machine having been quiet"
        return 1
    fi
    if ! at_least "$min" "$MIN_IDLE_CORES"; then
        say "FAIL: the machine had ${min} cores idle at its busiest point in the window, under \
the ${MIN_IDLE_CORES} a figure is measured with here, so the machine as a whole (this run \
included) was short of cores and andris's figure may read low"
        return 1
    fi
}

# The metrics lines in andris's log for this pass, colour stripped.
metrics_lines() {
    plain "$log" | grep 'metrics: ' || true
}

metrics_count() {
    metrics_lines | grep -c '' || true
}

metrics_lines_since() {
    metrics_lines | tail -n "+$((window_first + 1))"
}

# grown_past N: true once andris has logged more than N metrics lines.
# A window opens on one of these, so that the intervals it covers and
# the span between the two polls of ryll's counters are the same window
# to within a tenth of a second; a mean frame rate compared across two
# windows that do not line up is a comparison of two different things.
grown_past() {
    [ "$(metrics_count)" -gt "$1" ]
}

# scrolling: true once andris's newest metrics line reports frames going
# out, so that the warm-up that follows is a warm-up of the steady
# state.
scrolling() {
    metrics_lines | tail -n1 | awk "$read_fields"'
        { out = num($0, "metrics: ") > 0 }
        END { exit !out }'
}

# window_full TICKS: true once the window holds TICKS metrics lines.
window_full() {
    [ "$(metrics_lines_since | grep -c '' || true)" -ge "$1" ]
}

# Reduce a scroll window to the numbers the report needs. Each metrics
# line covers one interval of the one session, and every interval is the
# same length, so the mean over lines is the figure over the window.
summarise_window() {
    awk "$read_fields"'
        {
            lines++
            fps += num($0, "metrics: ")
            cpu += num($0, "process cpu ")
            kbps += num($0, "display ")
        }
        END {
            printf "lines %d\n", lines
            printf "fps %.2f\n", lines ? fps / lines : 0
            printf "cpu %.2f\n", lines ? cpu / lines : 0
            printf "display_kbps %.0f\n", lines ? kbps / lines : 0
        }'
}

# ryll_stats PASS SOCKET: one poll of ryll's counters into
# marks/channel/at/connected, or a failed pass.
ryll_stats() {
    local pass=$1 sock=$2
    if ! python3 "$work/ryll-stats.py" "$here" stats "$sock" "ryll=${pids[ryll-$pass]}" \
        >>"$work/control-$pass.log" 2>&1; then
        say "FAIL: ryll's display counters could not be read through its control socket"
        return 1
    fi
    local fields=() field
    read -r -a fields <<<"$(grep '^marks=' "$work/control-$pass.log" | tail -n1)"
    for field in "${fields[@]}"; do
        measured[$pass:${field%%=*}]=${field#*=}
    done
    if [ "${measured[$pass:connected]}" != 1 ]; then
        say "FAIL: ryll is no longer connected to andris, so the window measured a dropped client"
        return 1
    fi
}

# Everything a pass starts, in the order it starts it: andris, then the
# workload if the pass has one, then the one client, then the wait for
# that client to be watching a desktop of the stated size.
#
# `sound` off starts andris --no-audio, which offers no playback channel
# at all. Nothing waited on below is a playback channel -- the client is
# waited for on the display surface it paints -- so the pass runs the
# same either way. --audio-source is never passed, which is what lets
# --no-audio in: clap refuses the two together.
start_pass() {
    local pass=$1 interval=$2 period=$3 workload=$4 sound=$5
    local quiet=()
    if [ "$sound" = off ]; then
        quiet=(--no-audio)
    fi
    log=$work/andris-$pass.log
    start "andris-$pass" env RUST_LOG=info NO_COLOR=1 "$ANDRIS" --platform x11 \
        --display "$X_DISPLAY" --listen "127.0.0.1:$PORT" --ticket-file "$ticket_file" \
        --max-clients "$MAX_CLIENTS" --frame-interval-ms "$interval" --scrub-period "$period" \
        ${quiet[@]+"${quiet[@]}"}
    wait_until "$ANDRIS_BOUND" "andris-$pass" \
        "andris listening on $PORT at a ${interval} ms frame cap, a ${period} s scrub period \
and sound $sound" \
        grep -q "plain listener ready" "$log" || return 1

    if [ -n "$workload" ]; then
        # Before the client, and painting to its own schedule from here
        # until the pass ends: the workload drives the desktop, and a
        # workload that waited for a client would make the passes
        # incomparable.
        start "$workload" env DISPLAY="$X_DISPLAY" python3 -u "$here/e2e-scroll.py" \
            --geometry "$GEOMETRY" --rate "$RATE"
        wait_until "$WORKLOAD_BOUND" "$workload" \
            "a ${GEOMETRY} terminal taking ${RATE} lines a second" \
            grep -qx 'READY' "$work/$workload.log" || return 1
    fi

    start "ryll-$pass" env NO_COLOR=1 PULSE_SERVER="$no_sound_server" "$RYLL" --headless \
        --file "$work/andris.vv" --control-socket "$work/ryll-$pass.sock" --verbose
    EXTRA_LOGS+=("control-$pass")
    if ! python3 "$work/ryll-stats.py" "$here" ready "$work/ryll-$pass.sock" "$WIDTH" "$HEIGHT" \
        "$SESSION_BOUND" "ryll=${pids[ryll-$pass]}" "andris=${pids[andris-$pass]}" \
        >"$work/control-$pass.log" 2>&1; then
        say "FAIL: no client watching a ${GEOMETRY} desktop within ${SESSION_BOUND}s"
        return 1
    fi
    say "a client is watching the ${GEOMETRY} desktop"
}

# warm_up PASS: the seconds before a window opens, discarded.
warm_up() {
    local pass=$1
    if [ "$WARMUP" -gt 0 ]; then
        say "warming up for ${WARMUP}s"
        sleep "$WARMUP"
        if ! alive "${pids[andris-$pass]}"; then
            say "FAIL: andris exited during the warm-up"
            return 1
        fi
    fi
}

# no_errors_logged PASS: fails, with a FAIL line, if andris logged an
# ERROR in the pass.
no_errors_logged() {
    if plain "$log" | grep ' ERROR ' >/dev/null; then
        say "FAIL: andris logged an ERROR in the $1 pass"
        return 1
    fi
}

# One still pass: a client watching a desktop that nothing is changing,
# at the given scrub period. The figure is andris's whole process CPU
# over the window, read from /proc at each end of it, because an
# interval in which andris sent nothing logs no metrics line to read.
run_still() {
    local period=$1 sound=$2
    local pass=still-$period-$sound
    say "--- still desktop, ${period}s scrub period, sound ${sound} ---"
    start_pass "$pass" "$STILL_FRAME_INTERVAL_MS" "$period" '' "$sound" || return 1
    warm_up "$pass" || return 1

    local cpu_open wall_open marks_open channel_open metrics_open
    ryll_stats "$pass" "$work/ryll-$pass.sock" || return 1
    marks_open=${measured[$pass:marks]}
    metrics_open=$(metrics_count)
    channel_open=${measured[$pass:channel]}
    cpu_open=$(proc_cpu_us "${pids[andris-$pass]}")
    wall_open=$(now_us)

    say "measuring for ${DURATION}s with nothing touching the desktop"
    start "idle-$pass" idle_cores
    sleep "$DURATION"
    stop "idle-$pass" TERM any || return 1
    if ! alive "${pids[andris-$pass]}"; then
        say "FAIL: andris exited during the window"
        return 1
    fi

    local cpu_close wall_close
    cpu_close=$(proc_cpu_us "${pids[andris-$pass]}")
    wall_close=$(now_us)
    ryll_stats "$pass" "$work/ryll-$pass.sock" || return 1

    stop "ryll-$pass" INT || return 1
    stop "andris-$pass" TERM || return 1
    no_errors_logged "${period}s still with sound $sound" || return 1

    measured[$pass:cpu]=$(calc '%.2f' "($cpu_close - $cpu_open) / ($wall_close - $wall_open) * 100")
    measured[$pass:window]=$(calc '%.1f' "($wall_close - $wall_open) / 1e6")
    measured[$pass:marks_window]=$((${measured[$pass:marks]} - marks_open))

    # The desktop has to have been still for the figure to be a still
    # figure, and a frame marked is andris saying it was not.
    if [ "${measured[$pass:channel]}" != "$channel_open" ]; then
        say "FAIL: ryll's counters changed display channel (${channel_open} to \
${measured[$pass:channel]}) during the window, so the frames in it cannot be counted"
        return 1
    fi
    if [ "${measured[$pass:marks_window]}" -gt "$STILL_MARKS_ALLOWED" ]; then
        say "FAIL: ${measured[$pass:marks_window]} frames were marked in the window, over the \
${STILL_MARKS_ALLOWED} a still desktop is allowed, so the desktop was not still"
        return 1
    fi
    # Stream frames carry no MARK, so the count above cannot see a
    # stream; any metrics line can, since an interval that sent
    # anything at all logs one.
    if [ "$(metrics_count)" -gt "$metrics_open" ]; then
        say "FAIL: andris logged $(($(metrics_count) - metrics_open)) metrics lines in the window, \
so it sent frames (possibly a video stream, which is not marked, or sound) and the desktop was not still"
        return 1
    fi
    machine_was_quiet "$pass" || return 1
    say "andris used ${measured[$pass:cpu]}% of a core over ${measured[$pass:window]}s, \
marking ${measured[$pass:marks_window]} frames, with ${measured[$pass:idle_min]} cores idle at \
the machine's busiest"
}

# One scroll pass: a full-screen terminal scrolling at the workload's
# own rate, at the given frame cap. The figure is the rate of the MARKs
# ryll received, cross-checked against andris's count of the ones it
# sent.
run_scroll() {
    local interval=$1
    local pass=scroll-$interval workload=scroll-$interval
    say "--- scrolling terminal, ${interval} ms frame cap ---"
    start_pass "$pass" "$interval" "$SHIPPED_SCRUB_SECS" "$workload" on || return 1
    wait_until "$SCROLLING_BOUND" "andris-$pass" "andris sending frames of the scroll" \
        scrolling || return 1
    warm_up "$pass" || return 1

    # The window opens on a fresh metrics line, so that the intervals it
    # covers and the span between the two counter polls are the same
    # window.
    local lines_before
    lines_before=$(metrics_count)
    wait_until "$((STATS_INTERVAL + 5))" "andris-$pass" "a metrics interval to open the window on" \
        grown_past "$lines_before" || return 1
    window_first=$(metrics_count)

    local cpu_open wall_open marks_open channel_open at_open
    ryll_stats "$pass" "$work/ryll-$pass.sock" || return 1
    marks_open=${measured[$pass:marks]}
    channel_open=${measured[$pass:channel]}
    at_open=${measured[$pass:at]}
    cpu_open=$(proc_cpu_us "${pids[andris-$pass]}")
    wall_open=$(now_us)

    say "measuring for ${WINDOW_SECONDS}s (${WINDOW_TICKS} metrics intervals)"
    start "idle-$pass" idle_cores
    wait_until "$((WINDOW_SECONDS + 2 * STATS_INTERVAL + 10))" "andris-$pass" \
        "${WINDOW_TICKS} metrics intervals" window_full "$WINDOW_TICKS" || return 1
    stop "idle-$pass" TERM any || return 1

    local cpu_close wall_close
    ryll_stats "$pass" "$work/ryll-$pass.sock" || return 1
    cpu_close=$(proc_cpu_us "${pids[andris-$pass]}")
    wall_close=$(now_us)
    metrics_lines_since >"$work/window-$pass.txt"

    # The workload is asked to stop writing and to say what rate it
    # reached. The window is closed, so quieting the desktop changes no
    # number, and the client is then stopped idle rather than mid frame.
    kill -USR1 "${pids[$workload]}"
    wait_until "$WORKLOAD_BOUND" "$workload" "the workload's own count of what it wrote" \
        grep -q '^STOPPED ' "$work/$workload.log" || return 1
    local fields=() field
    read -r -a fields <<<"$(grep '^STOPPED ' "$work/$workload.log" | tail -n1)"
    for field in "${fields[@]}"; do
        case "$field" in
            *=*) measured[$pass:workload_${field%%=*}]=${field#*=} ;;
        esac
    done
    stop "$workload" TERM any || return 1
    stop "ryll-$pass" INT || return 1
    stop "andris-$pass" TERM || return 1
    no_errors_logged "${interval} ms scroll" || return 1

    local key value
    while read -r key value; do
        measured[$pass:$key]=$value
    done < <(summarise_window <"$work/window-$pass.txt")
    if [ "${measured[$pass:lines]}" -lt "$WINDOW_TICKS" ]; then
        say "FAIL: the window held ${measured[$pass:lines]} metrics intervals, not ${WINDOW_TICKS}"
        return 1
    fi

    if [ "${measured[$pass:channel]}" != "$channel_open" ]; then
        say "FAIL: ryll's counters changed display channel (${channel_open} to \
${measured[$pass:channel]}) during the window, so the difference between the polls is not a \
frame rate"
        return 1
    fi

    # The frame rate: the rate of the MARKs the client received.
    measured[$pass:fps_client]=$(calc '%.2f' \
        "(${measured[$pass:marks]} - $marks_open) / (${measured[$pass:at]} - $at_open)")
    measured[$pass:marks_window]=$((${measured[$pass:marks]} - marks_open))
    measured[$pass:client_window]=$(calc '%.1f' "${measured[$pass:at]} - $at_open")
    measured[$pass:cap_fps]=$(calc '%.1f' "1000 / $interval")

    # And the cross-check: andris counted the same MARKs as it sent
    # them, so a pass whose two counts disagree measured the link or the
    # client rather than the desktop, and is not a frame rate for
    # andris.
    local sent=${measured[$pass:fps]} got=${measured[$pass:fps_client]} allowed apart
    allowed=$(calc '%.2f' "$FPS_TOLERANCE_FRAMES > $sent * $FPS_TOLERANCE_SHARE \
? $FPS_TOLERANCE_FRAMES : $sent * $FPS_TOLERANCE_SHARE")
    apart=$(calc '%.2f' "$sent > $got ? $sent - $got : $got - $sent")
    measured[$pass:fps_apart]=$apart
    if ! at_least "$allowed" "$apart"; then
        say "FAIL: andris marked ${sent} frames a second and ryll received ${got} marks a second, \
${apart} apart, where ${allowed} is the most allowed"
        return 1
    fi
    say "ryll received ${got} marks a second; andris marked ${sent}, within ${allowed}"

    # The same shape of check for the CPU figure, as
    # scripts/client-cost.sh makes it.
    local reported=${measured[$pass:cpu]} external
    external=$(calc '%.2f' "($cpu_close - $cpu_open) / ($wall_close - $wall_open) * 100")
    measured[$pass:cpu_external]=$external
    allowed=$(calc '%.2f' "$CPU_TOLERANCE_POINTS > $external * $CPU_TOLERANCE_SHARE \
? $CPU_TOLERANCE_POINTS : $external * $CPU_TOLERANCE_SHARE")
    apart=$(calc '%.2f' "$reported > $external ? $reported - $external : $external - $reported")
    if ! at_least "$allowed" "$apart"; then
        say "FAIL: andris reported ${reported}% of a core and /proc says ${external}%, \
${apart} points apart, where ${allowed} is the most allowed"
        return 1
    fi
    say "andris reported ${reported}% of a core; /proc says ${external}%, within ${allowed} points"
    machine_was_quiet "$pass" || return 1

    # Which of the two limits the figure sits nearer. The cap is the
    # thing being measured; the workload's line rate is the thing that
    # would be measured instead if the terminal could not keep up.
    local achieved=${measured[$pass:workload_rate]}
    if awk -v f="$got" -v w="$achieved" -v c="${measured[$pass:cap_fps]}" \
        'BEGIN { wd = f > w ? f - w : w - f; cd = f > c ? f - c : c - f; exit !(wd < cd) }'; then
        measured[$pass:nearer]=workload
        say "NOTE: ${got} fps is nearer the workload's ${achieved} lines a second than the \
${measured[$pass:cap_fps]} fps the ${interval} ms cap allows, so the workload may be the limit \
and this pass is not a measurement of andris alone"
    else
        measured[$pass:nearer]=cap
    fi
}

# The report: one table a workload, each under the conditions it was
# measured in.
report() {
    local period interval
    echo
    echo "### A still desktop"
    echo
    echo "Geometry ${GEOMETRY}, one connected client, no workload and no input, a" \
        "${STILL_FRAME_INTERVAL_MS} ms frame cap, ${WARMUP} s warm-up and then" \
        "${DURATION} s measured. The CPU figure is andris's whole process over the" \
        "window, read from /proc at each end of it: an interval in which andris sent" \
        "nothing logs no metrics line, so on a still desktop there is no line to read."
    echo
    echo "The sound column says whether andris was capturing the run's silent null sink," \
        "which is the shipped configuration and what a listening client gets, or was" \
        "started with --no-audio, which offers no playback channel at all."
    echo
    echo "| scrub period (s) | sound | CPU (% of a core) | window (s) |" \
        "frames marked in the window | cores idle, least | cores idle, mean |"
    echo "|---|---|---|---|---|---|---|"
    for period in "${scrub_periods[@]}"; do
        still_row "$period" on
    done
    for period in ${silent_scrub_periods[@]+"${silent_scrub_periods[@]}"}; do
        still_row "$period" off
    done
    echo
    echo "#### What the floor is made of"
    echo
    floor_terms

    echo
    echo "### A scrolling terminal"
    echo
    local first=scroll-${frame_caps[0]}
    echo "Geometry ${GEOMETRY}, an xterm filling it at" \
        "${measured[$first:workload_cols]}x${measured[$first:workload_rows]} cells," \
        "the workload asked for ${RATE} lines a second, one connected client with its" \
        "playback channel open on a silent null sink, a ${SHIPPED_SCRUB_SECS} s scrub" \
        "period, ${WARMUP} s warm-up and then ${WINDOW_SECONDS} s measured" \
        "(${WINDOW_TICKS} metrics intervals)."
    echo
    echo "One written line scrolls the terminal by one row, so the workload's line rate is" \
        "also how often the desktop changes. The last column says whether the frame rate" \
        "sits nearer the cap, which is what this measures, or nearer the line rate, which" \
        "would mean the workload was the limit rather than andris."
    echo
    echo "| frame cap (ms) | the cap in fps | fps (ryll's marks) | fps (andris) | apart |" \
        "marks in the window | lines a second written | CPU (% of a core) | /proc says |" \
        "display (kbit/s; the write-up converts to Mbit/s) | nearer | cores idle, least | cores idle, mean |"
    echo "|---|---|---|---|---|---|---|---|---|---|---|---|---|"
    for interval in "${frame_caps[@]}"; do
        local pass=scroll-$interval
        printf '| %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |\n' \
            "$interval" "${measured[$pass:cap_fps]}" "${measured[$pass:fps_client]}" \
            "${measured[$pass:fps]}" "${measured[$pass:fps_apart]}" \
            "${measured[$pass:marks_window]}" "${measured[$pass:workload_rate]}" \
            "${measured[$pass:cpu]}" "${measured[$pass:cpu_external]}" \
            "${measured[$pass:display_kbps]}" "${measured[$pass:nearer]}" \
            "${measured[$pass:idle_min]}" "${measured[$pass:idle_mean]}"
    done
}

# still_row PERIOD SOUND: one row of the still table.
still_row() {
    local pass=still-$1-$2
    printf '| %s | %s | %s | %s | %s | %s | %s |\n' "$1" "$2" "${measured[$pass:cpu]}" \
        "${measured[$pass:window]}" "${measured[$pass:marks_window]}" \
        "${measured[$pass:idle_min]}" "${measured[$pass:idle_mean]}"
}

# term DIFFERENCE FLOOR: a difference between two still figures as a share of
# the shipped one, FLOOR, or the empty string when it came out at or below
# zero, which is a difference the run did not resolve rather than a
# negative cost.
term() {
    if at_least 0 "$1" || at_least 0 "$2"; then
        echo ''
    else
        calc '%.0f' "$1 / $2 * 100"
    fi
}

# The shipped still figure broken into the two things that are known to
# cost CPU on a desktop nobody is touching -- the scrub and the sound
# capture -- each priced by the pass that turns it down, and whatever is
# left over. Differencing two scrub periods alone would hand the scrub a
# floor that may be mostly something else.
floor_terms() {
    local short=${scrub_periods[0]} floor
    floor=${measured[still-$short-on:cpu]}
    echo "A still session in the shipped configuration -- a ${short} s scrub period, sound on" \
        "-- cost **${floor}% of a core**. What that is made of, each term priced by the pass" \
        "that turns one thing down:"
    echo

    local scrub_drop='' audio_drop='' scrub_share='' audio_share=''
    if [ "${#scrub_periods[@]}" -ge 2 ]; then
        local long=${scrub_periods[-1]}
        scrub_drop=$(calc '%.2f' "$floor - ${measured[still-$long-on:cpu]}")
        scrub_share=$(term "$scrub_drop" "$floor")
        echo "- **the scrub**: stretching its period from ${short} s to ${long} s took" \
            "${scrub_drop} points off, $(share_text "$scrub_share")."
    else
        echo "- **the scrub**: not measured, which needs the still desktop at two scrub" \
            "periods; this run measured ${scrub_periods[*]}."
    fi
    if [ "${#silent_scrub_periods[@]}" -ge 1 ]; then
        local silent=${silent_scrub_periods[0]}
        audio_drop=$(calc '%.2f' "$floor - ${measured[still-$silent-off:cpu]}")
        audio_share=$(term "$audio_drop" "$floor")
        echo "- **the sound capture**: --no-audio at a ${silent} s scrub period took" \
            "${audio_drop} points off, $(share_text "$audio_share")."
    else
        echo "- **the sound capture**: not measured, which needs a pass with --no-audio;" \
            "this run took none."
    fi
    if [ -n "$scrub_share" ] && [ -n "$audio_share" ]; then
        local rest
        rest=$(calc '%.2f' "$floor - $scrub_drop - $audio_drop")
        if at_least 0 "$rest"; then
            echo "- **neither**: nothing the run resolved -- the two terms above account for" \
                "the whole floor within what one window resolves."
        else
            echo "- **neither**: ${rest} points, which is the rest of a connected session --" \
                "its channels and the display loop's own tick."
        fi
    fi

    echo
    if [ -n "$scrub_share" ] && [ -n "$audio_share" ]; then
        local larger='the sound capture'
        local smaller=$scrub_drop bigger=$audio_drop
        if at_least "$scrub_drop" "$audio_drop"; then
            larger='the scrub'
            smaller=$audio_drop
            bigger=$scrub_drop
        fi
        if at_least "$bigger" "$(calc '%.4f' "$smaller * $DOMINANT_FACTOR")"; then
            echo "**Most of what a still desktop costs andris here is ${larger}.**"
        else
            echo "The two terms are within ${DOMINANT_FACTOR}x of each other, so this run does" \
                "not say which of them the floor mostly is."
        fi
        echo
    fi
    echo "Each figure is one window of one run, so a difference of a fraction of a point is" \
        "at the edge of what this resolves: read a small term as an upper bound on what that" \
        "thing costs rather than as its size."
}

# share_text SHARE: how a term reads beside the floor.
share_text() {
    if [ -z "$1" ]; then
        echo "which is nothing this run could resolve: the figure did not fall"
    else
        echo "$1% of the floor"
    fi
}

say "$("$RYLL" --version 2>&1 | head -n1 || true); $("$ANDRIS" --version 2>&1 | head -n1 || true)"
say "geometry $GEOMETRY, ${WARMUP}s warm-up then a window per pass; still at scrub periods \
${scrub_periods[*]} and scroll at ${frame_caps[*]} ms caps, ${RATE} lines a second"

# 1. The X server, on a display it chooses itself, and 2. the sound
# server with a null sink of its own; see scripts/e2e-lib.sh.
start_xvfb "$GEOMETRY" "$XVFB_BOUND"
start_pulse "$SINK" "$PULSE_BOUND"

# 3. The ticket and the .vv the client of every pass connects with. Each
# pass starts its own andris on the same port, so one .vv does.
make_ticket
write_vv "$work/andris.vv" "$PORT"

# 4. The passes. A pass that cannot be validated is a failed run, not a
# figure with a caveat: a rig that reports an unvalidatable number is
# worse than one that refuses.
for period in "${scrub_periods[@]}"; do
    if ! run_still "$period" on; then
        say "FAIL: the still pass at a ${period}s scrub period did not produce a measurement"
        exit 1
    fi
done
for period in ${silent_scrub_periods[@]+"${silent_scrub_periods[@]}"}; do
    if ! run_still "$period" off; then
        say "FAIL: the still pass at a ${period}s scrub period with sound off did not produce \
a measurement"
        exit 1
    fi
done
for cap in "${frame_caps[@]}"; do
    if ! run_scroll "$cap"; then
        say "FAIL: the scroll pass at a ${cap} ms frame cap did not produce a measurement"
        exit 1
    fi
done

stop xvfb TERM any
stop pulse TERM

report

passed=true
say "PASS"
