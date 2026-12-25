#!/bin/sh
# Installs the official SDKs of Centrifugo from their lock files, and tests the server with them. It
# is target/debug/sous-realtime, or with --image the Docker image. With --centrifugo it is Centrifugo
# itself, which shows that the tests expect the right things. Other arguments choose test files.
set -eu

cd "$(dirname "$0")/.."
export SERVER=sous-realtime

case "${1:-}" in
--centrifugo)
    export SERVER=centrifugo
    shift
    ;;
--image)
    export TEST_IMAGE=sous-realtime:test
    docker build -f Dockerfile -t "$TEST_IMAGE" ../..
    shift
    ;;
*) cargo build -p sous-realtime ;;
esac

cd tests/sdk
pnpm install --frozen-lockfile
[ -d python/.venv ] || python3 -m venv python/.venv
python/.venv/bin/python -m pip install --quiet --disable-pip-version-check \
    --require-hashes --only-binary :all: -r python/requirements.txt

exec node run.js "$@"
