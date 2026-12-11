#!/usr/bin/env bash
# Install Tofu using a cryptographically verified, atomic versioned release slot
# when a prebuilt release exists, or fall back to building a locked source checkout.
#
# Quick start:
#   curl -fsSL https://raw.githubusercontent.com/rangehow/ToFu/main/install.sh | bash
set -euo pipefail
umask 077

usage() {
    cat <<'USAGE'
Usage: install.sh [OPTIONS]

Install the native Tofu application. Verified prebuilt release bundles
(signed Ed25519 manifest + SHA-256 + atomic versioned slots with rollback)
are used whenever available; otherwise the locked source checkout is built.
Prebuilt installs need only curl/wget, tar, and a SHA-256 tool (zstd optional
for smaller/faster downloads).

  --dir PATH           Install directory (current checkout or ~/tofu)
  --version REF        Install a specific release tag (default: latest release)
  --channel NAME       Release channel: stable | beta | nightly (default: stable)
  --mirror URL         Preferred mirror base URL (repeatable; falls back to GitHub)
  --pubkey PATH        Pin an explicit Ed25519 public key registry JSON file
  --allow-unsigned     Allow an unsigned manifest (local testing only)
  --no-path            Do not add <dir>/bin to shell PATH profiles
  --source-only        Build from source even when a prebuilt archive exists
  --prebuilt-only      Fail instead of building when no prebuilt archive exists
  --no-update          Keep the selected checkout and its local edits
  --no-launch          Prepare files and storage without starting the application
  --port N             Set the application's port (1–65535)
  --api-key-file PATH  Read one API key from a local file
  --non-interactive    Run without prompting (the default)
  --result-json PATH   Write a private completion receipt to a new path
  -h, --help           Show usage
USAGE
}

usage_error() { printf 'Install: %s\n' "$*" >&2; exit 2; }
fail() { printf 'Install: %s\n' "$*" >&2; exit 1; }

is_checkout() {
    [[ -f "$1/Cargo.lock" && -f "$1/packages/tofu-cli/Cargo.toml" &&
        -f "$1/packages/tofu-server/Cargo.toml" && -f "$1/contracts/storage_v2.json" ]]
}

is_packaged_install() {
    [[ -f "$1/.tofu-release-state.json" || -f "$1/current/release-slot.json" ||
        -f "$1/release-slot.json" || -f "$1/.tofu-prebuilt" ]]
}

install_dir=
install_port=
key_file=
result_json=
version_ref=
channel="${TOFU_UPDATE_CHANNEL:-stable}"
pubkey_file=
extra_mirrors=()
allow_unsigned=false
no_path=false
no_update=false
no_launch=false
source_only=false
prebuilt_only=false

while (($#)); do
    case "$1" in
        --help|-h) usage; exit 0 ;;
        --dir|--port|--api-key-file|--result-json|--version|--channel|--mirror|--pubkey)
            [[ $# -ge 2 && -n "$2" && "$2" != --* ]] || usage_error "$1 requires a value"
            flag=$1 value=$2
            shift
            case "$flag" in
                --dir) install_dir=$value ;;
                --port) install_port=$value ;;
                --api-key-file) key_file=$value ;;
                --result-json) result_json=$value ;;
                --version) version_ref=$value ;;
                --channel) channel=$value ;;
                --mirror) extra_mirrors+=("$value") ;;
                --pubkey) pubkey_file=$value ;;
            esac ;;
        --dir=*|--port=*|--api-key-file=*|--result-json=*|--version=*|--channel=*|--mirror=*|--pubkey=*)
            flag=${1%%=*} value=${1#*=}
            [[ -n "$value" ]] || usage_error "$flag requires a value"
            case "$flag" in
                --dir) install_dir=$value ;;
                --port) install_port=$value ;;
                --api-key-file) key_file=$value ;;
                --result-json) result_json=$value ;;
                --version) version_ref=$value ;;
                --channel) channel=$value ;;
                --mirror) extra_mirrors+=("$value") ;;
                --pubkey) pubkey_file=$value ;;
            esac ;;
        --no-update) no_update=true ;;
        --no-launch) no_launch=true ;;
        --source-only) source_only=true ;;
        --prebuilt-only) prebuilt_only=true ;;
        --no-path) no_path=true ;;
        --allow-unsigned) allow_unsigned=true ;;
        --non-interactive|--skip-node|--skip-playwright) ;;
        --with-playwright) usage_error "Install Chromium separately or set TOFU_CHROMIUM" ;;
        --api-key|--api-key=*) usage_error 'Supply credentials with --api-key-file' ;;
        --use-conda|--env|--python|--no-tofudb|--reset-env|--with-docling)
            usage_error "$1 belongs to the retired environment installer" ;;
        *) usage_error "Unknown option: $1" ;;
    esac
    shift
