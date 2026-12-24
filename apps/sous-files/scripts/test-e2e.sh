#!/bin/sh
# Starts the test services, runs every test including the ignored ones, and stops the
# services. With --image, the server under test runs from the Docker image. With --postgres, it
# uses PostgreSQL instead of SQLite.
set -eu

cd "$(dirname "$0")/.." # Cargo finds the options for SQLite only from here
compose="docker compose -f compose.test.yaml"

while [ $# -gt 0 ]; do
    case "$1" in
    --image)
        export TEST_IMAGE=sous-files:test
        docker build -f Dockerfile -t "$TEST_IMAGE" ../..
        ;;
    --postgres)
        export COMPOSE_PROFILES=postgres
        export TEST_DATABASE_URL=postgres://postgres:test-database-password@127.0.0.1:55432
        ;;
    *) break ;;
    esac
    shift
done

trap '$compose down --volumes' EXIT
$compose up --detach --wait
cargo test "$@" -- --include-ignored
