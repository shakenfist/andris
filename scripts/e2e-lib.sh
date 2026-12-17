#!/bin/bash
# Shared setup for the scripts that run andris against an Xvfb display
# with ryll's headless client: scripts/e2e.sh, scripts/client-cost.sh and
# scripts/desktop-cost.sh. Sourced, never run.
#
# A sourcing script must set, before sourcing:
#   TAG   the prefix say() puts on every line, without its brackets
#   work  a writable directory holding every log, socket and file the
#         run makes. It belongs under /tmp: `make e2e` runs these
#         scripts in the devcontainer against a read-only checkout, so
#         a directory beside the sources would not be writable
# and may set:
#   EXTRA_LOGS  an array of further log basenames under $work for
#               cleanup to dump on failure, beyond the logs of the
#               processes start() ran
#   STOP_BOUND  seconds stop() and fails_within() wait by default
#   E2E_LOGS    a directory every log is copied into at the end, pass
#               or fail
#
# Sourcing declares the process table, installs the EXIT trap that kills
# whatever is left and dumps the logs, and turns job control on:
# background jobs of a non-interactive shell ignore SIGINT, and ryll is
# stopped with it, so each job needs its own process group with default
# signal dispositions. Set `passed=true` before exiting zero, or the
# trap reports the run as failed.
#
# scripts/e2e-xrdp.sh and scripts/e2e-kerbside.sh each carry two of
# these helpers of their own and do not source this; converting them is
# follow-up work.

TAG=${TAG:?TAG must name the prefix this script puts on its output}
work=${work:?work must name a writable directory under /tmp}
STOP_BOUND=${STOP_BOUND:-15}

# The processes start() has run, by name, and the order they started in.
declare -A pids=()
names=()
# Set by the sourcing script just before it exits zero.
passed=false

say() {
    echo "[$TAG] $*"
}

# plain FILE: the file with any terminal colour stripped, so a match
# cannot be split by an escape code. Colour is off in every process
# here, but a log is read as if it were not.
plain() {
    sed 's/\x1b\[[0-9;]*m//g' "$1"
}

