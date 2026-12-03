#!/usr/bin/env bash
# Install a target-host Tofu program into an existing Linux supervisord.
# Rust-only: resolves the compiled `tofu-server` binary, renders the
# host-neutral template, and installs it without a Python helper.

set -euo pipefail
umask 077

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
PROJECT_ROOT="$(cd -- "${SCRIPT_DIR}/../.." && pwd -P)"
TEMPLATE="${SCRIPT_DIR}/tofu.conf.template"

PORT="${PORT:-15000}"
BIND_HOST="${BIND_HOST:-0.0.0.0}"
SERVER_BINARY_OVERRIDE="${TOFU_SERVER_BINARY:-}"
RUN_USER="${TOFU_SUPERVISOR_USER:-}"
RUN_HOME="${TOFU_SUPERVISOR_HOME:-}"
CONFIG_DIRECTORY="${TOFU_SUPERVISOR_CONF_DIR:-}"
DRY_RUN=0

usage() {
  cat <<'EOF'
usage: deploy/supervisor/install.sh [OPTIONS]

Render and install a relocatable Tofu program into an existing Linux
supervisord. The checkout, Rust binary, account, home directory, port and log
path are resolved on this host; no repository file is rewritten.

Options:
  --port N             listener port (default: PORT or 15000)
  --bind-host ADDRESS  literal bind address (default: BIND_HOST or 0.0.0.0)
  --server-binary PATH compiled tofu-server (default: checkout target/ or PATH)
  --user NAME          non-root service account (default: sudo/project owner)
  --home PATH          service account home (default: operating-system record)
  --config-dir PATH    supervisord include directory (otherwise auto-detected)
  --dry-run            print the rendered config; do not mutate host state
  -h, --help           show this help

Environment equivalents: TOFU_SERVER_BINARY, TOFU_SUPERVISOR_USER,
TOFU_SUPERVISOR_HOME, TOFU_SUPERVISOR_CONF_DIR, PORT, BIND_HOST.
EOF
}

die() {
  echo "deploy/supervisor/install.sh: $*" >&2
  exit 1
}

option_value() {
  local option="$1"
  local remaining="$2"
  local value="${3-}"
  if [[ "$remaining" -lt 2 || -z "$value" || "$value" == --* ]]; then
    echo "deploy/supervisor/install.sh: ${option} requires a value" >&2
    exit 2
  fi
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    -h|--help) usage; exit 0 ;;
    --port) option_value "$1" "$#" "${2-}"; PORT="$2"; shift 2 ;;
    --port=*) PORT="${1#*=}"; shift ;;
    --bind-host) option_value "$1" "$#" "${2-}"; BIND_HOST="$2"; shift 2 ;;
    --bind-host=*) BIND_HOST="${1#*=}"; shift ;;
    --server-binary) option_value "$1" "$#" "${2-}"; SERVER_BINARY_OVERRIDE="$2"; shift 2 ;;
    --server-binary=*) SERVER_BINARY_OVERRIDE="${1#*=}"; shift ;;
    --user) option_value "$1" "$#" "${2-}"; RUN_USER="$2"; shift 2 ;;
    --user=*) RUN_USER="${1#*=}"; shift ;;
    --home) option_value "$1" "$#" "${2-}"; RUN_HOME="$2"; shift 2 ;;
    --home=*) RUN_HOME="${1#*=}"; shift ;;
    --config-dir) option_value "$1" "$#" "${2-}"; CONFIG_DIRECTORY="$2"; shift 2 ;;
    --config-dir=*) CONFIG_DIRECTORY="${1#*=}"; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    *) die "unknown option: $1" ;;
  esac
done

resolve_server_binary() {
  if [[ -n "$SERVER_BINARY_OVERRIDE" ]]; then
    [[ -x "$SERVER_BINARY_OVERRIDE" ]] || die \
      "--server-binary is not executable: ${SERVER_BINARY_OVERRIDE}"
    printf '%s\n' "$SERVER_BINARY_OVERRIDE"
    return 0
  fi
  local candidate
  for candidate in \
    "${PROJECT_ROOT}/target/release/tofu-server" \
    "${PROJECT_ROOT}/target/debug/tofu-server" \
    "${PROJECT_ROOT}/packages/tofu-server/target/release/tofu-server" \
    "${PROJECT_ROOT}/packages/tofu-server/target/debug/tofu-server" \
    "$(command -v tofu-server 2>/dev/null || true)"
  do
    if [[ -n "$candidate" && -x "$candidate" ]]; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  die "tofu-server binary not found; build it with: cargo build --release --manifest-path packages/tofu-server/Cargo.toml (or pass --server-binary PATH)"
}

SERVER_BINARY="$(resolve_server_binary)"
[[ -f "$TEMPLATE" ]] || die "template is missing: ${TEMPLATE}"
[[ -n "$RUN_USER" ]] || RUN_USER="${SUDO_USER:-$(id -un)}"
if [[ -z "$RUN_HOME" ]]; then
  RUN_HOME="$(getent passwd "$RUN_USER" | awk -F: '{print $6}')"
  [[ -n "$RUN_HOME" ]] || RUN_HOME="$HOME"
fi
if [[ -z "$CONFIG_DIRECTORY" ]]; then
  if [[ -d /etc/supervisor/conf.d ]]; then
    CONFIG_DIRECTORY=/etc/supervisor/conf.d
  elif [[ -d /etc/supervisord.d ]]; then
    CONFIG_DIRECTORY=/etc/supervisord.d
  else
    die "no supervisord include directory found; pass --config-dir PATH"
  fi
fi
[[ "$PORT" =~ ^[0-9]+$ ]] && (( PORT >= 1 && PORT <= 65535 )) \
  || die "--port must be an integer from 1 to 65535"
mkdir -p "${PROJECT_ROOT}/logs"

COMMAND="${SERVER_BINARY} serve"
ENVIRONMENT="PORT=\"${PORT}\",BIND_HOST=\"${BIND_HOST}\",HOME=\"${RUN_HOME}\",TOFU_SERVER_WORKER=\"1\",TOFU_MANAGED_BY=\"supervisor\""
LOG_PATH="${PROJECT_ROOT}/logs/server.log"

rendered="$(sed \
  -e "s|@@TOFU_COMMAND@@|${COMMAND}|g" \
  -e "s|@@TOFU_PROJECT_DIR@@|${PROJECT_ROOT}|g" \
  -e "s|@@TOFU_RUN_USER@@|${RUN_USER}|g" \
  -e "s|@@TOFU_ENVIRONMENT@@|${ENVIRONMENT}|g" \
  -e "s|@@TOFU_LOG_PATH@@|${LOG_PATH}|g" \
  "$TEMPLATE")"

if (( DRY_RUN )); then
  printf '%s\n' "$rendered"
  exit 0
fi

if [[ "$(id -u)" -ne 0 ]]; then
  die "root is required to install ${CONFIG_DIRECTORY}/tofu.conf; re-run with sudo or --dry-run"
fi
target="${CONFIG_DIRECTORY}/tofu.conf"
printf '%s\n' "$rendered" > "${target}.tmp"
mv -f "${target}.tmp" "$target"
chmod 0644 "$target"
if command -v supervisorctl >/dev/null 2>&1; then
  supervisorctl reread || true
  supervisorctl update || true
fi
echo "installed ${target}"
