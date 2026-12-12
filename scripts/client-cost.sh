#!/bin/bash
# What a SPICE client costs andris, measured rather than estimated.
#
# Andris cannot attribute CPU to one session: sessions are tokio tasks on
# a shared runtime and capture runs on its blocking pool, so the thread
# that burns the CPU is not the session's. The marginal cost of a client
# is therefore produced by subtraction -- the same workload against one,
# two and three concurrent headless ryll clients, and the cost of a
# client is the difference between the passes.
#
# The workload drives the desktop, not the clients: scripts/e2e-video.py
# paints a moving picture at a fixed rate on its own schedule, whatever
# is or is not connected. A workload that depended on the number of
# clients would make the passes incomparable, and a difference between
# incomparable passes is not a marginal cost.
#
# Holding the desktop still is not enough, because andris has two
# encoders and which one a session uses is not the operator's choice.
# An area promotes to a stream only once its tiles have each changed in
# enough frames, closely enough together (andris/src/server/updates/
# heat.rs), and under contention a session falls behind often enough
# that part of its hot area stops qualifying: one session streams the
# whole picture while another streams part of it and draws the rest, at
# many times the bandwidth, for the same desktop. Averaged into a table
# that reads as the cost of a client when it is the cost of an encoder.
# So --workload names the path: `draws` gives every client --no-h264,
# so nothing can promote, which is the deterministic mode; `stream`
# waits for every session to be streaming with no draws at all.
# docs/development.md has the measured figures, and the options.
#
# Each pass starts its own andris with --max-clients 3 and, before it
# samples anything, waits for andris to say in its own metrics line that
# exactly N sessions are live -- ryll opens two connections per
# reconnect attempt (ryll#810), so three ryll processes can be three
# sessions of which one is a zombie -- waits for every session to show
# the mode's path for a whole interval, and then discards a warm-up.
#
# After the window it decides whether the pass is usable: every session
# must have stayed on the mode's path and their bitrates must agree
# within SPREAD_FACTOR, and andris's own CPU figure must agree with
# /proc for the same pid. A pass that fails any of those is reported as
# failed rather than averaged, and a run whose passes did not all take
# one path prints no marginal table. An instrument that silently reports
# incomparable passes is worse than one that refuses.
#
# Every per-session figure it prints is that session's whole total over
# the window, never a per-event mean. From the capture total it prints
# the ceiling on what a shared capture -- one capture per frame feeding
# N encoders -- could ever save: (N - 1) x the per-session capture time,
# as a share of one core. Encoding cannot be shared, because the
# clients' shadows diverge by join time and ack window, so capture is
# the whole of the duplication a shared capture could remove.
#
# It never touches a display it did not start. DISPLAY, XAUTHORITY and
# PULSE_SERVER are dropped before anything runs, and the X server is an
# Xvfb of this run's own on a display it chooses itself.
#
# Environment:
#   RYLL    the ryll binary, built by `make ryll-headless` (required)
#   ANDRIS  the andris binary (default target/release/andris)
#   PORT    the port andris listens on, on 127.0.0.1 (default 5940)

set -euo pipefail

usage() {
    cat <<'EOF'
Usage: client-cost.sh [options]

Measure what each additional SPICE client costs andris, by running one
workload against one, two and three concurrent headless clients.

Options:
  --workload MODE  which encoder to measure: draws, where every client
                   is given --no-h264 so nothing streams, or stream,
                   where every session must be streaming before the
                   window opens (default draws)
  --geometry WxH   the Xvfb screen the clients watch (default 1024x768)
  --duration SECS  the measurement window per pass, rounded down to
                   whole 10 s metrics intervals, at least 20 (default 60)
  --warmup SECS    seconds discarded after every session has reached the
                   mode's path and before the window opens (default 20)
  --clients LIST   comma-separated client counts to measure, in order
                   (default 1,2,3)
  --video WxH      the moving picture the workload paints (default 640x480)
  --fps N          frames a second the workload aims for (default 25)
  --help           print this and exit

A pass fails, and the run exits non-zero, if the live session count
never settles at N, if andris's own CPU figure disagrees with /proc, if
a session did not take the mode's path, or if the sessions' bitrates
disagree by more than half.

Environment: RYLL (required), ANDRIS (default target/release/andris),
PORT (default 5940).
EOF
}

