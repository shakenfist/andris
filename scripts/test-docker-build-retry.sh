#!/bin/bash
# Check scripts/docker-build-retry.sh against a fake docker, which
# records the arguments it was given and fails as many times as the test
# asks it to. Run by pre-commit, and by hand as
# scripts/test-docker-build-retry.sh. Nothing here runs docker.
#
# A retry wrapper that never retries, or that retries a build that
# succeeded, or that drops an argument on its way to `docker build`,
# would look exactly like a working one in CI until the day it mattered.

set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
retry="${here}/docker-build-retry.sh"
work=$(mktemp -d)
trap 'rm -rf "${work}"' EXIT

# A docker that fails its first FAILURES calls and succeeds after,
# appending each call's arguments to calls.txt. The counter is the
# number of lines in that file, so it survives the fresh shell each
# call gets.
mkdir -p "${work}/bin"
cat > "${work}/bin/docker" <<'FAKE'
#!/bin/bash
set -eu
echo "$*" >> "${CALLS}"
calls=$(wc -l < "${CALLS}")
if [ "${calls}" -le "${FAILURES}" ]; then
    echo "fake docker failing call ${calls}" >&2
    exit 1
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

# A build that succeeds is run once, and its arguments reach docker
# build unchanged.
export CALLS="${work}/calls-ok.txt"
: > "${CALLS}"
FAILURES=0 status=0
export FAILURES
"${retry}" -t an-image --build-arg "ARCH=x86_64" /a/context >/dev/null 2>&1 || status=$?
check "a build that succeeds exits 0" 0 "${status}"
check "a build that succeeds is run once" 1 "$(wc -l < "${CALLS}")"
check "the arguments reach docker build" \
    "build -t an-image --build-arg ARCH=x86_64 /a/context" "$(cat "${CALLS}")"

# One transient failure is retried, and the wrapper succeeds.
export CALLS="${work}/calls-flaky.txt"
: > "${CALLS}"
FAILURES=1 status=0
export FAILURES
RETRY_DELAY=0 "${retry}" -t an-image /a/context >/dev/null 2>&1 || status=$?
check "one failure then success exits 0" 0 "${status}"
check "one failure is retried once" 2 "$(wc -l < "${CALLS}")"

# A build that always fails is tried RETRIES times and then reported.
export CALLS="${work}/calls-broken.txt"
: > "${CALLS}"
FAILURES=99 status=0
export FAILURES
RETRY_DELAY=0 RETRIES=3 "${retry}" -t an-image /a/context >/dev/null 2>&1 || status=$?
check "a build that always fails exits 1" 1 "${status}"
check "a failing build is tried RETRIES times" 3 "$(wc -l < "${CALLS}")"

# RETRIES=1 means no retry at all.
export CALLS="${work}/calls-once.txt"
: > "${CALLS}"
FAILURES=99 status=0
export FAILURES
RETRY_DELAY=0 RETRIES=1 "${retry}" -t an-image /a/context >/dev/null 2>&1 || status=$?
check "RETRIES=1 exits 1" 1 "${status}"
check "RETRIES=1 makes one attempt" 1 "$(wc -l < "${CALLS}")"

# A command line with no arguments is refused, and docker is not run.
export CALLS="${work}/calls-none.txt"
: > "${CALLS}"
FAILURES=0 status=0
export FAILURES
"${retry}" >/dev/null 2>&1 || status=$?
check "no arguments exits 2" 2 "${status}"
check "no arguments runs no build" 0 "$(wc -l < "${CALLS}")"

# A RETRIES that is not a number is refused before anything is built,
# rather than taken as one attempt or as none. The fake docker would
# succeed here, so an exit of 2 can only come from the check.
export CALLS="${work}/calls-bad-retries.txt"
: > "${CALLS}"
FAILURES=0 status=0
export FAILURES
RETRIES=soon "${retry}" -t an-image /a/context >/dev/null 2>&1 || status=$?
check "a non-numeric RETRIES exits 2" 2 "${status}"
check "a non-numeric RETRIES runs no build" 0 "$(wc -l < "${CALLS}")"

if [ "${failures}" -ne 0 ]; then
    echo "${failures} check(s) failed" >&2
    exit 1
fi
echo "all checks passed"
