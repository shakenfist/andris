#!/bin/bash
# The end-to-end test: andris exporting an Xvfb display, driven by ryll's
# headless client through its control socket. `make e2e` runs this inside
# the devcontainer with no network and a read-only checkout, so everything
# it writes (ticket, .vv, logs, the control socket) goes in a directory
# under /tmp.
#
# It starts Xvfb and first runs the X11 backend's own tests against its bare
# root window (andris/tests/x11.rs, through cargo test, which the Makefile
# has already built): damage from a drawing, the drawing captured through
# MIT-SHM and through GetImage, resizes through RandR, which leave the
# display at its starting size, and the clipboard both ways, with xclip,
# which leaves CLIPBOARD with no owner.
#
# It also starts a PulseAudio daemon of its own, unprivileged, whose only
# sink, and so its default, is a 48 kHz null sink, and exports PULSE_SERVER
# naming its socket, so that andris, pacat and pactl reach it and nothing
# else. With it up, the PulseAudio capture's own test runs
# (andris/tests/pulse.rs, which plays tones into that sink), before andris
# starts. The daemon is stopped last.
#
# It then starts, in order: scripts/e2e-keylogger.py, a full-screen window
# of a known colour that prints each key's keysym name; andris against that
# display, reporting which capture method andris chose; and ryll --headless
# against andris, through a .vv file because a password needs one.
# scripts/e2e-drive.py then asserts over ryll's control socket that a
# frame of the window arrived, that two keys reached it, that an idle
# desktop is silent for two seconds once it has settled, that a small
# change arrives as few draws, that clipboard text crosses both ways
# through andris's agent, small, over one agent chunk and over the INCR
# threshold, that a resize from ryll within Xvfb's -screen size is applied
# while one above it is refused, logged once, and that a moving picture
# from scripts/e2e-video.py becomes one H.264 stream that decodes, ends
# when the picture stops, and leaves the area exact, and that a tone played
# into the null sink reaches ryll as one Opus stream that decodes and stops
# once the tone ends. This script then checks ryll's log for all five
# channels, since nothing else uses the cursor channel, and stops ryll with
# SIGINT; the session-end metrics line must count the stream, the audio
# frames, and one audio start and stop.
#
# A second ryll, started with --no-h264, then sees the same picture: the
# driver checks that no stream is created, and once that ryll is stopped,
# andris's session-end line for its session must count JPEG draws and no
# stream. A second andris, run with --no-audio on another port, must then
# give a third ryll no playback channel. Then andris is stopped with
# SIGTERM, as systemd stops it; the rylls and andrises must exit 0, and
# andris's log must say SIGTERM stopped it.
#
# Last, another andris is started against the same display, and Xvfb is
# killed under it. That andris must exit 1 within GONE_BOUND seconds,
# saying in its log that the desktop has gone and why.
#
# It fails if any step fails or times out, if any process exits before it
# is stopped, if either andris serving a session logged an ERROR, or if
# andris could not capture sound. On failure it prints every log.
#
# With E2E_VIA=kerbside, scripts/e2e-kerbside.sh runs it in the network
# namespace of kerbside's container, and ryll reaches andris through
# kerbside's proxy. Then andris listens on PORT with the lane's ticket
# file, and ryll is handed the lane's .vv, which kerbside minted, rather
# than one written here. The driver runs only the checks that cross every
# channel (frame, keys, clipboard, the H.264 stream and the tone), and the
# five channels and the first session's metrics are checked as before.
# The backend's own tests, the second ryll, the --no-audio andris and the
# Xvfb kill are skipped: they test andris, not the proxy, and the direct
# run covers them.
#
# Environment:
#   RYLL        the ryll binary, built by `make ryll-headless` (required)
#   ANDRIS      the andris binary (default target/debug/andris)
#   CARGO       the cargo that runs the X11 backend's test (default cargo)
#   PORT        the port andris listens on, on 127.0.0.1 (default 5930)
#   E2E_VIA     `kerbside` for the run through kerbside; unset otherwise
#   E2E_VV      with E2E_VIA=kerbside, the .vv ryll connects with
#               (required). It sets delete-this-file=1, so ryll removes
#               it, and its directory must be writable
#   E2E_TICKET  with E2E_VIA=kerbside, andris's ticket file, 0600, which
#               kerbside presents to andris (required)
#   E2E_LOGS    if set, a directory every log is copied into at the end,
#               pass or fail