WORKLOAD=draws
GEOMETRY=1024x768
DURATION=60
WARMUP=20
CLIENT_COUNTS=1,2,3
VIDEO=640x480
FPS=25

while [ $# -gt 0 ]; do
    case "$1" in
        --workload) WORKLOAD=${2:?--workload needs draws or stream}; shift 2 ;;
        --geometry) GEOMETRY=${2:?--geometry needs a WxH}; shift 2 ;;
        --duration) DURATION=${2:?--duration needs a number of seconds}; shift 2 ;;
        --warmup) WARMUP=${2:?--warmup needs a number of seconds}; shift 2 ;;
        --clients) CLIENT_COUNTS=${2:?--clients needs a list of counts}; shift 2 ;;
        --video) VIDEO=${2:?--video needs a WxH}; shift 2 ;;
        --fps) FPS=${2:?--fps needs a number}; shift 2 ;;
        --help | -h) usage; exit 0 ;;
        *) echo "client-cost.sh: unknown option '$1'" >&2; usage >&2; exit 2 ;;
    esac
done

RYLL=${RYLL:?RYLL must name the ryll binary; run this through make client-cost}
ANDRIS=${ANDRIS:-target/release/andris}
PORT=${PORT:-5940}
# The highest client count any pass runs, passed to andris explicitly
# rather than left to the shipped default, so that the cap is this
# script's statement and not something it inherits.
MAX_CLIENTS=3
# The null sink the sound server plays into, as in scripts/e2e.sh: a
# client's playback channel is part of what a client costs.
SINK=client-cost
# andris/src/server/stats.rs's STATS_INTERVAL, in seconds: the period of
# the metrics line, and so the unit the measurement window is counted
# in. A line is logged per interval whether or not the one before it
# was, so every line covers exactly one of these.
STATS_INTERVAL=10
# How far apart andris's own CPU figure and this script's reading of
# /proc for the same pid may be before the pass is treated as failed:
# whichever of these is larger. The two windows are aligned to interval
# boundaries but not identical, so exact agreement is not expected.
CPU_TOLERANCE_POINTS=2.0
CPU_TOLERANCE_SHARE=0.15
# How much more display bandwidth the busiest session of a pass may use
# than the quietest before the pass is unusable. The sessions watch one
# desktop over one loopback, so a real difference between them means
# they are not doing the same work.
SPREAD_FACTOR=1.5

# Bounds, in seconds, on each wait.
XVFB_BOUND=10
PULSE_BOUND=10
WORKLOAD_BOUND=30
ANDRIS_BOUND=10
SESSIONS_BOUND=60
# Reaching the path can take several intervals: a session needs a
# metrics line showing it, and in stream mode it needs to promote first.
PATH_BOUND=90
STOP_BOUND=15

case "$WORKLOAD" in
    draws | stream) ;;
    *)
        echo "client-cost.sh: --workload must be draws or stream; got '$WORKLOAD'" >&2
        exit 2
        ;;
esac
if ! [ "$DURATION" -ge $((2 * STATS_INTERVAL)) ] 2>/dev/null; then
    echo "client-cost.sh: --duration must be a whole number of seconds, at least 20" >&2
    exit 2
fi
if ! [ "$WARMUP" -ge 0 ] 2>/dev/null; then
    echo "client-cost.sh: --warmup must be a whole number of seconds, zero or more" >&2
    exit 2
fi
# Whole metrics intervals per session in the window.
WINDOW_TICKS=$((DURATION / STATS_INTERVAL))
WINDOW_SECONDS=$((WINDOW_TICKS * STATS_INTERVAL))

# Nothing here may reach the desktop this was run from: the clients
# watch the Xvfb this run starts and nothing else, and the sound server
# is this run's own. Dropping these means no later change can reach the
# operator's session by inheriting a variable.
unset DISPLAY XAUTHORITY PULSE_SERVER PULSE_COOKIE

