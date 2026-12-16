#!/bin/sh
# Run the worker tests with the configured venv, uv cache, and model folder.
#   ./run-tests.sh                  # all tests, including the real CLAP2-Small checkpoint
#   ./run-tests.sh -m "not model"   # fast protocol tests only
# Plain `uv run pytest` works too once env.sh has been sourced in the shell;
# without it uv would create a .venv on the internal disk.
set -eu
HERE="$(cd "$(dirname "$0")" && pwd)"
. "$HERE/env.sh"
cd "$HERE"
exec uv run --python 3.13 pytest "$@"