# True while the process is running. A zombie (exited but not yet reaped)
# counts as gone, which kill -0 alone would not.
alive() {
    local state
    state=$(sed 's/.*) //' "/proc/$1/stat" 2>/dev/null | cut -d' ' -f1) || return 1
    [ -n "$state" ] && [ "$state" != Z ]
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

# now_us: the wall clock, in microseconds.
now_us() {
    echo $(($(date +%s%N) / 1000))
}

# start NAME COMMAND...: run COMMAND in the background, its output to
# $work/NAME.log.
start() {
    local name=$1
    shift
    "$@" >"$work/$name.log" 2>&1 &
    pids[$name]=$!
    names+=("$name")
    say "started $name (pid ${pids[$name]})"
}

# wait_until BOUND NAME DESCRIPTION COMMAND...: poll COMMAND until it
# succeeds. Fails after BOUND seconds, or at once if process NAME exits.
wait_until() {
    local bound=$1 name=$2 what=$3
    shift 3
    local deadline=$((SECONDS + bound))
    until "$@" >/dev/null 2>&1; do
        if ! alive "${pids[$name]}"; then
            say "FAIL: $name exited while waiting for $what"
            return 1
        fi
        if [ "$SECONDS" -ge "$deadline" ]; then
            say "FAIL: timed out after ${bound}s waiting for $what"
            return 1
        fi
        sleep 0.1
    done
    # Again after the loop: a probe that succeeds on its first attempt
    # never reaches the check above, so a process that died before
    # something else answered for it would go unnoticed.
    if ! alive "${pids[$name]}"; then
        say "FAIL: $name exited by the time $what"
        return 1
    fi
    say "$what"
}

# stop NAME SIGNAL [any]: signal the process and wait for it, up to
# STOP_BOUND. Fails unless it exits 0, or with any status given `any`.
stop() {
    local name=$1 signal=$2 status=${3:-0} pid=${pids[$1]} rc=0
    kill "-$signal" "$pid"
    local deadline=$((SECONDS + STOP_BOUND))
    while alive "$pid"; do
        if [ "$SECONDS" -ge "$deadline" ]; then
            say "FAIL: $name did not exit within ${STOP_BOUND}s of SIG$signal"
            return 1
        fi
        sleep 0.1
    done
    wait "$pid" || rc=$?
    if [ "$status" != any ] && [ "$rc" -ne 0 ]; then
        say "FAIL: $name exited $rc after SIG$signal"
        return 1
    fi
    say "$name exited $rc after SIG$signal"
}

# fails_within NAME BOUND: wait up to BOUND seconds for process NAME to
# exit by itself, which it must do with status 1, as andris returning an
# error does. A crash or a signal gives another status.
fails_within() {
    local name=$1 bound=$2 pid=${pids[$1]} rc=0
    local deadline=$((SECONDS + bound))
    while alive "$pid"; do
        if [ "$SECONDS" -ge "$deadline" ]; then
            say "FAIL: $name did not exit within ${bound}s"
            return 1
        fi
        sleep 0.1
    done
    wait "$pid" || rc=$?
    if [ "$rc" -ne 1 ]; then
        say "FAIL: $name exited $rc, not 1"
        return 1
    fi
    say "$name exited $rc"
}

cleanup() {
    local name
    for name in "${names[@]}"; do
        if alive "${pids[$name]}"; then
            kill -KILL "${pids[$name]}" 2>/dev/null || true
        fi
        # Reaping here, with stderr closed, keeps the shell's "Killed"
        # notice out of the output.
        { wait "${pids[$name]}"; } 2>/dev/null || true
    done
    if [ -n "${E2E_LOGS:-}" ]; then
        cp "$work"/*.log "$E2E_LOGS"/ 2>/dev/null || true
    fi
    if ! $passed; then
        for name in "${names[@]}" ${EXTRA_LOGS[@]+"${EXTRA_LOGS[@]}"}; do
            if [ -f "$work/$name.log" ]; then
                echo "===== $name.log ====="
                cat "$work/$name.log"
            fi
        done
        say "FAILED"
    fi
    rm -rf "$work"
}
trap cleanup EXIT

set -m

# start_xvfb GEOMETRY BOUND: an X server of this run's own, and
# X_DISPLAY naming it.
#
# Xvfb chooses a free display and writes the number to -displayfd once
# it is listening, so this run learns its display from the server it
# started: naming a display and waiting for an answer proves only that
# something answers there, which on a busy host can be another X server,
# with another geometry, that this run would then type into through
# XTEST. Two runs on one host no longer collide either.
#
# Not being root, Xvfb cannot create /tmp/.X11-unix and says so with an
# "ERROR" in its log; it listens on the abstract socket instead, which
# every client here uses.
start_xvfb() {
    local geometry=$1 bound=$2
    exec 3>"$work/xvfb-display"
    start xvfb Xvfb -displayfd 3 -screen 0 "${geometry}x24" -nolisten tcp
    exec 3>&-
    wait_until "$bound" xvfb "Xvfb reported its display" display_reported
    X_DISPLAY=":$xvfb_display"
    wait_until "$bound" xvfb "Xvfb answering on $X_DISPLAY" xdpyinfo -display "$X_DISPLAY"
    # The screen it is serving must be the one this run asked for: the
    # resize tests assert against the geometry, and a display answering
    # at another size would fail them for the wrong reason. Written to a
    # file and grepped there, rather than piped into grep -q: under
    # pipefail, a grep that stops at its first match leaves xdpyinfo
    # killed by SIGPIPE, and the pipeline fails although the line was
    # found.
    # Run it in a condition, not bare: `set -e` would otherwise abort
    # here with none of the FAIL lines every other failure says, if the
    # server died between the wait above and this call.
    if ! xdpyinfo -display "$X_DISPLAY" >"$work/xdpyinfo.log"; then
        say "FAIL: $X_DISPLAY stopped answering before its screen was read"
        exit 1
    fi
    if ! grep -qE "dimensions: +${geometry} pixels" "$work/xdpyinfo.log"; then
        say "FAIL: $X_DISPLAY is not serving the ${geometry} screen this run started"
        exit 1
    fi
    say "the display is $X_DISPLAY, at $geometry"
}

# The display number Xvfb reported, read as a whole line, newline
# included: `read` fails without the delimiter, where a pattern match on
# the file's content would take the "9" of a half-written "90" for the
# display number, and the run would then wait on, and run against,
# whatever answers on :9. The number the run uses is the one that passed
# that check, not a second read of the file: wait_until runs its probe
# in the current shell, so the variable this assigns is the variable
# start_xvfb reads, and re-reading the file would validate a value and
# then discard it.
xvfb_display=
display_reported() {
    IFS= read -r xvfb_display <"$work/xvfb-display" || return 1
    [[ $xvfb_display =~ ^[0-9]+$ ]]
}

# start_pulse SINK BOUND: a sound server of this run's own, with
# PULSE_SERVER exported for every client from here on, and
# no_sound_server naming one that does not exist, for ryll.
#
# A PulseAudio daemon with no configuration (-n), whose one sink, a null
# sink at the rate andris captures at, is the default; PulseAudio's own
# default is 44.1 kHz. It wants a private (0700) runtime directory and a
# writable home, so it gets its own of each under $work. Its socket is
# anonymous, since only this container's processes can reach $work, and
# PULSE_SERVER names it for andris, pacat, pactl and the capture test.
# With PULSE_SERVER set, libpulse never spawns a daemon of its own.
#
# Ryll plays what it decodes through ALSA, whose default device here is
# PulseAudio's plugin. Given this PULSE_SERVER, ryll would play a tone
# back into the null sink, andris would capture it again, and the sound
# would never stop. So each ryll gets a server that does not exist, and
# decodes with no device, as on a host without sound.
start_pulse() {
    local sink=$1 bound=$2
    local pulse_runtime=$work/pulse-runtime pulse_home=$work/pulse-home
    mkdir -m 0700 "$pulse_runtime" "$pulse_home"
    start pulse env HOME="$pulse_home" XDG_RUNTIME_DIR="$pulse_runtime" pulseaudio -n --daemonize=no \
        --exit-idle-time=-1 --use-pid-file=no --log-target=stderr --realtime=no --high-priority=no \
        --disable-shm \
        --load="module-native-protocol-unix auth-anonymous=1 socket=$pulse_runtime/native" \
        --load="module-null-sink sink_name=$sink rate=48000"
    export PULSE_SERVER=unix:$pulse_runtime/native
    wait_until "$bound" pulse "PulseAudio answering" pactl info
    pactl set-default-sink "$sink"
    say "PulseAudio's default sink is $(pactl get-default-sink)"
    # shellcheck disable=SC2034  # read by the sourcing script, not here.
    no_sound_server=unix:$work/ryll-has-no-sound-server
}

# make_ticket: a random ticket in $ticket and a 0600 file holding it in
# $ticket_file, as andris requires.
make_ticket() {
    ticket=$(od -An -N12 -tx1 /dev/urandom | tr -d ' \n')
    ticket_file=$work/ticket
    (umask 077 && printf '%s\n' "$ticket" >"$ticket_file")
}

# write_vv FILE PORT: a .vv file for 127.0.0.1:PORT with $ticket as the
# password, 0600. A password needs one: ryll's --direct has no password
# option.
write_vv() {
    (umask 077 && printf '[virt-viewer]\ntype=spice\nhost=127.0.0.1\nport=%s\npassword=%s\n' \
        "$2" "$ticket" >"$1")
}

# last_session_end [LOG]: the newest session-end metrics line in
# andris's log, $work/andris.log unless another is named.
last_session_end() {
    plain "${1:-$work/andris.log}" | grep 'session ends after' | tail -n1
}