here=$(cd "$(dirname "$0")" && pwd)
# Under /tmp, not beside the sources: this runs in the devcontainer
# against a read-only checkout, as scripts/e2e.sh does.
work=$(mktemp -d /tmp/client-cost.XXXXXX)

TAG=client-cost
# Logs no process this script started writes. There are none: every
# process goes through start(), so cleanup finds them all.
EXTRA_LOGS=()
# shellcheck source=scripts/e2e-lib.sh
. "$here/e2e-lib.sh"

# What each pass measured, keyed "<clients>:<field>".
declare -A measured=()
# The per-session rows of every pass, in order, for the detail table.
session_rows=()

# The field readers every awk program below shares. A metrics line names
# its own fields, so they are read by name rather than by position and a
# field added to the line later does not move them. `encode` and
# `capture` each appear once before any longer field that contains them
# ("stream encode", "opus encode"), so the first match is the right one.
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
    function session(s) {
        if (!match(s, /session=[0-9]+/)) return ""
        return substr(s, RSTART + 8, RLENGTH - 8)
    }
    function draws(s) {
        return num(s, "lz4=") + num(s, "bitmap=") + num(s, "jpeg=")
    }
'

say "$("$RYLL" --version 2>&1 | head -n1 || true); $("$ANDRIS" --version 2>&1 | head -n1 || true)"
say "workload $WORKLOAD, geometry $GEOMETRY, picture ${VIDEO} at ${FPS} fps, ${WARMUP}s warm-up \
then a ${WINDOW_SECONDS}s window (${WINDOW_TICKS} intervals) per pass"

# The metrics lines in andris's log for this pass, colour stripped.
metrics_lines() {
    plain "$log" | grep 'metrics: ' || true
}

metrics_count() {
    metrics_lines | grep -c '' || true
}

# The metrics lines logged since the window opened.
window_lines() {
    metrics_lines | tail -n "+$((window_first + 1))"
}

# The `clients` field of the newest metrics line, or nothing if there is
# none yet.
newest_clients() {
    metrics_lines | tail -n1 | sed -n 's/.*clients \([0-9]*\).*/\1/p'
}

# clients_settled N: true once andris's newest metrics line says N
# sessions are live. More than N, which ryll#810 can produce, never
# matches, so the pass fails rather than measuring the wrong thing.
clients_settled() {
    [ "$(newest_clients)" = "$1" ]
}

# every_session_ticked N: true once N distinct sessions have each logged
# a metrics line, so that the wait below has every session to look at.
every_session_ticked() {
    metrics_lines | awk -v want="$1" "$read_fields"'
        { if (session($0) != "") seen[session($0)] = 1 }
        END { n = 0; for (s in seen) n++; exit !(n >= want) }'
}

# on_path MODE N: true once each of the N sessions has logged a metrics
# line showing it on MODE's path for a whole interval -- in draws mode
# draws and no stream frames, in stream mode stream frames and no draws.
# A whole interval, rather than the moment of promotion, is what makes
# the warm-up that follows a warm-up of the steady state.
on_path() {
    metrics_lines | awk -v mode="$1" -v n="$2" "$read_fields"'
        function ok(s) {
            if (mode == "draws") return draws(s) > 0 && num(s, "stream frames ") == 0
            return num(s, "stream frames ") > 0 && draws(s) == 0
        }
        {
            if (session($0) == "") next
            # The latest line of each session decides: a session that
            # has changed path must show the new one.
            good[session($0)] = ok($0)
        }
        END { c = 0; for (s in good) if (good[s]) c++; exit !(c >= n) }'
}

# window_full TICKS N: true once each of the N sessions has logged TICKS
# metrics lines since the window opened.
window_full() {
    window_lines | awk -v want="$1" -v n="$2" "$read_fields"'
        { if (session($0) != "") seen[session($0)]++ }
        END { c = 0; for (s in seen) if (seen[s] >= want) c++; exit !(c >= n) }'
}