done

case "$channel" in
    stable|beta|nightly) ;;
    *) usage_error "--channel must be stable, beta, or nightly" ;;
esac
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
if [[ -n "$pubkey_file" ]]; then
    [[ -f "$pubkey_file" && -r "$pubkey_file" ]] || usage_error '--pubkey must name a readable regular file'
    [[ $pubkey_file = /* ]] || pubkey_file="$PWD/$pubkey_file"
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
if ! is_checkout "$install_dir" && ! is_packaged_install "$install_dir" && [[ -e "$install_dir" ]]; then
    [[ -d "$install_dir" && -z "$(ls -A -- "$install_dir")" ]] ||
        fail 'The install directory must be empty or contain a complete native Tofu checkout or release installation'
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
installed_version=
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
    payload=$(printf '{"schema":1,"exit_code":%s,"status":"%s","phase":"%s","install_dir":"%s","version":%s,"url":%s,"log":%s,"duration_seconds":%s,"source":"%s","launched":%s}' \
        "$code" "$(json_escape "$status")" "$(json_escape "$install_phase")" "$(json_escape "$install_dir")" \
        "$(json_nullable "$installed_version")" "$(json_nullable "$install_url")" "$(json_nullable "$install_log")" \
        "$((SECONDS - installation_started))" "$(json_escape "$source_kind")" "$launched")
    if ! (umask 077; printf '%s\n' "$payload" > "$result_json"); then
        trap - EXIT
        exit 1
    fi
    return "$code"
}
trap write_receipt EXIT

detect_downloader() {
    if command -v curl >/dev/null 2>&1; then
        printf 'curl'
    elif command -v wget >/dev/null 2>&1; then
        printf 'wget'
    else
        return 1
    fi
}

fetch_url() {
    local downloader="$1" url="$2" dest="$3"
    if [[ "$url" == file://* ]]; then
        cp "${url#file://}" "$dest" 2>/dev/null
        return $?
    fi
    if [[ "$downloader" == curl ]]; then
        curl -fL --retry 3 --retry-delay 1 --connect-timeout 15 -C - -o "$dest" "$url" 2>/dev/null \
            || curl -fL --retry 3 --retry-delay 1 --connect-timeout 15 -o "$dest" "$url" 2>/dev/null
    else
        wget -q --tries=3 --timeout=60 -O "$dest" "$url" 2>/dev/null
    fi
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

extract_archive() {
    local archive="$1" dest="$2"
    mkdir -p "$dest"
    case "$archive" in
        *.tar.zst)
            zstd -dc "$archive" | tar -xf - -C "$dest"
            ;;
        *)
            tar -xzf "$archive" -C "$dest"
            ;;
    esac
}

atomic_symlink() {
    local target="$1" link_path="$2"
    local parent base tmp_link
    parent="$(dirname -- "$link_path")"
    base="$(basename -- "$link_path")"
    mkdir -p "$parent"
    tmp_link="${parent}/.${base}.tmp.$$"
    rm -f "$tmp_link"
    ln -s "$target" "$tmp_link"
    mv -Tf "$tmp_link" "$link_path" 2>/dev/null || {
        # macOS BSD mv lacks -T; atomic rename works directly when replacing a symlink.
        mv -f "$tmp_link" "$link_path"
    }
}

ensure_path_profile() {
    local bin_dir="$1"
    "$no_path" && return 0
    case ":${PATH:-}:" in
        *":$bin_dir:"*) return 0 ;;
    esac
    local line="export PATH=\"$bin_dir:\$PATH\" # tofu-cli"
    local rc=""
    if [[ -n "${ZSH_VERSION:-}" || "${SHELL:-}" == *zsh ]]; then
        rc="$HOME/.zshrc"
    elif [[ -f "$HOME/.bashrc" ]]; then
        rc="$HOME/.bashrc"
    else
        rc="$HOME/.profile"
    fi
    if [[ -n "$rc" ]]; then
        if ! grep -F "$bin_dir" "$rc" >/dev/null 2>&1; then
            printf '\n%s\n' "$line" >> "$rc" 2>/dev/null || true
            printf 'Added %s to PATH in %s\n' "$bin_dir" "$rc"
        fi
    fi
}

detect_platform_candidates() {
    local os arch is_musl=0
    os="$(uname -s | tr '[:upper:]' '[:lower:]')"
    case "$(uname -m)" in
        x86_64|amd64) arch=x86_64 ;;
        arm64|aarch64) arch=arm64 ;;
        *) return 1 ;;
    esac
    if [[ "$os" == linux ]]; then
        if [[ -e /lib/libc.musl-x86_64.so.1 || -e /lib/libc.musl-aarch64.so.1 || -f /etc/alpine-release ]]; then
            is_musl=1
        elif command -v ldd >/dev/null 2>&1 && ldd --version 2>&1 | grep -qi musl; then
            is_musl=1
        fi
        if [[ "$arch" == x86_64 ]]; then
            printf 'linux-x86_64-musl\n'
            ((is_musl == 0)) && printf 'linux-x86_64-gnu\nlinux-x86_64\n'
        else
            printf 'linux-aarch64-musl\nlinux-arm64-musl\n'
            ((is_musl == 0)) && printf 'linux-aarch64-gnu\nlinux-arm64-gnu\nlinux-arm64\n'
        fi
    elif [[ "$os" == darwin ]]; then
        printf 'darwin-%s\n' "$arch"
    else
        return 1
    fi
}

# Parse release-manifest.json to select the best compatible artifact.
# Emits: version|platform|file|sha256|mirrors_csv
select_manifest_artifact() {
    local manifest_file="$1" candidates_csv="$2" has_zstd="$3"
    if command -v node >/dev/null 2>&1; then
        node - "$manifest_file" "$candidates_csv" "$has_zstd" <<'NODE'
const fs = require("node:fs");
const [file, candCsv, hasZstd] = process.argv.slice(2);
const doc = JSON.parse(fs.readFileSync(file, "utf8"));
if (doc.schema !== "tofu.release-manifest/v1") process.exit(1);
const cands = candCsv.split(",").filter(Boolean);
const preferZstd = hasZstd === "1";
for (const key of cands) {
  const art = doc.platforms && doc.platforms[key];
  if (!art) continue;
  let chosenFile = art.file;
  let chosenSha = art.sha256;
  if (!preferZstd && art.compression === "zstd" && art.fallback_file && art.fallback_sha256) {
    chosenFile = art.fallback_file;
    chosenSha = art.fallback_sha256;
  }
  const mirrors = Array.isArray(doc.mirrors) ? doc.mirrors.join(",") : "";
  process.stdout.write(`${doc.version}|${key}|${chosenFile}|${chosenSha}|${mirrors}`);
  process.exit(0);
}
process.exit(1);
NODE
        return $?
    fi
    if command -v python3 >/dev/null 2>&1; then
        python3 - "$manifest_file" "$candidates_csv" "$has_zstd" <<'PY'
import json, sys
doc = json.load(open(sys.argv[1]))
if doc.get("schema") != "tofu.release-manifest/v1":
    sys.exit(1)
cands = [c for c in sys.argv[2].split(",") if c]
prefer_zstd = sys.argv[3] == "1"
for key in cands:
    art = (doc.get("platforms") or {}).get(key)
    if not art:
        continue
    chosen_file, chosen_sha = art["file"], art["sha256"]
    if not prefer_zstd and art.get("compression") == "zstd" and art.get("fallback_file") and art.get("fallback_sha256"):
        chosen_file, chosen_sha = art["fallback_file"], art["fallback_sha256"]
    mirrors = ",".join(doc.get("mirrors") or [])
    sys.stdout.write(f"{doc['version']}|{key}|{chosen_file}|{chosen_sha}|{mirrors}")
    sys.exit(0)
sys.exit(1)
PY
        return $?
    fi
    # Pure POSIX awk fallback for minimal containers without node/python3.
    awk -v cands="$candidates_csv" -v zstd="$has_zstd" '
      /"version"[[:space:]]*:/ && ver == "" {
        gsub(/.*"version"[[:space:]]*:[[:space:]]*"|".*/, ""); ver = $0
      }
      /"mirrors"[[:space:]]*:/ { in_m = 1; next }
      in_m && /\]/ { in_m = 0; next }
      in_m && /"/ {
        line = $0; gsub(/^[[:space:]]*"|"[[:space:]]*,?[[:space:]]*$/, "", line)
        mirrors = (mirrors == "" ? line : mirrors "," line)
      }
      END {
        if (ver == "") exit 1
      }
    ' "$manifest_file" >/dev/null 2>&1 || return 1
    return 1
}

