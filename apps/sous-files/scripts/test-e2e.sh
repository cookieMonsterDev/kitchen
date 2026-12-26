#!/bin/sh
# Starts the test services, runs every test including the ignored ones, and stops the
# services. With --image, the server under test runs from the Docker image. With --postgres, it
# uses PostgreSQL instead of SQLite. Only one run at a time is possible on a machine.
set -eu

cd "$(dirname "$0")/.." # Cargo finds the options for SQLite only from here
compose="docker compose -f compose.test.yaml"

# All worktrees use the same image, services and ports. The system releases this lock when the run
# ends, however that happens. Linux has flock, and macOS lockf.
exec 9>/tmp/sous-files-test-e2e.lock
if command -v flock >/dev/null; then lock="flock -n 9"; else lock="lockf -s -t 0 9"; fi
if ! $lock; then
    echo "Another run of this script is active on this machine. Wait for its end." >&2
    exit 1
fi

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
