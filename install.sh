#!/usr/bin/env bash
# Install a verified prebuilt release when one exists, else build the source
# checkout, then hand storage/frontend/runtime preparation to the Rust CLI.
set -euo pipefail
umask 077

usage() {
    cat <<'USAGE'
Usage: install.sh [OPTIONS]

Install the native Tofu application. Prebuilt release archives are verified and
used when available; otherwise the locked source checkout is built.
Source builds require Git, a Rust toolchain, a C compiler, make, a stable
Node 22.12+/24+/26+ release and npm. Prebuilt installs need only curl/wget, tar
and a SHA-256 tool.

  --dir PATH           Install directory (the current checkout or ~/tofu)
  --version REF        Install a specific release tag (default: latest release)
  --source-only        Build from source even when a prebuilt archive exists
  --prebuilt-only      Fail instead of building when no prebuilt archive exists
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
version_ref=
no_update=false
no_launch=false
source_only=false
prebuilt_only=false
while (($#)); do
    case "$1" in
        --help|-h) usage; exit 0 ;;
        --dir|--port|--api-key-file|--result-json|--version)
            [[ $# -ge 2 && -n "$2" && "$2" != --* ]] || usage_error "$1 requires a value"
            flag=$1 value=$2
            shift
            case "$flag" in
                --dir) install_dir=$value ;;
                --port) install_port=$value ;;
                --api-key-file) key_file=$value ;;
                --result-json) result_json=$value ;;
                --version) version_ref=$value ;;
            esac ;;
        --dir=*|--port=*|--api-key-file=*|--result-json=*|--version=*)
            flag=${1%%=*} value=${1#*=}
            [[ -n "$value" ]] || usage_error "$flag requires a value"
            case "$flag" in
                --dir) install_dir=$value ;;
                --port) install_port=$value ;;
                --api-key-file) key_file=$value ;;
                --result-json) result_json=$value ;;
                --version) version_ref=$value ;;
            esac ;;
        --no-update) no_update=true ;;
        --no-launch) no_launch=true ;;
        --source-only) source_only=true ;;
        --prebuilt-only) prebuilt_only=true ;;
        --non-interactive|--skip-node|--skip-playwright) ;;
        --with-playwright) usage_error "Install Chromium separately or set TOFU_CHROMIUM" ;;
        --api-key|--api-key=*) usage_error 'Supply credentials with --api-key-file' ;;
        --use-conda|--env|--python|--no-tofudb|--reset-env|--with-docling)
            usage_error "$1 belongs to the retired environment installer" ;;
        *) usage_error "Unknown option: $1" ;;
    esac
    shift
done

if "$source_only" && "$prebuilt_only"; then
    usage_error '--source-only and --prebuilt-only are mutually exclusive'
fi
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
install_source=
install_log=
install_url=
installation_started=$SECONDS
json_escape() { printf '%s' "$1" | sed 's/\\/\\\\/g; s/"/\\"/g'; }
json_nullable() { if [[ -n "$1" ]]; then printf '"%s"' "$(json_escape "$1")"; else printf 'null'; fi; }
write_receipt() {
    local code=$?
    [[ -n "$result_json" ]] || return "$code"
    local status=failed
    ((code == 0)) && status=$install_outcome
    local launched=false
    [[ "$install_outcome" == ready ]] && launched=true
    local source_kind="${install_source:-unknown}"
    local payload
    payload=$(printf '{"schema":1,"exit_code":%s,"status":"%s","phase":"%s","install_dir":"%s","url":%s,"log":%s,"duration_seconds":%s,"source":"%s","launched":%s}' \
        "$code" "$(json_escape "$status")" "$(json_escape "$install_phase")" "$(json_escape "$install_dir")" \
        "$(json_nullable "$install_url")" "$(json_nullable "$install_log")" "$((SECONDS - installation_started))" \
        "$(json_escape "$source_kind")" "$launched")
    if ! (umask 077; printf '%s\n' "$payload" > "$result_json"); then
        trap - EXIT
        exit 1
    fi
    return "$code"
}
trap write_receipt EXIT

