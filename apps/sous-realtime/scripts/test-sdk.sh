#!/bin/sh
# Installs the official SDKs of Centrifugo from their lock files, and runs the tests with them.
# tests/sdk/README.md explains the options.
set -eu

cd "$(dirname "$0")/.."
export SERVER=sous-realtime

if [ "${1:-}" = --centrifugo ]; then
    export SERVER=centrifugo
    shift
elif [ -z "${TEST_IMAGE:-}" ]; then
    cargo build
fi

cd tests/sdk
pnpm install --frozen-lockfile
[ -d python/.venv ] || python3 -m venv python/.venv
python/.venv/bin/python -m pip install --quiet --disable-pip-version-check \
    --require-hashes --only-binary :all: -r python/requirements.txt

exec node run.js "$@"
