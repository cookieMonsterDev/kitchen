#!/bin/sh
# Starts the test services, runs every test including the ignored ones, and stops the
# services. With --image, the server under test runs from the Docker image.
set -eu

cd "$(dirname "$0")/.." # Cargo finds the options for SQLite only from here
compose="docker compose -f compose.test.yaml"

if [ "${1:-}" = "--image" ]; then
    shift
    export TEST_IMAGE=sous-files:test
    docker build -f Dockerfile -t "$TEST_IMAGE" ../..
fi

trap '$compose down --volumes' EXIT
$compose up --detach --wait
cargo test "$@" -- --include-ignored