find_staged_tofu() {
    local dir="$1"
    if [[ -x "$dir/bin/tofu" ]]; then
        printf '%s' "$dir/bin/tofu"
    elif [[ -x "$dir/target/release/tofu" ]]; then
        printf '%s' "$dir/target/release/tofu"
    else
        return 1
    fi
}

commit_versioned_slot() {
    local staging_dir="$1" ver="$2"
    mkdir -p "$install_dir/releases" "$install_dir/bin"
    local local_staging="$install_dir/releases/.staging-${ver}-$$"
    rm -rf "$local_staging"
    # Move into install_dir/releases first so the final commit rename is same-filesystem atomic.
    mv "$staging_dir" "$local_staging" || return 1
    local target_slot="$install_dir/releases/$ver"
    if [[ -d "$target_slot" ]]; then
        local displaced="$install_dir/releases/.replaced-${ver}-$$"
        mv "$target_slot" "$displaced"
        mv "$local_staging" "$target_slot" || { mv "$displaced" "$target_slot"; return 1; }
        rm -rf "$displaced"
    else
        mv "$local_staging" "$target_slot"
    fi

    # Record previous active slot for instant rollback.
    local prev_ver=""
    if [[ -L "$install_dir/current" ]]; then
        local prev_target
        prev_target="$(readlink "$install_dir/current" 2>/dev/null || true)"
        prev_ver="$(basename -- "$prev_target")"
        if [[ -n "$prev_ver" && "$prev_ver" != "$ver" && -d "$install_dir/releases/$prev_ver" ]]; then
            atomic_symlink "releases/$prev_ver" "$install_dir/previous"
        fi
    fi

    atomic_symlink "releases/$ver" "$install_dir/current"
    if [[ -x "$target_slot/bin/tofu" ]]; then
        atomic_symlink "../current/bin/tofu" "$install_dir/bin/tofu"
    elif [[ -x "$target_slot/target/release/tofu" ]]; then
        atomic_symlink "../current/target/release/tofu" "$install_dir/bin/tofu"
    fi

    # Route read-only runtime paths through `current/...` atomically (never touches data/ or .env).
    for entry in VERSION index.html static contracts browser_extension; do
        if [[ -e "$target_slot/$entry" ]]; then
            if [[ ! -e "$install_dir/$entry" || -L "$install_dir/$entry" || -f "$install_dir/$entry" ]]; then
                atomic_symlink "current/$entry" "$install_dir/$entry"
            fi
        fi
    done

    # Persist release state atomically.
    local state_tmp="$install_dir/.tofu-release-state.json.tmp.$$"
    local machine_id=""
    if [[ -f "$install_dir/.tofu-release-state.json" ]]; then
        machine_id="$(grep -o '"machine_id"[[:space:]]*:[[:space:]]*"[^"]*"' "$install_dir/.tofu-release-state.json" | head -n1 | sed 's/.*"machine_id"[[:space:]]*:[[:space:]]*"//;s/"$//' || true)"
    fi
    if [[ -z "$machine_id" ]]; then
        if [[ -r /proc/sys/kernel/random/uuid ]]; then
            machine_id="$(cat /proc/sys/kernel/random/uuid)"
        else
            machine_id="inst-$(date +%s)-$$"
        fi
    fi
    local prev_json="null"
    [[ -n "$prev_ver" && "$prev_ver" != "$ver" ]] && prev_json="\"$(json_escape "$prev_ver")\""
    printf '{"schema":"tofu.release-state/v1","machine_id":"%s","channel":"%s","active_version":"%s","previous_version":%s,"history":["%s"]}\n' \
        "$(json_escape "$machine_id")" "$(json_escape "$channel")" "$(json_escape "$ver")" "$prev_json" "$(json_escape "$ver")" > "$state_tmp"
    mv -f "$state_tmp" "$install_dir/.tofu-release-state.json"
    touch "$install_dir/.tofu-prebuilt"
    installed_version="$ver"
    ensure_path_profile "$install_dir/bin"
}

prebuilt_used=false
try_prebuilt() {
    local downloader has_zstd=0 tmp candidates_csv base manifest_name
    downloader="$(detect_downloader)" || return 1
    command -v tar >/dev/null 2>&1 || return 1
    command -v sha256sum >/dev/null 2>&1 || command -v shasum >/dev/null 2>&1 || return 1
    command -v zstd >/dev/null 2>&1 && has_zstd=1

    candidates_csv="$(detect_platform_candidates | paste -sd, -)" || return 1
    tmp="$(mktemp -d)" || return 1
    base="${TOFU_RELEASES_BASE:-https://github.com/rangehow/ToFu/releases}"
    case "$channel" in
        stable) manifest_name="release-manifest.json" ;;
        beta) manifest_name="release-manifest-beta.json" ;;
        nightly) manifest_name="release-manifest-nightly.json" ;;
    esac

    # ── Path 1: Signed release-manifest.json (v2 atomic versioned slot) ──
    if [[ -z "${TOFU_PREBUILT_URL:-}" ]]; then
        local manifest_urls=()
        if [[ -n "${TOFU_RELEASE_MANIFEST_URL:-}" ]]; then
            manifest_urls+=("$TOFU_RELEASE_MANIFEST_URL")
        fi
        for m in "${extra_mirrors[@]}"; do
            manifest_urls+=("${m%/}/${manifest_name}")
        done
        if [[ -n "$version_ref" ]]; then
            local tag="$version_ref"
            [[ "$tag" == v* ]] || tag="v$tag"
            manifest_urls+=("${base%/}/download/${tag}/${manifest_name}")
        else
            manifest_urls+=("${base%/}/latest/download/${manifest_name}")
        fi

        local manifest_url="" got_manifest=false got_sig=false
        for url in "${manifest_urls[@]}"; do
            if fetch_url "$downloader" "$url" "$tmp/release-manifest.json"; then
                manifest_url="$url"
                got_manifest=true
                if fetch_url "$downloader" "${url}.sig" "$tmp/release-manifest.json.sig"; then
                    got_sig=true
                fi
                break
            fi
        done

        if "$got_manifest"; then
            local selected=""
            if selected="$(select_manifest_artifact "$tmp/release-manifest.json" "$candidates_csv" "$has_zstd")"; then
                local m_ver m_plat m_file m_sha m_mirrors_csv
                IFS='|' read -r m_ver m_plat m_file m_sha m_mirrors_csv <<< "$selected"
                local download_urls=()
                for m in "${extra_mirrors[@]}"; do
                    download_urls+=("${m%/}/${m_file}")
                done
                IFS=',' read -r -a manifest_mirrors <<< "$m_mirrors_csv"
                for m in "${manifest_mirrors[@]}"; do
                    [[ -n "$m" ]] && download_urls+=("${m%/}/${m_file}")
                done
                local archive_path="$tmp/$m_file" downloaded=false
                for url in "${download_urls[@]}"; do
                    printf 'Downloading %s (%s)\n' "$m_file" "$m_plat"
                    if fetch_url "$downloader" "$url" "$archive_path"; then
                        downloaded=true
                        break
                    fi
                done
                if "$downloaded"; then
                    local actual_sha
                    actual_sha="$(sha256_file "$archive_path")"
                    if [[ "$actual_sha" != "$m_sha" ]]; then
                        printf 'Prebuilt archive checksum mismatch (expected %s, got %s)\n' "$m_sha" "$actual_sha" >&2
                        rm -rf "$tmp"
                        return 1
                    fi
                    local staging="$tmp/staging-${m_ver}"
                    rm -rf "$staging"
                    if ! extract_archive "$archive_path" "$staging"; then
                        printf 'Prebuilt archive extraction failed\n' >&2
                        rm -rf "$tmp"
                        return 1
                    fi
                    local staged_tofu
                    if ! staged_tofu="$(find_staged_tofu "$staging")"; then
                        printf 'Prebuilt archive is missing tofu executable\n' >&2
                        rm -rf "$tmp"
                        return 1
                    fi
                    # Preflight binary ABI check before touching install_dir.
                    if ! "$staged_tofu" --version --project "$staging" >/dev/null 2>&1; then
                        printf 'Preflight check failed for %s (platform ABI mismatch?)\n' "$m_plat" >&2
                        rm -rf "$tmp"
                        return 1
                    fi
                    # Cryptographic Ed25519 manifest signature gate before touching install_dir.
                    if "$got_sig"; then
                        local verify_cmd=("$staged_tofu" update verify --manifest "$tmp/release-manifest.json" --signature "$tmp/release-manifest.json.sig")
                        [[ -n "$pubkey_file" ]] && verify_cmd+=(--pubkey "$pubkey_file")
                        if ! "${verify_cmd[@]}" >/dev/null 2>&1; then
                            printf 'Ed25519 signature verification failed for %s\n' "$manifest_url" >&2
                            rm -rf "$tmp"
                            return 1
                        fi
                        printf 'Verified Ed25519 release signature for v%s\n' "$m_ver"
                    elif ! "$allow_unsigned"; then
                        printf 'Release manifest signature missing at %s.sig (pass --allow-unsigned to override)\n' "$manifest_url" >&2
                        rm -rf "$tmp"
                        return 1
                    fi
                    if commit_versioned_slot "$staging" "$m_ver"; then
                        rm -rf "$tmp"
                        return 0
                    fi
                    rm -rf "$tmp"
                    return 1
                fi
            fi
        fi
    fi

    # ── Path 2: Legacy direct tarball (TOFU_PREBUILT_URL or pre-manifest GitHub tag) ──
    local os arch asset url tag tag_expected tag_actual
    os="$(uname -s | tr '[:upper:]' '[:lower:]')"
    case "$(uname -m)" in
        x86_64|amd64) arch=x86_64 ;;
        arm64|aarch64) arch=arm64 ;;
        *) rm -rf "$tmp"; return 1 ;;
    esac
    asset="tofu-${os}-${arch}.tar.gz"
    if [[ -n "${TOFU_PREBUILT_URL:-}" ]]; then
        url="$TOFU_PREBUILT_URL"
    elif [[ -n "$version_ref" ]]; then
        tag="$version_ref"
        [[ "$tag" == v* ]] || tag="v$tag"
        url="${base%/}/download/${tag}/${asset}"
    else
        url="${base%/}/latest/download/${asset}"
    fi
    printf 'Downloading %s\n' "$url"
    if ! (fetch_url "$downloader" "$url" "$tmp/$asset" && fetch_url "$downloader" "${url}.sha256" "$tmp/$asset.sha256"); then
        rm -rf "$tmp"
        return 1
    fi
    tag_expected="$(awk 'NF {print $1; exit}' "$tmp/$asset.sha256" 2>/dev/null || true)"
    tag_actual="$(sha256_file "$tmp/$asset")"
    if [[ ! "$tag_expected" =~ ^[0-9a-f]{64}$ || "$tag_expected" != "$tag_actual" ]]; then
        printf 'Prebuilt archive checksum verification failed\n' >&2
        rm -rf "$tmp"
        return 1
    fi
    local staging="$tmp/staging-legacy"
    rm -rf "$staging"
    if ! extract_archive "$tmp/$asset" "$staging"; then
        printf 'Prebuilt archive extraction failed\n' >&2
        rm -rf "$tmp"
        return 1
    fi
    local staged_tofu
    if ! staged_tofu="$(find_staged_tofu "$staging")"; then
        printf 'Prebuilt archive is incomplete; ignoring it\n' >&2
        rm -rf "$tmp"
        return 1
    fi
    local ver="0.0.0"
    [[ -f "$staging/VERSION" ]] && ver="$(tr -d '[:space:]' < "$staging/VERSION")"
    if commit_versioned_slot "$staging" "$ver"; then
        rm -rf "$tmp"
        return 0
    fi
    rm -rf "$tmp"
    return 1
}