set -euo pipefail

RYLL=${RYLL:?RYLL must name the ryll binary; run this through make e2e}
ANDRIS=${ANDRIS:-target/debug/andris}
CARGO=${CARGO:-cargo}
# X_DISPLAY is not set here: Xvfb chooses the display and reports it
# (step 1), so that every client below is pointed at the server this
# run started.
GEOMETRY=1024x768
PORT=${PORT:-5930}
VIA=${E2E_VIA:-direct}
case "$VIA" in
    direct) ;;
    kerbside)
        E2E_VV=${E2E_VV:?E2E_VV must name the .vv kerbside minted; run this through make e2e-kerbside}
        E2E_TICKET=${E2E_TICKET:?E2E_TICKET must name the lane ticket; run this through make e2e-kerbside}
        ;;
    *)
        echo "[e2e] E2E_VIA must be kerbside, or unset; got '$VIA'" >&2
        exit 1
        ;;
esac
# The port of the andris run with --no-audio, alongside the first.
NO_AUDIO_PORT=5931
# The null sink the PulseAudio daemon plays into, at the rate andris
# captures at. PulseAudio's default is 44.1 kHz.
SINK=e2e
# The fewest audio frames andris must count for the driver's tone, which
# is 500 frames of 10 ms: as many as the driver needs ryll to decode.
AUDIO_FRAMES=400

# Bounds, in seconds, on each wait.
XVFB_BOUND=10
PULSE_BOUND=10
KEYLOGGER_BOUND=10
ANDRIS_BOUND=10
STOP_BOUND=15
GONE_BOUND=10

here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d /tmp/e2e.XXXXXX)
sock=$work/ryll.sock

# scripts/e2e-lib.sh holds the helpers and the setup this shares with
# scripts/client-cost.sh: say, start, stop, wait_until, the Xvfb, the
# sound server, the ticket and the .vv, and the EXIT trap. EXTRA_LOGS
# names the logs no process of this script's own writes, which cleanup
# dumps on failure beside the processes' own: the two cargo tests, the
# three driver runs, and the picture and tone players the drivers start.
TAG=e2e
EXTRA_LOGS=(x11-test pulse-test drive drive-no-h264 drive-no-audio video video-no-h264 tone)
# shellcheck source=scripts/e2e-lib.sh
. "$here/e2e-lib.sh"

say "$("$RYLL" --version 2>&1 | head -n1 || true); $("$ANDRIS" --version 2>&1 | head -n1 || true)"

# 1. The X server, on a display it chooses itself; see start_xvfb.
start_xvfb "$GEOMETRY" "$XVFB_BOUND"

# 2. The X11 backend's test, while nothing else draws on the display. It
# tests andris's backend, not the proxy, so the run through kerbside skips
# it, as it does the capture's test below.
if [ "$VIA" = direct ]; then
    say "running the X11 backend's test"
    if ! ANDRIS_TEST_REQUIRED=1 ANDRIS_TEST_DISPLAY=$X_DISPLAY "$CARGO" test --frozen \
        --quiet --test x11 >"$work/x11-test.log" 2>&1; then
        say "FAIL: the X11 backend's test failed"
        exit 1
    fi
    say "the X11 backend's test passed"
fi

# 3. The sound server, unprivileged, with a null sink of its own as the
# default, and a sound server for ryll that does not exist; see
# start_pulse.
start_pulse "$SINK" "$PULSE_BOUND"

# The PulseAudio capture's test (andris/tests/pulse.rs), which plays
# tones into the default sink, so before anything else listens to it.
if [ "$VIA" = direct ]; then
    say "running the PulseAudio capture's test"
    if ! ANDRIS_TEST_REQUIRED=1 ANDRIS_TEST_PULSE=1 "$CARGO" test --frozen --quiet \
        --test pulse >"$work/pulse-test.log" 2>&1; then
        say "FAIL: the PulseAudio capture's test failed"
        exit 1
    fi
    say "the PulseAudio capture's test passed"
fi

# 4. The window that keys are typed into.
start keylogger python3 -u "$here/e2e-keylogger.py" --display "$X_DISPLAY"
wait_until "$KEYLOGGER_BOUND" keylogger "keylogger mapped" grep -qx READY "$work/keylogger.log"

