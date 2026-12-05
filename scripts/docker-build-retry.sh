#!/bin/bash
# Build a docker image, retrying a failed build a few times.
#
# Usage: scripts/docker-build-retry.sh build DOCKER_BUILD_ARGS...
#        scripts/docker-build-retry.sh compose [ARGS...] build [ARGS...]
#
# Every argument is passed to `docker` unchanged, so both `docker build`
# and a `docker compose build` of a whole stack go through one retry
# policy. The arguments must name a build: a build is idempotent and its
# layers are cached, which is what makes a second attempt safe, and
# retrying anything else (a `run`, a `compose up`) is not the same
# promise. The wrapper's own usage errors exit 2; otherwise it exits what
# docker exited, so a daemon-level failure (125) is still told from a
# build that failed.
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

# Only a build is retried; see above. An empty command line lands here
# too, which is why there is no separate check for one. A context path or
# a tag that is itself called `build` widens this, which costs nothing:
# it only ever lets a build through.
case " $* " in
    *" build "*) ;;
    *)
        echo "usage: $0 build DOCKER_BUILD_ARGS... (got: ${*:-no arguments})" >&2
        exit 2
        ;;
esac
if ! [ "${attempts}" -ge 1 ] 2>/dev/null; then
    echo "RETRIES must be a positive number of attempts, not '${attempts}'" >&2
    exit 2
fi
# Checked as RETRIES is, because an unchecked one reaches `sleep`, which
# fails, which under `set -e` is reported as a failed build rather than
# as the configuration error it is.
if ! [ "${delay}" -ge 0 ] 2>/dev/null; then
    echo "RETRY_DELAY must be a non-negative number of seconds, not '${delay}'" >&2
    exit 2
fi

attempt=1
while true; do
    # docker's own status, kept so that the give-up path exits it: 125
    # says the daemon refused the command, which is not a build that
    # failed, and a caller or a CI log can tell them apart.
    status=0
    docker "$@" || status=$?
    if [ "${status}" -eq 0 ]; then
        exit 0
    fi
    if [ "${attempt}" -ge "${attempts}" ]; then
        echo "docker build failed ${attempts} time(s); giving up" >&2
        exit "${status}"
    fi
    echo "docker build failed (attempt ${attempt} of ${attempts}); retrying in ${delay}s" >&2
    sleep "${delay}"
    attempt=$((attempt + 1))
    delay=$((delay * 2))
done
