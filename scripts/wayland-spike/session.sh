#!/bin/bash
# Start the headless GNOME Shell session the Wayland spike measures against,
# with the host's own desktop walled off from it.
#
# Usage: scripts/wayland-spike/session.sh [wayland-display] [WIDTHxHEIGHT|none]
#
# Defaults to wayland-spike at 1920x1080. 'none' omits --virtual-monitor, so the
# portal's virtual monitor is the only screen: the configuration docs/wayland.md's
# virtual row was measured in.
#
# DISPLAY and XAUTHORITY are cleared because GNOME Shell starts an
# ibus-daemon, and ibus keys its published bus address file on the display
# name: a compositor that inherits DISPLAY rewrites the file belonging to
# that X display and then dies with the spike, leaving every GTK client on
# the host's desktop handing keystrokes to an input method that no longer
# answers. See docs/wayland.md. `--no-x11` is not a substitute -- it stops
# Xwayland being started, not DISPLAY being inherited.

set -euo pipefail

WAYLAND_NAME="${1:-wayland-spike}"
MONITOR="${2:-1920x1080}"

# The name becomes a path component that the exit trap removes.
if [[ ! "$WAYLAND_NAME" =~ ^[A-Za-z0-9_-]+$ ]]; then
    echo "error: session name must match [A-Za-z0-9_-]+, got '$WAYLAND_NAME'" >&2
    exit 1
fi

if [[ "$MONITOR" != none && ! "$MONITOR" =~ ^[0-9]+x[0-9]+$ ]]; then
    echo "error: monitor size must be WIDTHxHEIGHT or none, got '$MONITOR'" >&2
    exit 1
fi

RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
if [[ -e "$RUNTIME_DIR/$WAYLAND_NAME" ]]; then
    echo "error: $RUNTIME_DIR/$WAYLAND_NAME already exists; is a session already running?" >&2
    exit 1
fi

# The spike's own ibus address file, which outlives the daemon that wrote it
# and is then indistinguishable from a live one. Removing it on the way out
# keeps the next reader of ~/.config/ibus/bus from chasing a session that
# ended, which is how the display-name collision above was first misread.
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}"
BUS_FILE=""
if [[ -r /etc/machine-id ]]; then
    BUS_FILE="$CONFIG_DIR/ibus/bus/$(cat /etc/machine-id)-unix-$WAYLAND_NAME"
fi

cleanup() {
    if [[ -n "$BUS_FILE" ]]; then
        # The compositor's ibus-daemon outlives it briefly and rewrites this
        # file on its way out, so removing it the instant the compositor
        # returns would leave the daemon's copy behind.
        sleep 1
        rm -f "$BUS_FILE"
    fi
}
trap cleanup EXIT

echo "==> starting headless GNOME Shell on $WAYLAND_NAME at $MONITOR"
echo "    (DISPLAY and XAUTHORITY cleared; the host's X desktop is not reachable)"

# env -u, rather than unsetting in this shell, so that what the compositor is
# given is stated at the point it is started and cannot drift from a guard set
# somewhere further up.
MONITOR_ARGS=()
if [[ "$MONITOR" != none ]]; then
    MONITOR_ARGS=(--virtual-monitor "$MONITOR")
fi

env -u DISPLAY -u XAUTHORITY \
    gnome-shell --wayland --headless --no-x11 \
    "${MONITOR_ARGS[@]}" --wayland-display "$WAYLAND_NAME"