# 5. The ticket, 0600 as andris requires. Through kerbside it is the
# lane's, which kerbside's sources.yaml also holds.
if [ "$VIA" = kerbside ]; then
    ticket_file=$E2E_TICKET
else
    make_ticket
fi

# 6. Andris. The display channel logs at debug, for the stream reports
# and bitrate changes the driver summarises.
start andris env RUST_LOG=info,andris::server::display=debug NO_COLOR=1 "$ANDRIS" --platform x11 \
    --display "$X_DISPLAY" \
    --listen "127.0.0.1:$PORT" --ticket-file "$ticket_file"
wait_until "$ANDRIS_BOUND" andris "andris listening on $PORT" grep -q "plain listener ready" "$work/andris.log"
say "andris is $(sed 's/\x1b\[[0-9;]*m//g' "$work/andris.log" | grep -o 'capturing the screen with [A-Za-z-]*' | head -n1 || true)"

# 7. Ryll, headless. The password needs a .vv file: --direct has no
# password option. Through kerbside, the .vv is the one kerbside minted,
# which sends ryll to kerbside's TLS port with kerbside's token.
if [ "$VIA" = kerbside ]; then
    vv=$E2E_VV
    drive_mode=(--kerbside)
else
    vv=$work/andris.vv
    drive_mode=()
    write_vv "$vv" "$PORT"
fi
start ryll env NO_COLOR=1 PULSE_SERVER="$no_sound_server" "$RYLL" --headless --file "$vv" \
    --control-socket "$sock" --verbose

# 8. The assertions. The driver bounds its own waits, and gives up early
# if a process it depends on exits.
rc=0
python3 "$here/e2e-drive.py" --socket "$sock" --keylog "$work/keylogger.log" --display "$X_DISPLAY" \
    --andris-log "$work/andris.log" --ryll-log "$work/ryll.log" --work "$work" "${drive_mode[@]}" \
    --watch "andris=${pids[andris]}" --watch "ryll=${pids[ryll]}" --watch "keylogger=${pids[keylogger]}" \
    >"$work/drive.log" 2>&1 || rc=$?
cat "$work/drive.log"
if [ "$rc" -ne 0 ]; then
    say "FAIL: the driver exited $rc"
    exit 1
fi

# The log checks below send grep's output to /dev/null rather than
# using -q: grep -q exits at the first match, which can kill sed with
# SIGPIPE on a long log, and pipefail would turn that into a failure.

# Ryll opened every channel andris offers. The control socket has no
# per-channel status, so ryll's log is the oracle: SpiceClient's
# connect_channel logs "<channel>: connected successfully" once the
# ticket is accepted. Nothing above uses the cursor channel.
for channel in main display inputs cursor playback; do
    if ! sed 's/\x1b\[[0-9;]*m//g' "$work/ryll.log" | grep " INFO $channel: connected successfully\$" >/dev/null; then
        say "FAIL: ryll never connected the $channel channel"
        exit 1
    fi
done
say "ryll connected the main, display, inputs, cursor and playback channels"

# Nothing may have exited before it was asked to.
for name in "${names[@]}"; do
    if ! alive "${pids[$name]}"; then
        say "FAIL: $name exited early"
        exit 1
    fi
done

# 9. Stop ryll, which ends its session. Its metrics must count the
# stream the driver saw, and the tone: one audio start and stop, and at
# least as many audio frames as the driver needed ryll to decode.
stop ryll INT
wait_until "$STOP_BOUND" andris "the first session's metrics line" \
    sh -c "sed 's/\x1b\[[0-9;]*m//g' '$work/andris.log' | grep -c 'session ends after' | grep -qx 1"
line=$(last_session_end)
if ! echo "$line" | grep 'streams created=1 destroyed=1,' >/dev/null; then
    say "FAIL: the first session's metrics do not count one stream created and destroyed: $line"
    exit 1
fi
audio_frames=$(echo "$line" | sed -n 's/.*audio frames \([0-9]*\) at .*/\1/p')
# The audio counters are matched up to the comma that follows them, not
# to the end of the summary: they are no longer its last fields, and the
# separator is what keeps `stops=10` from passing for `stops=1`.
if [ "${audio_frames:-0}" -lt "$AUDIO_FRAMES" ] || ! echo "$line" | grep 'audio starts=1 stops=1,' >/dev/null; then
    say "FAIL: the first session's metrics do not count $AUDIO_FRAMES audio frames and one start and stop: $line"
    exit 1