# proc_cpu_us PID: the process's user plus system time so far, in
# microseconds, read from outside it. /proc/<pid>/stat's utime and stime
# are fields 14 and 15, counted in USER_HZ, which proc(5) fixes at 100;
# the command name can hold spaces and brackets, so everything up to the
# last ")" is dropped first, after which the state is field 1 and the
# two times are fields 12 and 13.
proc_cpu_us() {
    local rest
    rest=$(sed 's/.*) //' "/proc/$1/stat")
    echo "$rest" | awk '{ print ($12 + $13) * 10000 }'
}

now_us() {
    echo $(($(date +%s%N) / 1000))
}

# The arithmetic the shell cannot do, since every figure here is a
# fraction. calc FORMAT EXPR prints EXPR in FORMAT; at_least A B exits
# zero when A is at least B.
calc() {
    awk -v fmt="$1" "BEGIN { printf fmt, ($2) }"
}

at_least() {
    awk -v a="$1" -v b="$2" 'BEGIN { exit !(a >= b) }'
}

# Reduce the window to the numbers the report needs. Each metrics line
# holds one interval of one session, and the whole process's CPU and
# resident size as they were when it was written, so the process figures
# are averaged over lines and the session figures are summed per
# session. Every per-session figure is that session's total over the
# window, not a per-event mean.
summarise_window() {
    awk "$read_fields"'
        {
            sid = session($0)
            if (sid == "") next
            lines[sid]++
            order[++seen] = sid
            cpu += num($0, "process cpu ")
            cpu_n++
            rss = num($0, "rss ")
            if (rss > rss_max) rss_max = rss
            clients = num($0, "clients ")
            if (clients_min == 0 || clients < clients_min) clients_min = clients
            if (clients > clients_max) clients_max = clients
            display[sid] += num($0, "display ")
            capture[sid] += num(after($0, "capture "), "(")
            encode[sid] += num(after($0, "encode "), "(")
            stream[sid] += num(after($0, "stream encode "), "(")
            drawn[sid] += draws($0)
            streamed[sid] += num($0, "stream frames ")
        }
        END {
            printf "cpu %.2f\n", cpu_n ? cpu / cpu_n : 0
            printf "rss %d\n", rss_max
            printf "clients_min %d\n", clients_min
            printf "clients_max %d\n", clients_max
            n = 0
            for (i = 1; i <= seen; i++) {
                sid = order[i]
                if (done[sid]++) continue
                n++
                # A bitrate is the mean of the interval bitrates; every
                # other per-session figure is the window total.
                kbps = display[sid] / lines[sid]
                printf "session %s %d %.0f %.0f %.0f %.0f %d %d\n", sid, lines[sid], kbps, \
                    capture[sid], encode[sid], stream[sid], drawn[sid], streamed[sid]
                kbps_total += kbps
                if (kbps_min == 0 || kbps < kbps_min) kbps_min = kbps
                if (kbps > kbps_max) kbps_max = kbps
                cap_total += capture[sid]
                enc_total += encode[sid]
                stream_total += stream[sid]
                if (drawn[sid] > 0 && streamed[sid] == 0) paths["draws"] = 1
                else if (streamed[sid] > 0 && drawn[sid] == 0) paths["stream"] = 1
                else paths["mixed"] = 1
            }
            printf "sessions %d\n", n
            printf "display_kbps %.0f\n", kbps_total
            printf "capture_total_ms %.0f\n", n ? cap_total / n : 0
            printf "encode_total_ms %.0f\n", n ? enc_total / n : 0
            printf "stream_encode_total_ms %.0f\n", n ? stream_total / n : 0
            # Computed first, not printed from an expression: awk reads
            # a bare ">" in a printf argument list as a redirection, and
            # would write a file called 0 instead of comparing.
            spread = kbps_min > 0 ? kbps_max / kbps_min : 0
            printf "spread %.2f\n", spread
            # One path name when every session agreed, otherwise the
            # names of all of them, which can never equal a mode.
            out = ""
            for (p in paths) out = out (out == "" ? "" : "+") p
            if (out == "") out = "none"
            printf "path %s\n", out
        }'
}

