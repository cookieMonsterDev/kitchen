#!/bin/sh
# Starts the test services, runs every test including the ignored ones, and stops the
# services. With --image, the server under test runs from the Docker image.
set -eu

app_dir=$(cd "$(dirname "$0")/.." && pwd)
compose="docker compose -f $app_dir/compose.test.yaml"

if [ "${1:-}" = "--image" ]; then
    shift
    export TEST_IMAGE=sous-files:test
    docker build -f "$app_dir/Dockerfile" -t "$TEST_IMAGE" "$app_dir/../.."
fi

trap '$compose down --volumes' EXIT
$compose up --detach --wait
cargo test --manifest-path "$app_dir/Cargo.toml" "$@" -- --include-ignored