fi
say "the first session's metrics: ${line#*: }"

# Through kerbside, the rest tests andris rather than the proxy: stop
# andris as systemd does, and check its log, then stop the X server and
# the sound server.
if [ "$VIA" = kerbside ]; then
    stop andris TERM
    stop keylogger TERM any
    if sed 's/\x1b\[[0-9;]*m//g' "$work/andris.log" | grep ' ERROR ' >/dev/null; then
        say "FAIL: andris logged an ERROR"
        exit 1
    fi
    if sed 's/\x1b\[[0-9;]*m//g' "$work/andris.log" \
        | grep 'audio capture could not start\|cannot capture sound' >/dev/null; then
        say "FAIL: andris could not capture sound"
        exit 1
    fi
    if ! sed 's/\x1b\[[0-9;]*m//g' "$work/andris.log" | grep 'SIGTERM: shutting down' >/dev/null; then
        say "FAIL: andris never logged that SIGTERM stopped it"
        exit 1
    fi
    say "andris logged no ERROR, captured sound, and logged that SIGTERM stopped it"
    stop xvfb TERM any
    stop pulse TERM
    passed=true
    say "PASS"
    exit 0
fi

# 10. A ryll without H.264, and the same picture: no stream, JPEG draws.
start ryll-no-h264 env NO_COLOR=1 PULSE_SERVER="$no_sound_server" "$RYLL" --headless \
    --file "$work/andris.vv" --control-socket "$work/ryll-no-h264.sock" --verbose --no-h264
rc=0
python3 "$here/e2e-drive.py" --socket "$work/ryll-no-h264.sock" --display "$X_DISPLAY" \
    --andris-log "$work/andris.log" --ryll-log "$work/ryll-no-h264.log" --work "$work" --no-stream \
    --watch "andris=${pids[andris]}" --watch "ryll-no-h264=${pids[ryll-no-h264]}" \
    >"$work/drive-no-h264.log" 2>&1 || rc=$?
cat "$work/drive-no-h264.log"
if [ "$rc" -ne 0 ]; then
    say "FAIL: the --no-h264 driver exited $rc"
    exit 1
fi
stop ryll-no-h264 INT
wait_until "$STOP_BOUND" andris "the second session's metrics line" \
    sh -c "sed 's/\x1b\[[0-9;]*m//g' '$work/andris.log' | grep -c 'session ends after' | grep -qx 2"
line=$(last_session_end)
if ! echo "$line" | grep 'streams created=0 ' >/dev/null || ! echo "$line" | grep 'jpeg=[1-9]' >/dev/null; then
    say "FAIL: the --no-h264 session's metrics do not show JPEG draws and no stream: $line"
    exit 1
fi
say "the --no-h264 session's metrics: ${line#*: }"

# 10b. Two clients at once, against the first andris, which runs the
# shipped default of three and so admits both. Each client has a control
# socket of its own, and a driver of its own, run at the same time.
#
# The metrics lines are matched on the one field each assertion needs
# and what follows it: a periodic line has `clients N` and then at most
# a session=ID field, and a session's last line has `clients N; M kB
# written in all` before the fields that name the session. Fields have
# been appended to both before, so nothing else on either is relied on.
count_session_ends() {
    plain "$work/andris.log" | grep -c 'session ends after'
}
session_ends_are() {
    [ "$(count_session_ends)" -eq "$1" ]
}
two_clients_live() {
    plain "$work/andris.log" | grep 'metrics: ' | grep -E 'clients 2( |$)'
}
# shared_driver NAME CLIENT PHASE: start a driver for one of the two
# clients, which prints its checks to $work/NAME.log.
shared_driver() {
    local name=$1 client=$2 phase=$3
    start "$name" python3 "$here/e2e-drive.py" --socket "$work/ryll-$client.sock" --display "$X_DISPLAY" \
        --andris-log "$work/andris.log" --ryll-log "$work/ryll-$client.log" --work "$work" --shared "$phase" \
        --watch "andris=${pids[andris]}" --watch "ryll-$client=${pids[ryll-$client]}"
}
# driver_passed NAME: wait for the driver to exit, show what it said, and
# fail the run unless it exited zero.
driver_passed() {
    local name=$1 rc=0
    wait "${pids[$name]}" || rc=$?
    cat "$work/$name.log"
    if [ "$rc" -ne 0 ]; then
        say "FAIL: the $name driver exited $rc"
        exit 1
    fi
}

