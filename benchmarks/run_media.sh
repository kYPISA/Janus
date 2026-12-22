#!/usr/bin/env sh
set -eu
script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
if [ -n "${JANUS:-}" ]; then set -- --janus "$JANUS" "$@"; fi
exec "${PYTHON:-python3}" "$script_dir/run_media.py" "$@"
