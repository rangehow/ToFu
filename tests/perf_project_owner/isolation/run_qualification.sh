#!/bin/sh
# Verify only retained synthetic files and documentation markers, offline.
set -eu
repo=$(CDPATH= cd -- "$(dirname -- "$0")/../../.." && pwd -P)
cd "$repo"
: "${TMPDIR:?Set TMPDIR to this task's private scratch parent}"
s=$(mktemp -d "${TMPDIR%/}/owner-qualification-XXXXXXXX")
mkdir -p "$s/home" "$s/tmp" "$s/config" "$s/cache" "$s/data" "$s/tofu" "$s/project"
exec env -i PATH=/usr/bin:/bin LC_ALL=C.UTF-8 SCRATCH="$s" HOME="$s/home" TMPDIR="$s/tmp" \
  XDG_CONFIG_HOME="$s/config" XDG_CACHE_HOME="$s/cache" XDG_DATA_HOME="$s/data" \
  TOFU_DATA_DIR="$s/tofu" TOFU_PROJECT_PATH="$s/project" \
  /usr/bin/python3 -I tests/perf_project_owner/fault_offline_runner.py \
  /usr/bin/python3 -O -I tests/perf_project_owner/isolation/verify_qualification.py