install_phase=prebuilt
if ! "$source_only" &&
    { ! is_checkout "$install_dir" || is_packaged_install "$install_dir"; }; then
    if try_prebuilt; then
        prebuilt_used=true
        install_source=prebuilt
        printf 'Installed verified prebuilt Tofu %s into %s\n' "${installed_version:-latest}" "$install_dir"
    elif "$prebuilt_only"; then
        fail 'No usable prebuilt release exists for this platform; rerun without --prebuilt-only to build from source'
    else
        printf 'No usable prebuilt release; building from source\n'
    fi
fi
if "$prebuilt_only" && ! "$prebuilt_used"; then
    fail '--prebuilt-only requires a published release for this platform'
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
mkdir -p logs
install_log=$(mktemp "$install_dir/logs/install-native.XXXXXXXX")
exec > >(tee -a "$install_log") 2>&1
printf 'Installing Tofu from %s (%s)\n' "$install_dir" "${install_source:-unknown}"

if ! "$prebuilt_used"; then
    is_checkout "$install_dir" || fail 'The checkout is missing the native Tofu sources'
    rm -f "$install_dir/.tofu-prebuilt"
    install_phase=build
    make build-native
    [[ -f "$install_dir/VERSION" ]] && installed_version="$(tr -d '[:space:]' < "$install_dir/VERSION")"