prebuilt_used=false
try_prebuilt() {
    local os arch asset url base tag tag_expected tag_actual tmp downloader
    os="$(uname -s | tr '[:upper:]' '[:lower:]')"
    case "$(uname -m)" in
        x86_64|amd64) arch=x86_64 ;;
        arm64|aarch64) arch=arm64 ;;
        *) return 1 ;;
    esac
    case "$os" in
        linux|darwin) ;;
        *) return 1 ;;
    esac
    asset="tofu-${os}-${arch}.tar.gz"
    if [[ -n "${TOFU_PREBUILT_URL:-}" ]]; then
        url="$TOFU_PREBUILT_URL"
    else
        base="${TOFU_RELEASES_BASE:-https://github.com/rangehow/ToFu/releases}"
        if [[ -n "$version_ref" ]]; then
            tag="$version_ref"
            [[ "$tag" == v* ]] || tag="v$tag"
            url="$base/download/$tag/$asset"
        else
            url="$base/latest/download/$asset"
        fi
    fi
    if command -v curl >/dev/null 2>&1; then
        downloader=curl
    elif command -v wget >/dev/null 2>&1; then
        downloader=wget
    else
        return 1
    fi
    command -v tar >/dev/null 2>&1 || return 1
    command -v sha256sum >/dev/null 2>&1 || command -v shasum >/dev/null 2>&1 || return 1
    tmp="$(mktemp -d)" || return 1
    printf 'Downloading %s\n' "$url"
    if [[ "$downloader" == curl ]]; then
        curl -fL --retry 3 --connect-timeout 15 -o "$tmp/$asset" "$url" 2>/dev/null &&
            curl -fL --retry 3 -o "$tmp/$asset.sha256" "$url.sha256" 2>/dev/null
    else
        wget -q --tries=2 --timeout=60 -O "$tmp/$asset" "$url" 2>/dev/null &&
            wget -q -O "$tmp/$asset.sha256" "$url.sha256" 2>/dev/null
    fi || { rm -rf "$tmp"; return 1; }
    tag_expected="$(awk 'NF {print $1; exit}' "$tmp/$asset.sha256" 2>/dev/null || true)"
    if command -v sha256sum >/dev/null 2>&1; then
        tag_actual="$(sha256sum "$tmp/$asset" | awk '{print $1}')"
    else
        tag_actual="$(shasum -a 256 "$tmp/$asset" | awk '{print $1}')"
    fi
    if [[ ! "$tag_expected" =~ ^[0-9a-f]{64}$ || "$tag_expected" != "$tag_actual" ]]; then
        printf 'Prebuilt archive checksum verification failed\n' >&2
        rm -rf "$tmp"
        return 1
    fi
    # Validate the archive in scratch space before touching an existing install.
    mkdir -p "$tmp/unpack"
    if ! tar -xzf "$tmp/$asset" -C "$tmp/unpack"; then
        printf 'Prebuilt archive extraction failed\n' >&2
        rm -rf "$tmp"
        return 1
    fi
    if ! is_checkout "$tmp/unpack" || [[ ! -x "$tmp/unpack/target/release/tofu" ]]; then
        printf 'Prebuilt archive is incomplete; ignoring it\n' >&2
        rm -rf "$tmp"
        return 1
    fi
    mkdir -p "$install_dir" || { rm -rf "$tmp"; return 1; }
    if ! tar -xzf "$tmp/$asset" -C "$install_dir"; then
        printf 'Prebuilt archive installation failed\n' >&2
        rm -rf "$tmp"
        return 1
    fi
    touch "$install_dir/.tofu-prebuilt"
    rm -rf "$tmp"
    return 0
}

install_phase=prebuilt
if ! "$source_only" &&
    { ! is_checkout "$install_dir" || [[ -f "$install_dir/.tofu-prebuilt" ]]; } &&
    { [[ ! -e "$install_dir" ]] || { [[ -d "$install_dir" ]] && [[ -z "$(ls -A -- "$install_dir")" ]]; } || [[ -f "$install_dir/.tofu-prebuilt" ]]; }; then
    if try_prebuilt; then
        prebuilt_used=true
        install_source=prebuilt
        printf 'Using the verified prebuilt release\n'
    elif "$prebuilt_only"; then
        fail 'No usable prebuilt release exists for this platform; rerun without --prebuilt-only to build from source'
    else
        printf 'No usable prebuilt release; building from source\n'
    fi
fi
if "$prebuilt_only" && ! "$prebuilt_used"; then
    fail '--prebuilt-only requires an empty target and a published release for this platform'
fi

if ! "$prebuilt_used"; then
    install_source=source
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
        if ! "$no_update" && [[ -z "$version_ref" ]] &&
            checkout_root=$(git -C "$install_dir" rev-parse --show-toplevel 2>/dev/null) &&
            [[ "$install_dir" -ef "$checkout_root" ]]; then
            GIT_TERMINAL_PROMPT=0 git -C "$install_dir" pull --ff-only
        fi
    elif [[ ! -e "$install_dir" || -d "$install_dir" && -z "$(ls -A -- "$install_dir")" ]]; then
        if [[ -n "$version_ref" ]]; then
            GIT_TERMINAL_PROMPT=0 git clone --branch "$version_ref" -- https://github.com/rangehow/ToFu.git "$install_dir"
        else
            GIT_TERMINAL_PROMPT=0 git clone -- https://github.com/rangehow/ToFu.git "$install_dir"
        fi
    else
        fail 'The install directory must be empty or contain a native Tofu checkout'
    fi
fi

cd -- "$install_dir"
install_dir="$(pwd -P)"
is_checkout "$install_dir" || fail 'The checkout is missing the native Tofu sources'
mkdir -p logs
install_log=$(mktemp "$install_dir/logs/install-native.XXXXXXXX")
exec > >(tee -a "$install_log") 2>&1
printf 'Installing Tofu from %s (%s)\n' "$install_dir" "${install_source:-unknown}"

if ! "$prebuilt_used"; then
    rm -f "$install_dir/.tofu-prebuilt"
    install_phase=build
    make build-native
fi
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