start ryll-a env NO_COLOR=1 PULSE_SERVER="$no_sound_server" "$RYLL" --headless --file "$work/andris.vv" \
    --control-socket "$work/ryll-a.sock" --verbose
start ryll-b env NO_COLOR=1 PULSE_SERVER="$no_sound_server" "$RYLL" --headless --file "$work/andris.vv" \
    --control-socket "$work/ryll-b.sock" --verbose
shared_driver drive-shared-a a frames
shared_driver drive-shared-b b frames
driver_passed drive-shared-a
driver_passed drive-shared-b
say "both clients received frames"

# Both sessions are live, from andris's own count: a periodic line that
# says so. Two processes existing proves nothing: a second client that
# replaced the first would leave one session.
wait_until "$STOP_BOUND" andris "a metrics line with two clients live" two_clients_live
if [ "$(count_session_ends)" -ne 2 ]; then
    say "FAIL: a session ended while two clients were meant to be live"
    exit 1
fi

# The desktop is shared, so a resize is refused, and the client that
# asked is told why; the other is not.
shared_driver drive-shared-resize a resize
driver_passed drive-shared-resize
if [ "$(plain "$work/ryll-a.log" | grep -c 'main: server notify (warn): .*size is fixed')" -ne 1 ]; then
    say "FAIL: the client that asked for a resize was not told once that the size is fixed"
    exit 1
fi
if plain "$work/ryll-b.log" | grep 'main: server notify (warn)' >/dev/null; then
    say "FAIL: the client that asked for nothing was told something"
    exit 1
fi
if [ "$(plain "$work/andris.log" | grep -c 'clients hold the desktop, so it keeps its size')" -ne 1 ]; then
    say "FAIL: andris did not log one refusal of a resize on a shared desktop"
    exit 1
fi
if ! xdpyinfo -display "$X_DISPLAY" | grep -E "dimensions: +${GEOMETRY} pixels" >/dev/null; then
    say "FAIL: the desktop changed size while two clients held it"
    exit 1
fi
say "the resize was refused, only its client was told, and the desktop kept its ${GEOMETRY} size"

# The first client leaves. Its last line counts itself, so it says two
# were live when it went.
stop ryll-a INT
wait_until "$STOP_BOUND" andris "the first of the two clients' metrics line" \
    session_ends_are 3
line=$(last_session_end)
if ! echo "$line" | grep 'clients 2; [0-9]* kB written in all' >/dev/null; then
    say "FAIL: the session that ended first did not see two clients live: $line"
    exit 1
fi
say "the first of the two clients ended with two live: ${line#*: }"

# The second keeps its session, and goes on receiving frames: the toggled
# square changes on its surface, which only a frame sent since the key
# was pressed can do.
shared_driver drive-shared-toggle b toggle
driver_passed drive-shared-toggle
if [ "$(count_session_ends)" -ne 3 ]; then
    say "FAIL: the second client's session ended when the first left"
    exit 1
fi
stop ryll-b INT
wait_until "$STOP_BOUND" andris "the second of the two clients' metrics line" \
    session_ends_are 4
line=$(last_session_end)
if ! echo "$line" | grep 'clients 1; [0-9]* kB written in all' >/dev/null; then
    say "FAIL: the session that ended last did not see itself alone: $line"
    exit 1
fi
if plain "$work/andris.log" | grep 'session ends after' | tail -n2 | grep 'replaced_by' >/dev/null; then
    say "FAIL: one of the two clients' sessions was replaced rather than ending"
    exit 1
fi
say "the second of the two clients ended alone: ${line#*: }"

# 11. An andris without audio, alongside the first on another port: a
# ryll connected to it gets no playback channel. The driver checks ryll's
# stats, and ryll's log must show none offered and none linked.
start andris-no-audio env RUST_LOG=info NO_COLOR=1 "$ANDRIS" --platform x11 --display "$X_DISPLAY" \
    --listen "127.0.0.1:$NO_AUDIO_PORT" --ticket-file "$work/ticket" --no-audio
wait_until "$ANDRIS_BOUND" andris-no-audio "andris --no-audio listening on $NO_AUDIO_PORT" \
    grep -q "plain listener ready" "$work/andris-no-audio.log"
