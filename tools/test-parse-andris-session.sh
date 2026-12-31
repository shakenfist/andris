#!/bin/bash
# Check tools/parse-andris-session.py against fixture case directories
# holding andris.log files in the shape tracing writes them. Run by
# pre-commit whenever the parser, or this test, changes.
#
# Usage: tools/test-parse-andris-session.sh

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SCRIPT="${REPO_ROOT}/tools/parse-andris-session.py"

WORK="$(mktemp -d)"
trap 'rm -rf "${WORK}"' EXIT
FAILURES=0

# summary DISPLAY LAG JPEG WAITS WAIT_MS BUDGET_WAITS BUDGET_WAIT_MS: the
# text StatsSnapshot::summary makes. Other figures differ from the ones
# asked for, so that a figure read from the wrong label shows.
summary() {
    echo "1.0 fps (7 refreshes), draws lz4=$((${3} + 1)) bitmap=0 jpeg=$3, display $1 kbit/s, capture 2.0 ms," \
        "encode 4.0 ms, ack lag $2 ms, ping 0.5 ms, scrub tiles 0, changed 25.0% of captured," \
        "streams created=4 destroyed=3, stream frames 9 at 777 kbit/s, stream encode 3.0 ms, server drops 5," \
        "window waits $4 for $5 ms, budget waits $6 for $7 ms, stream target 1500 kbit/s," \
        "audio frames 0 at 0 kbit/s, opus encode - ms," \
        "audio drops 0, audio starts=0 stops=0"
}

STAMP='2026-12-11T01:02:03.456789Z  INFO andris::server::main_channel:'

# end SECS SUMMARY KB: a session-end line as tracing writes it, with a
# prefix before the message and structured fields after it.
end() {
    echo "${STAMP} session ends after $1 s: $2; $3 kB written in all session=1 closed_first=\"display\""
}

mkdir -p "${WORK}/short-first" "${WORK}/silent" "${WORK}/no-log" "${WORK}/one"
{
    echo "${STAMP} metrics: $(summary 9999 99 99 99 99 99 99) session=1"
    end 12.5 "$(summary 111 6.5 10 2 30 6 60)" 40
    end 61.2 "$(summary 222 7 20 3 4000 8 8000)" 1234
    end 30.0 "$(summary 333 8 30 4 50 9 90)" 99
    echo "${STAMP} something unrelated session=2"
} > "${WORK}/short-first/andris.log"
end 3.0 "$(summary 5 - 0 0 0 0 0)" 1 > "${WORK}/one/andris.log"
printf '%s\n' "${STAMP} metrics: $(summary 9999 99 99 99 99 99 99) session=1" > "${WORK}/silent/andris.log"

OUT="$(python3 -I "${SCRIPT}" "${WORK}/short-first" "${WORK}/silent" "${WORK}/no-log" "${WORK}/one")"
echo "${OUT}"

# check LINE KEY EXPECTED: the JSON on line LINE has KEY equal to EXPECTED
# (a Python literal).
check() {
    if ! sed -n "$1p" <<< "${OUT}" | python3 -I -c \
        "import json, sys; sys.exit(0 if json.load(sys.stdin)['$2'] == $3 else 1)"; then
        echo "FAIL: line $1 key $2 is not $3" >&2
        FAILURES=$((FAILURES + 1))
    else
        echo "ok: line $1 $2 == $3"
    fi
}

