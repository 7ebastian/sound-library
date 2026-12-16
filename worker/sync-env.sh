#!/bin/sh
# Create or update the worker venv from uv.lock. Needs network for new packages.
#
# When UV_CACHE_DIR sits on an external exFAT volume on macOS, macOS adds `._name`
# AppleDouble sidecars to created files. Sidecars inside unpacked wheels can make
# `uv sync` fail its RECORD check or get copied into site-packages. This script removes
# `._*` sidecars inside $UV_CACHE_DIR and inside the venv around the sync.
set -eu
HERE="$(cd "$(dirname "$0")" && pwd)"
. "$HERE/env.sh"
cd "$HERE"

clean_sidecars() {
  [ -d "$1" ] && find "$1" -type f -name '._*' -delete || true
}

mkdir -p "$UV_CACHE_DIR"
clean_sidecars "$UV_CACHE_DIR"
if uv sync --python 3.13 "$@"; then
  status=0
else
  status=$?
fi
clean_sidecars "$UV_CACHE_DIR"
if [ "$status" -ne 0 ]; then
  # Wheels unpacked during the first pass carried sidecars. The cache is clean now and
  # holds every unpacked wheel, so a fresh venv installs by plain copy.
  echo "sync-env: first pass failed ($status); rebuilding the venv from the cleaned cache" >&2
  uv venv --clear --python 3.13 "$UV_PROJECT_ENVIRONMENT"
  uv sync --python 3.13 "$@"
  clean_sidecars "$UV_CACHE_DIR"
fi
# Sidecars copied out of the cache are ordinary junk files on the internal disk.
clean_sidecars "$UV_PROJECT_ENVIRONMENT"
if [ -n "$(find "$UV_PROJECT_ENVIRONMENT" -type f -name '._*' -print -quit)" ]; then
  echo "sync-env: AppleDouble sidecars are still present in $UV_PROJECT_ENVIRONMENT" >&2
  exit 1
fi
du -sh "$UV_PROJECT_ENVIRONMENT"
