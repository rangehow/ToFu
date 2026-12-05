#!/usr/bin/env bash
# Bootstrap a source checkout, then hand installation to the Rust CLI.
set -euo pipefail
umask 077

usage() {
    cat <<'USAGE'
Usage: install.sh [OPTIONS]

Build and prepare the native Tofu application from its locked source checkout.
Requires Git, a supported Rust toolchain, a C compiler, make, a stable Node 22.12+/24+/26+ release and npm.

  --dir PATH           Install directory (the current checkout or ~/tofu)
  --no-update          Keep the selected checkout and its local edits
  --no-launch          Prepare files and storage without starting the application
  --port N             Set the application's port (1–65535)
  --api-key-file PATH  Read one API key from a local file
  --non-interactive    Run without prompting (the default)
  --result-json PATH   Write a private completion receipt to a new path
  -h, --help          Show usage
USAGE
}

usage_error() { printf 'Install: %s\n' "$*" >&2; exit 2; }
fail() { printf 'Install: %s\n' "$*" >&2; exit 1; }

is_checkout() {
    [[ -f "$1/Cargo.lock" && -f "$1/packages/tofu-cli/Cargo.toml" &&
        -f "$1/packages/tofu-server/Cargo.toml" && -f "$1/contracts/storage_v2.json" ]]
}

install_dir=
install_port=
key_file=
result_json=
no_update=false
no_launch=false
while (($#)); do
    case "$1" in
        --help|-h) usage; exit 0 ;;
        --dir|--port|--api-key-file|--result-json)
            [[ $# -ge 2 && -n "$2" && "$2" != --* ]] || usage_error "$1 requires a value"
            flag=$1 value=$2
            shift
            case "$flag" in
                --dir) install_dir=$value ;;
                --port) install_port=$value ;;
                --api-key-file) key_file=$value ;;
                --result-json) result_json=$value ;;
            esac ;;
        --dir=*|--port=*|--api-key-file=*|--result-json=*)
            flag=${1%%=*} value=${1#*=}
            [[ -n "$value" ]] || usage_error "$flag requires a value"
            case "$flag" in
                --dir) install_dir=$value ;;
                --port) install_port=$value ;;
                --api-key-file) key_file=$value ;;
                --result-json) result_json=$value ;;
            esac ;;
        --no-update) no_update=true ;;
        --no-launch) no_launch=true ;;
        --non-interactive|--skip-node|--skip-playwright) ;;
        --with-playwright) usage_error "Install Chromium separately or set TOFU_CHROMIUM" ;;
        --api-key|--api-key=*) usage_error 'Supply credentials with --api-key-file' ;;
        --use-conda|--env|--python|--no-tofudb|--reset-env|--with-docling)
            usage_error "$1 belongs to the retired environment installer" ;;
        *) usage_error "Unknown option: $1" ;;
    esac
    shift
done