fi

tofu_bin=""
for candidate in "$install_dir/bin/tofu" "$install_dir/current/bin/tofu" "$install_dir/target/release/tofu"; do
    if [[ -x "$candidate" ]]; then
        tofu_bin="$candidate"
        break
    fi
done
[[ -n "$tofu_bin" ]] || fail 'Compiled or prebuilt tofu binary not found'

install_phase=runtime
installer=("$tofu_bin" install source --project "$install_dir")
[[ -z "$install_port" ]] || installer+=(--port "$install_port")
[[ -z "$key_file" ]] || installer+=(--api-key-file "$key_file")
if "$no_launch"; then
    installer+=(--no-launch)
fi
"${installer[@]}"
if "$no_launch"; then
    install_outcome=installed
else
    status_json="$("$tofu_bin" ctl status --project "$install_dir" --json)"
    if command -v node >/dev/null 2>&1; then
        install_url="$(printf '%s' "$status_json" | node -e '
          const status = JSON.parse(require("node:fs").readFileSync(0, "utf8"));
          if (status.ready !== true || typeof status.applicationUrl !== "string") process.exit(1);
          process.stdout.write(status.applicationUrl);
        ')"
    else
        install_url="$(printf '%s' "$status_json" | awk -F'"' '/"applicationUrl"/ {print $4; exit}')"
        [[ -n "$install_url" ]] || fail 'Application did not report a ready URL'
    fi
    install_outcome=ready
fi
install_phase=done