# One pass: N clients watching the same workload. Everything it starts
# is named after N, so one pass's logs are never read for another.
run_pass() {
    local n=$1 i
    local andris=andris-$n workload=video-$n
    # A client that cannot take H.264 never gets a stream, which is
    # what makes the draws mode deterministic.
    local no_h264=()
    if [ "$WORKLOAD" = draws ]; then
        no_h264=(--no-h264)
    fi
    log=$work/$andris.log
    say "--- pass with $n client(s) ---"

    start "$andris" env RUST_LOG=info NO_COLOR=1 "$ANDRIS" --platform x11 --display "$X_DISPLAY" \
        --listen "127.0.0.1:$PORT" --ticket-file "$ticket_file" --max-clients "$MAX_CLIENTS"
    wait_until "$ANDRIS_BOUND" "$andris" "andris listening on $PORT with --max-clients $MAX_CLIENTS" \
        grep -q "plain listener ready" "$log" || return 1

    # The workload, before the clients: it paints to its own schedule
    # from here until the pass ends, so every pass sees the same
    # desktop. Its window is the same size and seed every time.
    start "$workload" python3 -u "$here/e2e-video.py" --display "$X_DISPLAY" \
        --width "${VIDEO%x*}" --height "${VIDEO#*x}" --fps "$FPS"
    wait_until "$WORKLOAD_BOUND" "$workload" "the workload painting" \
        grep -qx 'READY' "$work/$workload.log" || return 1

    for ((i = 1; i <= n; i++)); do
        start "ryll-$n-$i" env NO_COLOR=1 PULSE_SERVER="$no_sound_server" "$RYLL" --headless \
            --file "$work/andris.vv" --control-socket "$work/ryll-$n-$i.sock" --verbose \
            ${no_h264[@]+"${no_h264[@]}"}
    done

    # The session count comes from andris, not from the processes: a
    # count that settles anywhere but N fails the pass.
    wait_until "$SESSIONS_BOUND" "$andris" "andris reporting $n live session(s)" \
        clients_settled "$n" || return 1
    wait_until "$SESSIONS_BOUND" "$andris" "a metrics line from each of the $n session(s)" \
        every_session_ticked "$n" || return 1
    # Then the path, so that no pass measures a session still choosing
    # an encoder.
    wait_until "$PATH_BOUND" "$andris" "all $n session(s) on the $WORKLOAD path" \
        on_path "$WORKLOAD" "$n" || return 1

    if [ "$WARMUP" -gt 0 ]; then
        say "warming up for ${WARMUP}s"
        sleep "$WARMUP"
        if ! alive "${pids[$andris]}"; then
            say "FAIL: andris exited during the warm-up"
            return 1
        fi
    fi

    window_first=$(metrics_count)
    local cpu_at_open wall_at_open
    cpu_at_open=$(proc_cpu_us "${pids[$andris]}")
    wall_at_open=$(now_us)
    say "measuring for ${WINDOW_SECONDS}s"
    wait_until "$((WINDOW_SECONDS + 3 * STATS_INTERVAL + 10))" "$andris" \
        "${WINDOW_TICKS} metrics intervals from each session" \
        window_full "$WINDOW_TICKS" "$n" || return 1
    local cpu_at_close wall_at_close
    cpu_at_close=$(proc_cpu_us "${pids[$andris]}")
    wall_at_close=$(now_us)
    window_lines >"$work/window-$n.txt"

    # The workload first: the window is closed, so quieting the desktop
    # changes no number, and it leaves the clients idle rather than mid
    # frame when they are interrupted.
    stop "$workload" TERM any || return 1
    for ((i = 1; i <= n; i++)); do
        stop "ryll-$n-$i" INT || return 1
    done
    stop "$andris" TERM || return 1

    if plain "$log" | grep ' ERROR ' >/dev/null; then
        say "FAIL: andris logged an ERROR in the pass with $n client(s)"
        return 1
    fi

    # Read the pass's numbers.
    local key value rest
    while read -r key value rest; do
        case "$key" in
            session) session_rows+=("$n $value $rest") ;;
            *) measured[$n:$key]=$value ;;
        esac
    done < <(summarise_window <"$work/window-$n.txt")

    if [ "${measured[$n:sessions]}" != "$n" ] \
        || [ "${measured[$n:clients_min]}" != "$n" ] || [ "${measured[$n:clients_max]}" != "$n" ]; then
        say "FAIL: the window held ${measured[$n:sessions]} session(s) reporting between \
${measured[$n:clients_min]} and ${measured[$n:clients_max]} live clients, not $n throughout"
        return 1
    fi

    # Comparability, which decides whether the pass is a data point at
    # all. Every session must have stayed on the mode's path, and they
    # must have done comparable amounts of work.
    if [ "${measured[$n:path]}" != "$WORKLOAD" ]; then
        say "FAIL: the sessions took the ${measured[$n:path]} path, not $WORKLOAD, so this pass \
cannot be compared with the others"
        return 1
    fi
    if ! at_least "$SPREAD_FACTOR" "${measured[$n:spread]}"; then
        say "FAIL: the busiest session used ${measured[$n:spread]}x the display bandwidth of the \
quietest, over $SPREAD_FACTOR, so the sessions were not doing the same work"
        return 1
    fi

    # The cross-check: andris's own CPU figure against this script's
    # reading of /proc for the same pid.
    local external reported=${measured[$n:cpu]} allowed apart
    external=$(calc '%.2f' "($cpu_at_close - $cpu_at_open) / ($wall_at_close - $wall_at_open) * 100")
    measured[$n:cpu_external]=$external
    allowed=$(calc '%.2f' "$CPU_TOLERANCE_POINTS > $external * $CPU_TOLERANCE_SHARE \
? $CPU_TOLERANCE_POINTS : $external * $CPU_TOLERANCE_SHARE")
    apart=$(calc '%.2f' "$reported > $external ? $reported - $external : $external - $reported")
    if ! at_least "$allowed" "$apart"; then
        say "FAIL: andris reported ${reported}% of a core and /proc says ${external}%, \
${apart} points apart, where ${allowed} is the most allowed"
        return 1
    fi
    say "andris reported ${reported}% of a core; /proc says ${external}%, within ${allowed} points"
    say "rss ${measured[$n:rss]} MB, display ${measured[$n:display_kbps]} kbit/s at a spread of \
${measured[$n:spread]}x, and a session spent ${measured[$n:capture_total_ms]} ms capturing, \
${measured[$n:encode_total_ms]} ms encoding draws and ${measured[$n:stream_encode_total_ms]} ms \
encoding stream frames"
}

