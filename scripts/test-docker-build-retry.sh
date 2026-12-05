#!/bin/bash
# Check scripts/docker-build-retry.sh against a fake docker, which
# records the arguments it was given and fails as many times as the test
# asks it to. Run by pre-commit, and by hand as
# scripts/test-docker-build-retry.sh. Nothing here runs docker.
#
# A retry wrapper that never retries, or that retries a build that
# succeeded, or that drops an argument on its way to `docker build`,
# would look exactly like a working one in CI until the day it mattered.
#
# The fake records one argument per line rather than the whole command
# line, so that a wrapper which lost the quoting -- `docker $@` in place
# of `docker "$@"` -- is caught here rather than by a build whose label
# or context path happens to hold a space.

set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
retry="${here}/docker-build-retry.sh"
work=$(mktemp -d)
trap 'rm -rf "${work}"' EXIT

# A docker that fails its first FAILURES calls, with STATUS, and succeeds
# after: appending one line per call to calls.txt and one line per
# argument to args.txt. The counter is the number of lines in calls.txt,
# so it survives the fresh shell each call gets.
mkdir -p "${work}/bin"
cat > "${work}/bin/docker" <<'FAKE'
#!/bin/bash
set -eu
echo "call" >> "${CALLS}"
printf '%s\n' "$@" >> "${ARGS}"
calls=$(wc -l < "${CALLS}")
if [ "${calls}" -le "${FAILURES}" ]; then
    echo "fake docker failing call ${calls}" >&2
    exit "${STATUS:-1}"
fi
exit 0
FAKE
chmod +x "${work}/bin/docker"
export PATH="${work}/bin:${PATH}"

failures=0
check() {
    local what="$1" want="$2" got="$3"
    if [ "${want}" = "${got}" ]; then
        echo "ok: ${what}"
    else
        echo "FAIL: ${what}: wanted '${want}', got '${got}'" >&2
        failures=$((failures + 1))
    fi
}

# Empty records for the check named, so that each check counts only its
# own calls.
fresh() {
    CALLS="${work}/calls-$1.txt"
    ARGS="${work}/args-$1.txt"
    : > "${CALLS}"
    : > "${ARGS}"
    export CALLS ARGS
}

# A build that succeeds is run once, and its arguments reach docker
# build unchanged.
fresh ok
FAILURES=0 status=0
export FAILURES
"${retry}" build -t an-image --build-arg "ARCH=x86_64" /a/context >/dev/null 2>&1 || status=$?
check "a build that succeeds exits 0" 0 "${status}"
check "a build that succeeds is run once" 1 "$(wc -l < "${CALLS}")"
check "the arguments reach docker build" \
    "$(printf '%s\n' build -t an-image --build-arg ARCH=x86_64 /a/context)" \
    "$(cat "${ARGS}")"

# An argument holding spaces arrives as one argument, which is what says
# the wrapper still passes "$@" rather than $@.
fresh spaced
FAILURES=0 status=0
export FAILURES
"${retry}" build --label "a b=c d" /a/context >/dev/null 2>&1 || status=$?
check "an argument with spaces exits 0" 0 "${status}"
check "an argument with spaces arrives whole" \
    "$(printf '%s\n' build --label "a b=c d" /a/context)" "$(cat "${ARGS}")"

# A compose build of a whole stack goes through the same policy, with
# compose's own arguments passed through.
fresh compose
FAILURES=1 status=0
export FAILURES
RETRY_DELAY=0 "${retry}" compose --project-directory /a/demo build --quiet \
    >/dev/null 2>&1 || status=$?
check "a compose build is retried too" 0 "${status}"
check "a compose build that failed once is run twice" 2 "$(wc -l < "${CALLS}")"
check "compose's arguments reach docker" \
    "$(printf '%s\n' compose --project-directory /a/demo build --quiet)" \
    "$(tail -n 5 "${ARGS}")"

# One transient failure is retried, and the wrapper succeeds.
fresh flaky
FAILURES=1 status=0
export FAILURES
RETRY_DELAY=0 "${retry}" build -t an-image /a/context >/dev/null 2>&1 || status=$?
check "one failure then success exits 0" 0 "${status}"
check "one failure is retried once" 2 "$(wc -l < "${CALLS}")"

# A build that always fails is tried RETRIES times and then reported.
fresh broken
FAILURES=99 status=0
export FAILURES
RETRY_DELAY=0 RETRIES=3 "${retry}" build -t an-image /a/context >/dev/null 2>&1 || status=$?
check "a build that always fails exits 1" 1 "${status}"
check "a failing build is tried RETRIES times" 3 "$(wc -l < "${CALLS}")"

# docker's own status is what the wrapper exits: 125 is the daemon
# refusing the command, which is not a build that failed.
fresh daemon
FAILURES=99 STATUS=125 status=0
export FAILURES STATUS
RETRY_DELAY=0 RETRIES=2 "${retry}" build -t an-image /a/context >/dev/null 2>&1 || status=$?
check "docker's exit status is passed on" 125 "${status}"
unset STATUS

# RETRIES=1 means no retry at all.
fresh once
FAILURES=99 status=0
export FAILURES
RETRY_DELAY=0 RETRIES=1 "${retry}" build -t an-image /a/context >/dev/null 2>&1 || status=$?
check "RETRIES=1 exits 1" 1 "${status}"
check "RETRIES=1 makes one attempt" 1 "$(wc -l < "${CALLS}")"

# A command line with no arguments is refused, and docker is not run.
fresh none
FAILURES=0 status=0
export FAILURES
"${retry}" >/dev/null 2>&1 || status=$?
check "no arguments exits 2" 2 "${status}"
check "no arguments runs no build" 0 "$(wc -l < "${CALLS}")"

# A command that does not name a build is refused: the retry promise is
# about a build's idempotence, and nothing else is covered by it.
fresh other
FAILURES=0 status=0
export FAILURES
"${retry}" run --rm an-image >/dev/null 2>&1 || status=$?
check "a command that is not a build exits 2" 2 "${status}"
check "a command that is not a build runs nothing" 0 "$(wc -l < "${CALLS}")"

# A RETRIES that is not a number is refused before anything is built,
# rather than taken as one attempt or as none. The fake docker would
# succeed here, so an exit of 2 can only come from the check.
fresh bad-retries
FAILURES=0 status=0
export FAILURES
RETRIES=soon "${retry}" build -t an-image /a/context >/dev/null 2>&1 || status=$?
check "a non-numeric RETRIES exits 2" 2 "${status}"
check "a non-numeric RETRIES runs no build" 0 "$(wc -l < "${CALLS}")"

# And a RETRY_DELAY that is not a number, which would otherwise fail the
# first `sleep` and be reported as a failed build.
fresh bad-delay
FAILURES=0 status=0
export FAILURES
RETRY_DELAY=soon "${retry}" build -t an-image /a/context >/dev/null 2>&1 || status=$?
check "a non-numeric RETRY_DELAY exits 2" 2 "${status}"
check "a non-numeric RETRY_DELAY runs no build" 0 "$(wc -l < "${CALLS}")"

if [ "${failures}" -ne 0 ]; then
    echo "${failures} check(s) failed" >&2
    exit 1
fi
echo "all checks passed"
