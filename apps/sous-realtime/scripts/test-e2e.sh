#!/bin/sh
# Runs the end-to-end tests, also those with the official SDKs. With --image, the server under test
# runs from the Docker image. With --redis or --valkey, it is two nodes that share one of these, and
# the ignored tests run too, which break a Redis of their own. They need the processes of the servers,
# so they cannot run with --image. Other arguments are for `cargo test`.
set -eu

cd "$(dirname "$0")/.."
compose="docker compose -f compose.test.yaml"
export TEST_RUN=$$

# Most tests wait for something, so more of them can run at the same time than there are CPUs.
export RUST_TEST_THREADS="${RUST_TEST_THREADS:-8}"

# Tests remove their own containers, but not when they are interrupted. The label finds those.
clean_up() {
    [ -z "${COMPOSE_PROFILES:-}" ] || $compose down --volumes
    containers="$(docker ps --all --quiet --filter "label=sous-realtime-test-run=$TEST_RUN")"
    [ -z "$containers" ] || docker rm --force --volumes $containers
}

clean_up_at_the_end() {
    trap clean_up EXIT
    # Some shells end at a signal without the trap for the exit. Docker may still be creating
    # containers then, which the label only finds afterwards.
    trap 'sleep 2; exit 1' HUP INT TERM
}

case "${1:-}" in
--image)
    shift
    export TEST_IMAGE=sous-realtime:test
    docker build -f Dockerfile -t "$TEST_IMAGE" ../..
    clean_up_at_the_end
    ;;
--redis | --valkey)
    export COMPOSE_PROFILES="${1#--}"
    shift
    export TEST_NODES=2 TEST_REDIS_URL=redis://127.0.0.1:56379
    TEST_REDIS_IMAGE="$($compose config --images)"
    export TEST_REDIS_IMAGE
    clean_up_at_the_end
    $compose up --detach --wait
    # What follows `--` is for the tests, and not for Cargo.
    case " $* " in
    *" -- "*) set -- "$@" --include-ignored ;;
    *) set -- "$@" -- --include-ignored ;;
    esac
    ;;
esac

cargo test --test e2e "$@"
scripts/test-sdk.sh
