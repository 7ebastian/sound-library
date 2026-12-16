# Source this file (do not execute) before any `uv` command in worker/.
#
# Storage layout (override via environment variables):
#   venv and bytecode           -> $UV_PROJECT_ENVIRONMENT (internal cache by default)
#   uv cache and model weights  -> $SL_CACHE_ROOT (defaults to OS cache; set to an external
#                                  drive path if you want large caches/weights off the main disk)

if [ "$(uname -s)" = "Darwin" ]; then
  _SL_DEFAULT_CACHE="$HOME/Library/Caches/sound-library"
else
  _SL_DEFAULT_CACHE="${XDG_CACHE_HOME:-$HOME/.cache}/sound-library"
fi

SL_CACHE_ROOT="${SL_CACHE_ROOT:-$_SL_DEFAULT_CACHE}"

# If SL_CACHE_ROOT points at a macOS external volume under /Volumes/<Name>, refuse
# to create a local stub folder when that volume is not mounted.
case "$SL_CACHE_ROOT" in
  /Volumes/*)
    _SL_VOL="/Volumes/$(printf '%s' "${SL_CACHE_ROOT#/Volumes/}" | cut -d/ -f1)"
    if [ ! -d "$_SL_VOL" ]; then
      echo "sl-worker: $_SL_VOL is not mounted; refusing to fall back to internal disk." >&2
      return 78 2>/dev/null || exit 78
    fi
    if [ "$(uname -s)" = "Darwin" ] && [ "$(stat -f %d "$_SL_VOL" 2>/dev/null)" = "$(stat -f %d /Volumes 2>/dev/null)" ]; then
      echo "sl-worker: $_SL_VOL is an unmounted directory on /Volumes; refusing to write to internal disk." >&2
      return 78 2>/dev/null || exit 78
    fi
    ;;
esac

export UV_PROJECT_ENVIRONMENT="${UV_PROJECT_ENVIRONMENT:-$_SL_DEFAULT_CACHE/worker-venv}"
export UV_CACHE_DIR="${UV_CACHE_DIR:-$SL_CACHE_ROOT/uv-cache}"
export UV_LINK_MODE="${UV_LINK_MODE:-copy}"
export HF_HOME="${HF_HOME:-$SL_CACHE_ROOT/hf}"
export HF_HUB_DISABLE_SYMLINKS_WARNING=1
export HF_HUB_DISABLE_TELEMETRY=1
# Keep __pycache__ out of the repository tree; bytecode lives inside the venv folder.
export PYTHONPYCACHEPREFIX="${PYTHONPYCACHEPREFIX:-$UV_PROJECT_ENVIRONMENT/.pycache}"