# The longest-lived of three sessions, neither the first nor the last,
# and not the periodic line, which has the largest figures.
check 1 case "'short-first'"
check 1 status "'ok'"
check 1 sessions 3
check 1 duration_s 61.2
check 1 display_kbit_s 222
check 1 ack_lag_ms 7
check 1 jpeg_draws 20
check 1 lz4_draws 21
check 1 streams_created 4
check 1 server_drops 5
check 1 window_waits 3
check 1 window_wait_ms 4000
check 1 budget_waits 8
check 1 budget_wait_ms 8000
check 1 kb_written 1234
# No session end: said so, not an error.
check 2 case "'silent'"
check 2 status "'no-session'"
check 2 sessions 0
check 2 window_waits None
check 2 budget_waits None
# A lost session end is told from a cell that never served a frame.
check 2 metrics_lines 1
check 3 status "'no-log'"
check 3 metrics_lines 0
check 4 metrics_lines 0
# An unmeasured mean is a dash in the log and null in the record.
check 4 ack_lag_ms None
check 4 window_wait_ms 0
check 4 budget_wait_ms 0
# Figures taken from labels the fixture's summary() does not vary.
check 1 ping_ms 0.5
check 1 bitmap_draws 0

# The sample metrics line in docs/running.md, wrapped in a session end.
# That page is the one copy of the summary format a human maintains, and
# it is updated whenever StatsSnapshot::summary's format string changes,
# so parsing it is what ties these regexes to the Rust rather than to
# the summary() above, which mirrors the format and could drift with it.
# Every figure must come out non-null: a label renamed in the Rust and
# in the page, and not in FIGURES, fails here. The parser cannot tell a
# label it did not match from one whose value was the dash the summary
# prints for an unmeasured mean -- both are null -- so this case needs
# the sample line to show every figure measured. Keep it that way when
# editing the page, and if a dash ever has to be shown there, move the
# sample used here rather than relaxing the check into a no-op.
DOC_LINE="$(grep -o 'metrics: [0-9].*stops=[0-9]*' "${REPO_ROOT}/docs/running.md" | head -1)"
if [ -z "${DOC_LINE}" ]; then
    echo 'FAIL: no sample metrics line in docs/running.md to parse' >&2
    FAILURES=$((FAILURES + 1))
else
    mkdir -p "${WORK}/documented"
    end 7.5 "${DOC_LINE#metrics: }" 321 > "${WORK}/documented/andris.log"
    if DOC_REC="$(python3 -I "${SCRIPT}" "${WORK}/documented")" && python3 -I -c '
import json, sys
record = json.loads(sys.argv[1])
null = [key for key, value in record.items() if value is None]
if null:
    sys.exit(
        "null in the documented sample: %s -- either FIGURES no longer matches the "
        "label, or the sample line in docs/running.md shows that figure as a dash"
        % ", ".join(null)
    )
' "${DOC_REC}"; then
        echo 'ok: every figure parses out of the sample line in docs/running.md'
    else
        echo "FAIL: ${DOC_REC}" >&2
        FAILURES=$((FAILURES + 1))
    fi
fi

# The TSV has a header and one row per directory, in argument order.
TSV="$(python3 -I "${SCRIPT}" --tsv "${WORK}/one" "${WORK}/silent")"
if [ "$(wc -l <<< "${TSV}")" -ne 3 ] || ! grep -q '^case	status	sessions	' <<< "$(sed -n 1p <<< "${TSV}")" \
    || ! grep -q '^one	ok	1	3.0	5	' <<< "$(sed -n 2p <<< "${TSV}")"; then
    echo "FAIL: the TSV is not a header and two rows:" >&2
    echo "${TSV}" >&2
    FAILURES=$((FAILURES + 1))
else
    echo 'ok: the TSV has a header and a row per directory'
fi

# A path that is not a directory is an error.
status=0
python3 -I "${SCRIPT}" "${WORK}/nonexistent" > /dev/null 2>&1 || status=$?
if [ "${status}" -eq 0 ]; then
    echo 'FAIL: a missing directory exited 0' >&2
    FAILURES=$((FAILURES + 1))
else
    echo 'ok: a missing directory fails'
fi

if [ "${FAILURES}" -ne 0 ]; then
    echo "${FAILURES} parse-andris-session.py case(s) failed" >&2
    exit 1
fi
echo 'parse-andris-session.py passed every case'
