#!/bin/bash
# Run the Wayland spike's measurements against the console GNOME session this
# script is launched from, and write one report.
#
# Usage: scripts/wayland-spike/console.sh [replay]
#
# Run it from a terminal inside a GNOME Wayland session logged in at seat0, not
# over RDP or SSH. With no argument it runs persist, capture (--source monitor),
# cursor and clipboard, in that order. 'replay' runs persist alone, after saying whether the
# stored restore token survived: a missing file and a refused token differ.
#
# The report goes under $XDG_STATE_HOME/wayland-spike/console/ (or the same
# under $HOME/.local/state), never the checkout. One measurement failing does
# not stop the next: RequestClipboard answering 'Invalid state' is expected and
# must not cost the damage numbers.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SPIKE="$SCRIPT_DIR/wayland-spike"

MODE="${1:-all}"
if [[ "$MODE" != all && "$MODE" != replay ]]; then
    echo "usage: $0 [replay]" >&2
    exit 2
fi

# Seconds one measurement may run before it is killed. Killing a run between
# the portal consuming a replayed token and the session closing loses the
# stored grant, so this is a ceiling for a hang, not a pace: the consent dialog
# is waited on without a limit of the binary's own, and a person answering it
# must never be what trips this.
RUN_CEILING="${RUN_CEILING:-1800}"

# Seconds the clipboard measurement waits for somebody else to own the
# selection. Zero skips the inward half, which needs a person to copy something
# while it waits and so cannot be left alone. Set it and copy text in another
# application when that half is the question.
CLIPBOARD_INBOUND_SECONDS="${CLIPBOARD_INBOUND_SECONDS:-0}"

# Seconds the cursor measurement waits for a cursor image. One arrives only
# when the shape changes, so somebody has to move the pointer.
CURSOR_TIMEOUT_SECONDS="${CURSOR_TIMEOUT_SECONDS:-90}"

fail() {
    echo "error: $*" >&2
    exit 1
}

# --- Is this the session the measurement is about? ---------------------------
#
# Each check names what it found. An X11 session must fail here, in seconds,
# rather than after a measurement that was never going to mean anything.

