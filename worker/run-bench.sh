#!/bin/sh
# Measure the worker on this machine (cold start, text latency, audio throughput, CPU vs MPS).
#   ./run-bench.sh --library "/path/to/sound-libraries/example-water" \
#       --out /tmp/sound-library-bench/worker-bench.json
# The library is only read; ffmpeg decodes to a pipe.
set -eu
HERE="$(cd "$(dirname "$0")" && pwd)"
. "$HERE/env.sh"
cd "$HERE"
exec "$UV_PROJECT_ENVIRONMENT/bin/python" bench/measure.py "$@"
