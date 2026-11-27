#!/bin/sh
# Reproduce from this checkout. No servers, real accounts, or network.
set -eu
HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd -P)
REPO=$(CDPATH= cd -- "$HERE/../../.." && pwd -P)
SHA=a28afe127bfae8582b83ea88fa9c50225495ffeb
umask 077
# Use only task-owned ephemeral directories under the task scratch root.
BASE_TMP=${TMPDIR:?TMPDIR must point to the task scratch root}
S=$(mktemp -d "$BASE_TMP/watchdog-a28.XXXXXXXX")
C=$(mktemp -d "$BASE_TMP/watchdog-canary.XXXXXXXX")
cleanup() { rm -rf -- "$S" "$C"; }
trap cleanup EXIT HUP INT TERM
mkdir -p "$S/candidate" "$S/guard" "$S/home" "$S/tmp" "$S/config" "$S/cache" "$S/local" "$S/runtime" "$S/data/config"
cp "$HERE/guard/sitecustomize.py" "$S/guard/sitecustomize.py"
cp "$HERE/probe.py" "$S/probe.py"
env -i PATH=/usr/bin:/bin HOME="$S/home" GIT_CONFIG_NOSYSTEM=1 git -C "$REPO" cat-file -e "$SHA^{commit}"
env -i PATH=/usr/bin:/bin HOME="$S/home" GIT_CONFIG_NOSYSTEM=1 git -C "$REPO" archive --format=tar -o "$S/candidate.tar" "$SHA"
printf 'archive_sha256='; sha256sum "$S/candidate.tar"
tar -xf "$S/candidate.tar" -C "$S/candidate"
rm "$S/candidate.tar"
printf '%s\n' '{"presets":{"opus":"SYNTHETIC_AUDIT_MODEL"}}' > "$S/data/config/server_config.json"
printf '%s\n' '{"debug_mode":true}' > "$S/data/config/features.json"
printf '%s\n' 'synthetic external canary' > "$C/server_config.json"
chmod 000 "$C/server_config.json"
ln -s "$C/server_config.json" "$S/external-canary-link"
cd "$S"
printf 'candidate=%s\n' "$SHA"
printf 'unshare_net_probe='; if /usr/bin/unshare --net /bin/echo available 2>/dev/null; then echo 'available but NOT applied to Python'; else echo 'unavailable (Operation not permitted on this host)'; fi
set +e
timeout 120s env -i PATH=/usr/bin:/bin LANG=C.UTF-8 \
  HOME="$S/home" TMPDIR="$S/tmp" XDG_CONFIG_HOME="$S/config" XDG_CACHE_HOME="$S/cache" \
  XDG_DATA_HOME="$S/local" XDG_RUNTIME_DIR="$S/runtime" UV_CACHE_DIR="$S/cache" \
  TOFU_DATA_DIR="$S/data" TOFU_PROJECT_PATH="$S" PYTHONDONTWRITEBYTECODE=1 PYTHONNOUSERSITE=1 \
  PYTHONPATH="$S/guard:$S/candidate" AUDIT_SCRATCH="$S" \
  AUDIT_CANARY="$C/server_config.json" \
  AUDIT_DEPENDENCIES="/mnt/rangehow/miniconda3/lib/python3.12:/mnt/rangehow/miniconda3/lib/python3.12/site-packages" \
  "$REPO/.venv/bin/python3" -S -c 'import sitecustomize; assert sitecustomize.READY; import runpy; runpy.run_path("probe.py", run_name="__main__")'
rc=$?
set -e
printf 'python_exit=%s\n' "$rc"
exit "$rc"