# The report: three markdown tables and the shared-capture ceiling.
report() {
    local n field prev=''
    echo
    echo "### What each pass cost"
    echo
    echo "Workload $WORKLOAD, geometry $GEOMETRY, picture ${VIDEO} at ${FPS} fps," \
        "${WARMUP} s warm-up and then ${WINDOW_SECONDS} s measured" \
        "($WINDOW_TICKS metrics intervals a session), andris --max-clients $MAX_CLIENTS."
    echo
    echo "Every per-session figure is that session's whole total over the window, not a" \
        "per-event mean, and is the mean of those totals across the pass's sessions."
    echo
    echo "| clients | CPU (% of a core) | /proc says | RSS (MB) | display (kbit/s) |" \
        "display (MB in the window) | spread | capture a session (ms) |" \
        "encode a session (ms) | stream encode a session (ms) |"
    echo "|---|---|---|---|---|---|---|---|---|---|"
    for n in "${counts[@]}"; do
        printf '| %s | %s | %s | %s | %s | %s | %sx | %s | %s | %s |\n' \
            "$n" "${measured[$n:cpu]}" "${measured[$n:cpu_external]}" "${measured[$n:rss]}" \
            "${measured[$n:display_kbps]}" \
            "$(calc '%.1f' "${measured[$n:display_kbps]} * 1000 / 8 * $WINDOW_SECONDS / 1e6")" \
            "${measured[$n:spread]}" "${measured[$n:capture_total_ms]}" \
            "${measured[$n:encode_total_ms]}" "${measured[$n:stream_encode_total_ms]}"
    done

    echo
    echo "### Each session in each pass"
    echo
    echo "| clients | session | intervals | display (kbit/s) | capture (ms) | encode (ms) |" \
        "stream encode (ms) | draws | stream frames |"
    echo "|---|---|---|---|---|---|---|---|---|"
    local row
    for row in "${session_rows[@]}"; do
        # shellcheck disable=SC2086  # the row is eight numbers, split on purpose.
        printf '| %s | %s | %s | %s | %s | %s | %s | %s | %s |\n' $row
    done

    echo
    if [ "${#counts[@]}" -lt 2 ]; then
        echo "### The marginal cost of a client"
        echo
        echo "Not measured: that needs at least two client counts to" \
            "difference, and this run measured ${counts[*]}."
    else
    echo "### The marginal cost of a client"
    echo
    echo "| step | CPU (% of a core) | RSS (MB) | display (kbit/s) |"
    echo "|---|---|---|---|"
    for n in "${counts[@]}"; do
        if [ -n "$prev" ]; then
            printf '| %s -> %s |' "$prev" "$n"
            for field in cpu rss display_kbps; do
                printf ' %s |' "$(calc '%+.2f' "${measured[$n:$field]} \
- ${measured[$prev:$field]}")"
            done
            echo
        fi
        prev=$n
    done

    fi

    # The ceiling on a shared capture, at the largest pass: encode is
    # per session whatever happens, so the duplicated capture is the
    # whole of what sharing could remove.
    local top=${counts[-1]} ceiling
    ceiling=$(calc '%.2f' "($top - 1) * ${measured[$top:capture_total_ms]} / 1000 \
/ $WINDOW_SECONDS * 100")
    echo
    echo "### What a shared capture could save"
    echo
    if [ "$top" -lt 2 ]; then
        echo "Not measured: a shared capture saves nothing until a second" \
            "client duplicates the first one's capture, and the largest" \
            "pass in this run held one."
        return 0
    fi
    echo "At $top clients on the $WORKLOAD path, each session spent" \
        "${measured[$top:capture_total_ms]} ms capturing in ${WINDOW_SECONDS} s. A shared capture" \
        "would do that work once instead of $top times, so the most it could ever save is" \
        "($top - 1) x ${measured[$top:capture_total_ms]} ms, which is **${ceiling}% of a core**."
}

