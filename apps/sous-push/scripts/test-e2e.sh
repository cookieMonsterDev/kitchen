#!/bin/sh
# Runs every test including the ignored ones. With --image, the server under test runs from the Docker
# image. With --postgres, it uses PostgreSQL instead of SQLite, which this starts and stops, and the
# tests with two nodes run too. The rest is for `cargo test`, such as `-- outages` for only the tests
# with this in their names. Only one run at a time is possible on a machine.
set -eu

cd "$(dirname "$0")/.."

# All worktrees use the same image, service and port. The system releases this lock when the run ends,
# however that happens. Linux has flock, and macOS lockf.
exec 9>/tmp/sous-push-test-e2e.lock
if command -v flock >/dev/null; then lock="flock -n 9"; else lock="lockf -s -t 0 9"; fi
if ! $lock; then
    echo "Another run of this script is active on this machine. Wait for its end." >&2
    exit 1
fi

compose="docker compose -f compose.test.yaml"
is_image_tested=false
has_postgres=false
looks=1

# The tests remove their containers and volumes themselves, unless a signal ends them. The lock makes
# sure that no other run has some.
clean_up() {
    trap '' HUP INT TERM
    while $is_image_tested && [ "$looks" -gt 0 ]; do
        for container in $(docker ps --all --quiet --filter "name=^sous-push-e2e-"); do
            docker rm --force --volumes "$container" >/dev/null || true
        done
        for volume in $(docker volume ls --quiet --filter "name=sous-push-e2e-"); do
            docker volume rm --force "$volume" >/dev/null || true
        done
        looks=$((looks - 1))
        if [ "$looks" -gt 0 ]; then sleep 1; fi
    done
    if $has_postgres; then $compose down --volumes; fi
}
trap clean_up EXIT

# Some shells, such as dash, end at a signal without the trap for the exit. Docker can still create
# what it was asked for just before, so one look for it is not enough.
interrupt() {
    looks=4
    exit "$1"
}
trap 'interrupt 129' HUP
trap 'interrupt 130' INT
trap 'interrupt 143' TERM

# Two nodes cannot share a SQLite file.
skipped="--skip ::with_postgres::"
while [ $# -gt 0 ]; do
    case "$1" in
    --image)
        export TEST_IMAGE=sous-push:test
        is_image_tested=true
        docker build -f Dockerfile -t "$TEST_IMAGE" ../..
        ;;
    --postgres)
        export TEST_DATABASE_URL=postgres://postgres:test-database-password@127.0.0.1:31954
        skipped=
        has_postgres=true
        $compose up --detach --wait
        ;;
    *) break ;;
    esac
    shift
done

# Puts the options for the tests behind the first `--`, or at the end without one. A second `--` would
# make them names of tests.
has_separator=false
for argument in "$@"; do
    shift
    set -- "$@" "$argument"
    if [ "$argument" = -- ] && ! $has_separator; then
        has_separator=true
        # shellcheck disable=SC2086 # it is several arguments, or none
        set -- "$@" --include-ignored $skipped
    fi
done
# shellcheck disable=SC2086
if ! $has_separator; then set -- "$@" -- --include-ignored $skipped; fi

# Cargo is content when no test has the name.
tests=$(cargo test "$@" --list)
case "$tests" in
*": test"*) ;;
*)
    echo "No test has such a name, or it needs --postgres." >&2
    exit 1
    ;;
esac
cargo test "$@"