write_vv "$work/andris-no-audio.vv" "$NO_AUDIO_PORT"
start ryll-no-audio env NO_COLOR=1 PULSE_SERVER="$no_sound_server" "$RYLL" --headless \
    --file "$work/andris-no-audio.vv" --control-socket "$work/ryll-no-audio.sock" --verbose
rc=0
python3 "$here/e2e-drive.py" --socket "$work/ryll-no-audio.sock" --display "$X_DISPLAY" \
    --andris-log "$work/andris-no-audio.log" --ryll-log "$work/ryll-no-audio.log" --work "$work" --no-audio \
    --watch "andris-no-audio=${pids[andris-no-audio]}" --watch "ryll-no-audio=${pids[ryll-no-audio]}" \
    >"$work/drive-no-audio.log" 2>&1 || rc=$?
cat "$work/drive-no-audio.log"
if [ "$rc" -ne 0 ]; then
    say "FAIL: the --no-audio driver exited $rc"
    exit 1
fi
# Ryll's debug lines list the channels andris offers, as "channel:
# playback (type=5, id=0)" for playback; the display's line shows that
# the list was logged.
if ! sed 's/\x1b\[[0-9;]*m//g' "$work/ryll-no-audio.log" | grep 'channel: display (type=2' >/dev/null; then
    say "FAIL: ryll's log does not list the channels andris --no-audio offered"
    exit 1
fi
if sed 's/\x1b\[[0-9;]*m//g' "$work/ryll-no-audio.log" \
    | grep 'channel: playback (type=5\|playback: connected successfully' >/dev/null; then
    say "FAIL: andris --no-audio offered ryll a playback channel, or ryll linked one"
    exit 1
fi
say "andris --no-audio offered ryll no playback channel, and ryll linked none"
stop ryll-no-audio INT
stop andris-no-audio TERM

# 12. Stop the rest but Xvfb and the sound server. Andris is stopped as
# systemd stops a unit, with SIGTERM.
stop andris TERM
stop keylogger TERM any

# 13. Neither andris may have logged an error. Colour is off, but strip
# any escape codes anyway so the match cannot be split by one. With the
# sound server up, the first must also have captured sound in every
# session: andris warns each time a client links the playback channel
# and it cannot.
for name in andris andris-no-audio; do
    if sed 's/\x1b\[[0-9;]*m//g' "$work/$name.log" | grep ' ERROR ' >/dev/null; then
        say "FAIL: $name logged an ERROR"
        exit 1
    fi
done
if sed 's/\x1b\[[0-9;]*m//g' "$work/andris.log" \
    | grep 'audio capture could not start\|cannot capture sound' >/dev/null; then
    say "FAIL: andris could not capture sound"
    exit 1
fi

# 14. Ending a session, which stopping each ryll did, logs the metrics.
if ! sed 's/\x1b\[[0-9;]*m//g' "$work/andris.log" | grep 'session ends after .*kB written in all' >/dev/null; then
    say "FAIL: andris never logged the session-end metrics line"
    exit 1
fi
say "andris logged the session-end metrics line"

if ! sed 's/\x1b\[[0-9;]*m//g' "$work/andris.log" | grep 'SIGTERM: shutting down' >/dev/null; then
    say "FAIL: andris never logged that SIGTERM stopped it"
    exit 1
fi
say "andris logged that SIGTERM stopped it"

# 15. The desktop going away: another andris on the same display, and
# Xvfb killed under it.
start andris-gone env RUST_LOG=info NO_COLOR=1 "$ANDRIS" --platform x11 --display "$X_DISPLAY" \
    --listen "127.0.0.1:$PORT" --ticket-file "$work/ticket"
wait_until "$ANDRIS_BOUND" andris-gone "second andris listening on $PORT" \
    grep -q "plain listener ready" "$work/andris-gone.log"
killed=$(date +%s%N)
stop xvfb TERM any
fails_within andris-gone "$GONE_BOUND"
say "andris exited $(( ($(date +%s%N) - killed) / 1000000 ))ms after Xvfb was told to stop"
if ! sed 's/\x1b\[[0-9;]*m//g' "$work/andris-gone.log" \
    | grep 'the desktop has gone.*lost its connection to the X display' >/dev/null; then
    say "FAIL: andris did not log that the desktop had gone, and why"
    exit 1
fi
say "andris logged that the desktop had gone, and why"

# 16. The sound server, last, which exits 0 on SIGTERM.
stop pulse TERM

passed=true
say "PASS"