if [[ -n "$install_port" ]]; then
    [[ $install_port =~ ^[0-9]{1,5}$ ]] &&
        ((10#$install_port > 0 && 10#$install_port <= 65535)) ||
        usage_error '--port must be between 1 and 65535'
    install_port=$((10#$install_port))
fi
if [[ -n "$key_file" ]]; then
    [[ -f "$key_file" && -r "$key_file" ]] || usage_error '--api-key-file must name a readable regular file'
    [[ $key_file = /* ]] || key_file="$PWD/$key_file"
fi
if [[ -z "$install_dir" ]]; then
    if is_checkout "$PWD"; then
        install_dir="$PWD"
    elif [[ -n "${BASH_SOURCE[0]:-}" ]] && is_checkout "$(dirname -- "$BASH_SOURCE")"; then
        install_dir=$(dirname -- "$BASH_SOURCE")
    else
        install_dir="$HOME/tofu"
    fi
fi
[[ "$install_dir" = /* ]] || install_dir="$PWD/$install_dir"
[[ "$install_dir" != / && "$install_dir" != *$'\n'* && "$install_dir" != *$'\r'* ]] ||
    usage_error '--dir must be a non-root path without newline characters'
if ! is_checkout "$install_dir" && [[ -e "$install_dir" ]]; then
    [[ -d "$install_dir" && -z "$(ls -A -- "$install_dir")" ]] ||
        fail 'The install directory must be empty or contain a complete native Tofu checkout'
fi
if [[ -n "$result_json" ]]; then
    [[ "$result_json" = /* ]] || result_json="$PWD/$result_json"
    [[ ! -e "$result_json" && ! -L "$result_json" ]] || usage_error '--result-json must name a new path'
    [[ -d "$(dirname -- "$result_json")" && -w "$(dirname -- "$result_json")" ]] ||
        usage_error '--result-json needs an existing, writable parent'
fi

install_phase=prerequisites
install_outcome=failed
install_log=
install_url=
installation_started=$SECONDS
write_receipt() {
    local code=$?
    [[ -n "$result_json" ]] || return "$code"
    node - "$result_json" "$code" "$install_outcome" "$install_phase" "$install_dir" "$install_log" \
        "$((SECONDS - installation_started))" "$install_url" <<'NODE' || { trap - EXIT; exit 1; }
const fs = require('node:fs');
const path = require('node:path');
const [destination, code, status, phase, install_dir, log, duration, url] = process.argv.slice(2);
const receipt = {
  schema: 1, exit_code: Number(code), status: code === '0' ? status : 'failed',
  phase, install_dir, url: url || null, log: log || null,
  duration_seconds: Number(duration),
};
const directory = fs.mkdtempSync(path.join(path.dirname(destination), '.tofu-receipt-'));
const temporary = path.join(directory, 'receipt');
try {
  fs.writeFileSync(temporary, JSON.stringify(receipt) + '\n', { flag: 'wx', mode: 0o600 });
  fs.linkSync(temporary, destination);
} finally {
  fs.rmSync(directory, { recursive: true, force: true });
}
NODE
    return "$code"
}
trap write_receipt EXIT

for command in git make cargo rustc node npm; do
    command -v "$command" >/dev/null || fail "Required tool not found: $command"
done
node_version="$(node --version 2>/dev/null || true)"
node_release="${node_version%%+*}"
[[ "$node_release" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] &&
    node -e 'const [maj, min] = process.versions.node.split(".").map(Number); process.exit((maj === 22 && min >= 12) || maj === 24 || maj >= 26 ? 0 : 1)' ||
    fail "A stable Node 22.12+, 24.x, or 26+ release is required (found ${node_version:-none})."
install_phase=checkout
if is_checkout "$install_dir"; then
    if ! "$no_update" &&
        checkout_root=$(git -C "$install_dir" rev-parse --show-toplevel 2>/dev/null) &&
        [[ "$install_dir" -ef "$checkout_root" ]]; then
        GIT_TERMINAL_PROMPT=0 git -C "$install_dir" pull --ff-only
    fi
elif [[ ! -e "$install_dir" || -d "$install_dir" && -z "$(ls -A -- "$install_dir")" ]]; then
    GIT_TERMINAL_PROMPT=0 git clone -- https://github.com/rangehow/ToFu.git "$install_dir"
else
    fail 'The install directory must be empty or contain a native Tofu checkout'
fi
cd -- "$install_dir"
install_dir="$(pwd -P)"
is_checkout "$install_dir" || fail 'The checkout is missing the native Tofu sources'
mkdir -p logs
install_log=$(mktemp "$install_dir/logs/install-native.XXXXXXXX")
exec > >(tee -a "$install_log") 2>&1
printf 'Installing Tofu from %s\n' "$install_dir"

install_phase=build
make build-native
install_phase=runtime
installer=(target/release/tofu install source --project "$install_dir")
[[ -z "$install_port" ]] || installer+=(--port "$install_port")
[[ -z "$key_file" ]] || installer+=(--api-key-file "$key_file")
if "$no_launch"; then
    installer+=(--no-launch)
fi
"${installer[@]}"
if "$no_launch"; then
    install_outcome=installed
else
    install_url=$(target/release/tofu ctl status --project "$install_dir" --json | node -e '
      const status = JSON.parse(require("node:fs").readFileSync(0, "utf8"));
      if (status.ready !== true || typeof status.applicationUrl !== "string") process.exit(1);
      process.stdout.write(status.applicationUrl);
    ')
    install_outcome=ready
fi
install_phase=done
