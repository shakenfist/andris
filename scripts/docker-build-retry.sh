#!/bin/bash
# Build a docker image, retrying a failed build a few times.
#
# Usage: scripts/docker-build-retry.sh DOCKER_BUILD_ARGS...
#
# Every argument is passed to `docker build` unchanged.
#
# The CI runners are ephemeral, so every job that builds one of andris's
# images pulls its base image again from an upstream registry, and the
# images built on top of andris-dev run apt-get as well. Nothing retried
# either, so one dropped connection failed a job; in the merge queue
# that ejects the pull request, which is how this was found
# (shakenfist/andris#84). A docker build is idempotent and its layers
# are cached, so a second attempt costs seconds where the failure was
# transient, and two short waits where it was not.
#
# Every failure is retried, not only the ones that look transient: an
# exit status says nothing about which it was, and matching messages
# from a registry, a mirror and apt would be a guess that goes stale.
# The cost is bounded and the output says what happened.
#
# RETRIES (default 3) is how many attempts to make, and RETRY_DELAY
# (default 5) how many seconds to wait before the second; each later
# wait is twice the one before.

set -euo pipefail

attempts="${RETRIES:-3}"
delay="${RETRY_DELAY:-5}"

if [ "$#" -eq 0 ]; then
    echo "usage: $0 DOCKER_BUILD_ARGS..." >&2
    exit 2
fi
if ! [ "${attempts}" -ge 1 ] 2>/dev/null; then
    echo "RETRIES must be a positive number of attempts, not '${attempts}'" >&2
    exit 2
fi

attempt=1
while true; do
    if docker build "$@"; then
        exit 0
    fi
    if [ "${attempt}" -ge "${attempts}" ]; then
        echo "docker build failed ${attempts} time(s); giving up" >&2
        exit 1
    fi
    echo "docker build failed (attempt ${attempt} of ${attempts}); retrying in ${delay}s" >&2
    sleep "${delay}"
    attempt=$((attempt + 1))
    delay=$((delay * 2))
done
