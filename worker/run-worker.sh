#!/bin/sh
# Start the sound-library embedding worker (set SL_CACHE_ROOT for external storage).
#
#   ./run-worker.sh                          # default socket, idle exit after 900 s
#   ./run-worker.sh --socket /path/x.sock --idle-seconds 60 --device cpu
#   ./run-worker.sh --download-only          # first-time fetch of the pinned checkpoint
#
# After the checkpoint is on disk the worker runs with HF_HUB_OFFLINE=1.
# Set SL_WORKER_ONLINE=1 to let `uv` and Hugging Face use the network (first setup).
set -eu

HERE="$(cd "$(dirname "$0")" && pwd)"
. "$HERE/env.sh"

MODEL_DIR="${SL_MODEL_DIR:-$HF_HOME/sl-worker/laion--clap2-small-audioxl-s1B/c36ea6e8f98edc0e2ae847c6cf534f72655337d0}"
export SL_MODEL_DIR="$MODEL_DIR"

if [ -f "$MODEL_DIR/open_clip_model.safetensors" ] && [ "${SL_WORKER_ONLINE:-0}" != "1" ]; then
  export HF_HUB_OFFLINE=1
fi

cd "$HERE"
if [ -x "$UV_PROJECT_ENVIRONMENT/bin/python" ] && [ "${SL_WORKER_ONLINE:-0}" != "1" ]; then
  # Fast path: the venv exists, so skip uv's lock/sync check (no network, quicker start).
  exec "$UV_PROJECT_ENVIRONMENT/bin/python" -m sl_worker.server "$@"
fi
exec uv run --python 3.13 python -m sl_worker.server "$@"