# The passes to run, checked before anything is started so that a
# mistyped count costs nothing.
IFS=, read -r -a counts <<<"$CLIENT_COUNTS"
for count in "${counts[@]}"; do
    if ! [ "$count" -ge 1 ] 2>/dev/null || [ "$count" -gt "$MAX_CLIENTS" ]; then
        say "FAIL: --clients must be counts between 1 and $MAX_CLIENTS; got '$count'"
        exit 1
    fi
done

# 1. The X server, on a display it chooses itself, and 2. the sound
# server with a null sink of its own; see scripts/e2e-lib.sh.
start_xvfb "$GEOMETRY" "$XVFB_BOUND"
start_pulse "$SINK" "$PULSE_BOUND"

# 3. The ticket and the .vv every client of every pass connects with.
# Each pass starts its own andris on the same port, so one .vv does.
make_ticket
write_vv "$work/andris.vv" "$PORT"

# 4. The passes, in the order given.
for count in "${counts[@]}"; do
    if ! run_pass "$count"; then
        say "FAIL: the pass with $count client(s) did not produce a measurement"
        exit 1
    fi
done

stop xvfb TERM any
stop pulse TERM

# 5. Every pass took the mode's path, or the comparability check above
# would have failed it, so the marginal table compares like with like.
# Checked again here rather than assumed: a marginal table over passes
# that measured different encoders is the one output of this script that
# would mislead without looking wrong.
for count in "${counts[@]}"; do
    if [ "${measured[$count:path]}" != "$WORKLOAD" ]; then
        say "FAIL: the pass with $count client(s) measured the ${measured[$count:path]} path, so \
there is no marginal cost to print"
        exit 1
    fi
done

report

passed=true
say "PASS"