preflight() {
    local found="XDG_SESSION_TYPE='${XDG_SESSION_TYPE:-}' WAYLAND_DISPLAY='${WAYLAND_DISPLAY:-}' DISPLAY='${DISPLAY:-}'"

    if [[ "${XDG_SESSION_TYPE:-}" != wayland ]]; then
        fail "not in a Wayland session ($found). Log out and choose 'GNOME' (not 'GNOME on Xorg', not Xfce) at the login screen on the physical monitor."
    fi
    if [[ -z "${WAYLAND_DISPLAY:-}" ]]; then
        fail "WAYLAND_DISPLAY is unset ($found), so this shell is not inside a Wayland compositor's session."
    fi
    local runtime="${XDG_RUNTIME_DIR:-}"
    if [[ -z "$runtime" ]]; then
        fail "XDG_RUNTIME_DIR is unset: there is nowhere to find the compositor's or PipeWire's socket."
    fi
    local socket="$WAYLAND_DISPLAY"
    [[ "$socket" == /* ]] || socket="$runtime/$socket"
    if [[ ! -S "$socket" ]]; then
        fail "WAYLAND_DISPLAY names '$socket', which is not a socket: this shell inherited a stale session's environment ($found)."
    fi

    # What a seat0 login is, as logind knows it. XDG_SESSION_ID is set by the
    # login, so its absence means this shell was not started from one.
    if [[ "${CONSOLE_SKIP_SEAT_CHECK:-}" == 1 ]]; then
        echo "warning: CONSOLE_SKIP_SEAT_CHECK=1, so the session is not required to be on seat0" >&2
    else
        local sid="${XDG_SESSION_ID:-}"
        if [[ -z "$sid" ]]; then
            fail "XDG_SESSION_ID is unset, so logind cannot say which seat this is ($found). Run from a terminal opened inside the console session itself."
        fi
        local seat remote stype
        seat="$(loginctl show-session "$sid" -p Seat --value 2>/dev/null || true)"
        remote="$(loginctl show-session "$sid" -p Remote --value 2>/dev/null || true)"
        stype="$(loginctl show-session "$sid" -p Type --value 2>/dev/null || true)"
        if [[ "$seat" != seat0 || "$remote" != no ]]; then
            fail "session $sid is on seat '${seat:-none}' with Remote='${remote:-?}' and Type='${stype:-?}'; a physical monitor needs seat0 and Remote=no, which is a login at the machine's own screen, not RDP or SSH."
        fi
        if [[ "$stype" != wayland ]]; then
            fail "logind says session $sid is Type='$stype', not wayland."
        fi
    fi

    # A compositor of this session must own the Mutter name on the bus the
    # portal will use. systemd --user is per user, so the xrdp desktop's bus and
    # the console's are the same bus; only a gnome-shell that is actually
    # running makes the name owned.
    if [[ -z "${DBUS_SESSION_BUS_ADDRESS:-}" ]]; then
        fail "DBUS_SESSION_BUS_ADDRESS is unset: the portal is reached over the session bus."
    fi
    if ! busctl --user status org.gnome.Mutter.ScreenCast >/dev/null 2>&1; then
        fail "nothing on $DBUS_SESSION_BUS_ADDRESS owns org.gnome.Mutter.ScreenCast: no gnome-shell is running in this user's session."
    fi

    # The portal frontend decides at its own start which interfaces to export,
    # and it has been running since before this login. If it exports neither,
    # every subcommand would fail the same way later; say so now.
    local exported missing=()
    exported="$(busctl --user introspect org.freedesktop.portal.Desktop /org/freedesktop/portal/desktop 2>&1 || true)"
    for iface in ScreenCast RemoteDesktop; do
        if ! grep -q "org.freedesktop.portal.$iface" <<<"$exported"; then
            missing+=("$iface")
        fi
    done
    if ((${#missing[@]} > 0)); then
        fail "the running xdg-desktop-portal does not export: ${missing[*]}. It was started before this GNOME session existed and has not picked up its backend. Run 'systemctl --user restart xdg-desktop-portal', then this script again. (That also restarts the portal for the Xfce/RDP desktop, which does not matter unless it has a dialog open.)"
    fi

    [[ -x "$SPIKE" ]] || fail "$SPIKE is missing or not executable: run scripts/wayland-spike/build.sh first."
}

preflight

# --- Where things go ---------------------------------------------------------

STATE_BASE="${XDG_STATE_HOME:-${HOME:?HOME is unset}/.local/state}/wayland-spike"
TOKEN_PATH="$STATE_BASE/restore-token"
OUT_DIR="$STATE_BASE/console"
STAMP="$(date +%Y%m%dT%H%M%S)"
REPORT="$OUT_DIR/console-$STAMP.report.txt"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/wayland-spike-console.XXXXXX")"
mkdir -p "$OUT_DIR"
chmod 700 "$STATE_BASE" "$OUT_DIR" 2>/dev/null || true
umask 077
START_TS="$(date '+%Y-%m-%d %H:%M:%S')"

STIMULUS_PID=""
cleanup() {
    if [[ -n "$STIMULUS_PID" ]]; then
        kill "$STIMULUS_PID" 2>/dev/null || true
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT

section() {
    {
        echo
        echo "## $1"
        echo
    } >>"$REPORT"
}

STEPS=()
RESULTS=()

# measure NAME COMMAND...: run one measurement to completion, keep its stdout
# (the JSON) and stderr (the human summary) in the report, and carry on
# whatever it returned.
measure() {
    local name="$1"
    shift
    local out="$WORK/$name.out" err="$WORK/$name.err" rc=0
    echo "==> $name" >&2
    set +e
    timeout "$RUN_CEILING" "$@" 2>&1 >"$out" | tee "$err" >&2
    rc="${PIPESTATUS[0]}"
    set -e
    if ((rc == 124)); then
        echo "    $name hit the ${RUN_CEILING}s ceiling and was killed" >&2
        echo "    The stored grant is probably gone: the kill can land after the portal consumed it and" >&2
        echo "    before the session closed to write it back. Re-run persist, and answer its dialog," >&2
        echo "    before rebooting for the replay half." >&2
    fi
    echo "    $name exited $rc" >&2
    STEPS+=("$name")
    RESULTS+=("$rc")
    section "$name (exit $rc)"
    {
        echo "command: $*"
        echo
        echo "### summary (stderr)"
        cat "$err"
        echo
        echo "### report (stdout)"
        cat "$out"
    } >>"$REPORT"
}

# --- Provenance --------------------------------------------------------------

{
    echo "# wayland-spike console run $STAMP"
    echo
    echo "mode: $MODE"
    echo "started: $START_TS"
    echo "host: $(hostname)"
    echo "kernel: $(uname -r)"
    echo "spike commit: $(git -C "$SCRIPT_DIR" rev-parse HEAD 2>/dev/null || echo unknown)"
    echo "spike dirty: $(git -C "$SCRIPT_DIR" status --porcelain -- . 2>/dev/null | wc -l) changed paths"
    echo "spike binary: $(sha256sum "$SPIKE" | cut -d' ' -f1)"
    echo "token path: $TOKEN_PATH"
} >"$REPORT"
section "session"
{
    for var in XDG_SESSION_TYPE XDG_SESSION_ID XDG_CURRENT_DESKTOP WAYLAND_DISPLAY DISPLAY XDG_RUNTIME_DIR DBUS_SESSION_BUS_ADDRESS; do
        echo "$var=${!var:-}"
    done
    echo
    loginctl show-session "${XDG_SESSION_ID:-}" -p Id -p Seat -p Type -p Remote -p Service -p Desktop -p State 2>&1 || true
    echo
    echo "other sessions on this seat or user:"
    loginctl list-sessions --no-legend 2>&1 || true
    echo
    echo "connectors:"
    for status in /sys/class/drm/card*-*/status; do
        [[ -r "$status" ]] && echo "  $(basename "$(dirname "$status")"): $(cat "$status")"
    done
} >>"$REPORT"
section "package versions"
dpkg-query -W -f '${Package} ${Version}\n' gnome-remote-desktop libmutter-16-0 \
    xdg-desktop-portal xdg-desktop-portal-gnome pipewire mutter >>"$REPORT" 2>&1 || true
section "restore token before the run"
# Existence, mode and age only; the token is a credential.
token_state() {
    if [[ -e "$TOKEN_PATH" ]]; then
        stat -c 'present, mode %a, %s bytes, modified %y' "$TOKEN_PATH"
    else
        echo "absent"
    fi
}
TOKEN_BEFORE="$(token_state)"
echo "$TOKEN_BEFORE" >>"$REPORT"

echo "report: $REPORT" >&2
echo "restore token before the run: $TOKEN_BEFORE" >&2

# --- The measurements --------------------------------------------------------

if [[ "$MODE" == replay ]]; then
    echo >&2
    echo "    A portal dialog appearing now means the stored token was NOT honoured." >&2
    echo "    Note whether one did: nothing in the protocol says." >&2
    measure persist "$SPIKE" persist --json "$OUT_DIR/persist-$STAMP.json"
else
    echo >&2
    echo "    Expect a portal consent dialog on this screen within seconds, from the" >&2
    echo "    persist step. Share the screen it offers and allow remote control." >&2
    echo "    The run waits for you as long as it needs to. Later steps replay the" >&2
    echo "    grant, so they should not ask again; if one does, answer it the same way." >&2
    echo >&2

    # The headless runs measured a terminal running
    # 'watch -n 0.2 date': a screen that changes in one small place. gnome-terminal
    # cannot be used here, because its client hands the window to the terminal
    # server already running on this user's bus, which belongs to the other
    # desktop session. xterm runs as its own process in this one.
    if [[ -n "${DISPLAY:-}" ]] && command -v xterm >/dev/null 2>&1; then
        xterm -geometry 80x24+100+100 -e watch -n 0.2 date >/dev/null 2>&1 &
        STIMULUS_PID=$!
        sleep 2
    else
        echo "warning: no xterm or no DISPLAY, so nothing is changing on screen; the damage run" >&2
        echo "         will see only what the desktop does by itself. Start 'watch -n 0.2 date'" >&2
        echo "         in a terminal of this session now." >&2
    fi

    # A fresh consent, not a replay: the token on disk may be an earlier phase's, with no
    # screen-cast streams in it, and replaying that fails every step after it.
    measure persist "$SPIKE" persist --no-replay --json "$OUT_DIR/persist-$STAMP.json"
    measure capture "$SPIKE" capture --source monitor --frames 60 --timeout-seconds 120 \
        --json "$OUT_DIR/capture-$STAMP.json"

    if [[ -n "$STIMULUS_PID" ]]; then
        kill "$STIMULUS_PID" 2>/dev/null || true
        STIMULUS_PID=""
    fi
    echo >&2
    echo "    Next, for $CURSOR_TIMEOUT_SECONDS seconds: move the pointer across windows and the" >&2
    echo "    desktop so the cursor shape changes (over a terminal's text, over a link)." >&2
    sleep 5
    measure cursor "$SPIKE" cursor --frames 3 --timeout-seconds "$CURSOR_TIMEOUT_SECONDS" \
        --json "$OUT_DIR/cursor-$STAMP.json"
    # Last, and with --no-token so it neither spends nor rotates the stored grant the post-reboot replay needs.
    # That makes the portal show a second consent dialog, which the operator must answer.
    measure clipboard "$SPIKE" clipboard --no-token --inbound-seconds "$CLIPBOARD_INBOUND_SECONDS" \
        --json "$OUT_DIR/clipboard-$STAMP.json"
fi

# --- After ------------------------------------------------------------------

section "restore token after the run"
token_state >>"$REPORT"
section "compositor warnings during the run"
# Slot starvation is logged by the compositor, not reported to the spike, and
# is what tells it apart from a source that never had a redraw clip.
# Two queries, both recorded, so an empty result can be told from an unasked question.
for query in "--user" "_EXE=/usr/bin/gnome-shell"; do
    echo "query: journalctl $query --since $START_TS -g 'Not enough buffers'" >>"$REPORT"
    # shellcheck disable=SC2086
    journalctl $query --since "$START_TS" --no-pager -g 'Not enough buffers' >>"$REPORT" 2>&1 || echo "none found" >>"$REPORT"
done

echo >&2
echo "==> done" >&2
for i in "${!STEPS[@]}"; do
    printf '    %-10s exit %s\n' "${STEPS[$i]}" "${RESULTS[$i]}" >&2
done
echo "    exit 0 answered, 3 incomplete, 1 failed. A failed clipboard is an expected result." >&2
echo "    report: $REPORT" >&2
echo "$REPORT"

# The damage numbers are what the run is for; the others are allowed to fail.
key=capture
[[ "$MODE" == replay ]] && key=persist
for i in "${!STEPS[@]}"; do
    if [[ "${STEPS[$i]}" == "$key" && "${RESULTS[$i]}" != 0 && "${RESULTS[$i]}" != 3 ]]; then
        exit 1
    fi
done
