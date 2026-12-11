#!/usr/bin/env bash
# Package lean Tofu release archives (.tar.zst + .tar.gz + frontend delta) and
# assemble/sign the unified `release-manifest.json` (`tofu.release-manifest/v1`).
#
# Subcommands:
#   scripts/package_release.sh bundle --platform <KEY> --version <VER> --out <DIR>
#       [--profile dist|release] [--bin-dir DIR] [--min-glibc VER]
#   scripts/package_release.sh manifest --version <VER> --tag <TAG> --in-dir <DIR>
#       --out <MANIFEST_JSON> [--channel stable|beta|nightly] [--mirror URL]...
#       [--rollout 0-100] [--min-supported VER] [--sign-secret PATH] [--tofu-bin PATH]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

file_size_of() {
  if stat -c%s "$1" >/dev/null 2>&1; then
    stat -c%s "$1"
  else
    stat -f%z "$1"
  fi
}

cmd_bundle() {
  local platform="" version="" out="" profile="dist" bin_dir="" min_glibc=""
  while [[ "$#" -gt 0 ]]; do
    case "$1" in
      --platform) platform="${2:?}"; shift 2 ;;
      --version) version="${2:?}"; shift 2 ;;
      --out) out="${2:?}"; shift 2 ;;
      --profile) profile="${2:?}"; shift 2 ;;
      --bin-dir) bin_dir="${2:?}"; shift 2 ;;
      --min-glibc) min_glibc="${2:?}"; shift 2 ;;
      *) echo "unknown bundle option: $1" >&2; exit 2 ;;
    esac
  done
  [[ -n "$platform" && -n "$version" && -n "$out" ]] || {
    echo "bundle requires --platform, --version, and --out" >&2
    exit 2
  }
  mkdir -p "$out"
  out="$(cd "$out" && pwd)"

  local stage="$out/stage-${platform}"
  local stage_args=(--profile "$profile")
  [[ -n "$bin_dir" ]] && stage_args+=(--bin-dir "$bin_dir")
  bash "$ROOT/scripts/stage_native_bundle.sh" "${stage_args[@]}" "$stage" "$version"

  local exe_suffix=""
  [[ "$platform" == windows-* ]] && exe_suffix=".exe"

  # Produce the lightweight standalone frontend delta archive FIRST so its sha256
  # can be embedded into `$stage/release-slot.json` inside the platform bundle.
  local fe_stage="$out/stage-frontend"
  rm -rf "$fe_stage"
  mkdir -p "$fe_stage"
  cp -a "$stage/static" "$fe_stage/"
  [[ -f "$stage/index.html" ]] && cp -a "$stage/index.html" "$fe_stage/"

  local fe_gz="tofu-frontend-${version}.tar.gz"
  tar -C "$fe_stage" -czf "$out/$fe_gz" .
  local fe_gz_sha fe_gz_size
  fe_gz_sha="$(sha256_of "$out/$fe_gz")"
  fe_gz_size="$(file_size_of "$out/$fe_gz")"
  printf '%s  %s\n' "$fe_gz_sha" "$fe_gz" > "$out/${fe_gz}.sha256"

  local fe_primary="$fe_gz" fe_primary_sha="$fe_gz_sha" fe_primary_size="$fe_gz_size" fe_primary_comp="gzip"
  local fe_fb="" fe_fb_sha="" fe_fb_size="" fe_fb_comp=""
  if command -v zstd >/dev/null 2>&1; then
    local fe_zst="tofu-frontend-${version}.tar.zst"
    tar -C "$fe_stage" -cf - . | zstd -T0 -19 -q -o "$out/$fe_zst"
    fe_primary="$fe_zst"
    fe_primary_sha="$(sha256_of "$out/$fe_zst")"
    fe_primary_size="$(file_size_of "$out/$fe_zst")"
    fe_primary_comp="zstd"
    printf '%s  %s\n' "$fe_primary_sha" "$fe_zst" > "$out/${fe_zst}.sha256"
    fe_fb="$fe_gz"
    fe_fb_sha="$fe_gz_sha"
    fe_fb_size="$fe_gz_size"
    fe_fb_comp="gzip"
  fi

  # Embed slot metadata (`release-slot.json`) inside the staged bundle so fresh
  # `install.sh` / `install.ps1` / Homebrew / Scoop installs immediately carry
  # binary digests + `frontend_sha256` for delta frontend-only hot updates.
  node - "$stage" "$version" "$platform" "$exe_suffix" "$fe_primary_sha" <<'NODE'
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");

const [stage, version, platform, exeSuffix, frontendSha] = process.argv.slice(2);
const binaries = {};
for (const name of ["tofu", "tofu-server", "tofu-db", "tofu-sql-authority", "tofu-overleaf-mcp", "tofu-node"]) {
  const full = path.join(stage, "bin", name + exeSuffix);
  if (fs.existsSync(full)) {
    const data = fs.readFileSync(full);
    binaries[name] = {
      sha256: crypto.createHash("sha256").update(data).digest("hex"),
      size: data.length,
    };
  }
}
const slotMeta = {
  schema: "tofu.release-slot/v1",
  version,
  tag: version.startsWith("v") ? version : "v" + version,
  channel: "stable",
  platform,
  frontend_sha256: frontendSha,
  installed_at_unix: Math.floor(Date.now() / 1000),
  binaries,
};
fs.writeFileSync(path.join(stage, "release-slot.json"), JSON.stringify(slotMeta, null, 2) + "\n");
NODE

  local base="tofu-${version}-${platform}"
  local primary_file="" primary_sha="" primary_size="" primary_comp=""
  local fallback_file="" fallback_sha="" fallback_size="" fallback_comp=""

  if [[ "$platform" == windows-* ]]; then
    primary_file="${base}.zip"
    primary_comp="zip"
    rm -f "$out/$primary_file"
    if command -v pwsh >/dev/null 2>&1 || command -v powershell >/dev/null 2>&1; then
      local ps="pwsh"
      command -v pwsh >/dev/null 2>&1 || ps="powershell"
      local stage_win out_win
      stage_win="$(cygpath -w "$stage")"
      out_win="$(cygpath -w "$out/$primary_file")"
      "$ps" -NoProfile -NonInteractive -Command "Compress-Archive -Path '${stage_win}\\*' -DestinationPath '${out_win}' -Force"
    else
      (cd "$stage" && zip -qr "$out/$primary_file" .)
    fi
    primary_sha="$(sha256_of "$out/$primary_file")"
    primary_size="$(file_size_of "$out/$primary_file")"
    printf '%s  %s\n' "$primary_sha" "$primary_file" > "$out/${primary_file}.sha256"
  else
    local gz_file="${base}.tar.gz"
    tar -C "$stage" -czf "$out/$gz_file" .
    local gz_sha gz_size
    gz_sha="$(sha256_of "$out/$gz_file")"
    gz_size="$(file_size_of "$out/$gz_file")"
    printf '%s  %s\n' "$gz_sha" "$gz_file" > "$out/${gz_file}.sha256"

    if command -v zstd >/dev/null 2>&1; then
      local zst_file="${base}.tar.zst"
      tar -C "$stage" -cf - . | zstd -T0 -19 -q -o "$out/$zst_file"
      local zst_sha zst_size
      zst_sha="$(sha256_of "$out/$zst_file")"
      zst_size="$(file_size_of "$out/$zst_file")"
      printf '%s  %s\n' "$zst_sha" "$zst_file" > "$out/${zst_file}.sha256"
      primary_file="$zst_file"
      primary_sha="$zst_sha"
      primary_size="$zst_size"
      primary_comp="zstd"
      fallback_file="$gz_file"
      fallback_sha="$gz_sha"
      fallback_size="$gz_size"
      fallback_comp="gzip"
    else
      primary_file="$gz_file"
      primary_sha="$gz_sha"
      primary_size="$gz_size"
      primary_comp="gzip"
    fi
  fi

  # Emit platform and frontend JSON metadata fragments for manifest assembly.
  node - "$stage" "$out/platform-${platform}.json" "$out/component-frontend.json" \
    "$platform" "$exe_suffix" \
    "$primary_file" "$primary_sha" "$primary_size" "$primary_comp" \
    "$fallback_file" "$fallback_sha" "$fallback_size" "$fallback_comp" \
    "$min_glibc" \
    "$fe_primary" "$fe_primary_sha" "$fe_primary_size" "$fe_primary_comp" \
    "$fe_fb" "$fe_fb_sha" "$fe_fb_size" "$fe_fb_comp" <<'NODE'
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");

const [
  stage, platformOut, feOut,
  platform, exeSuffix,
  pFile, pSha, pSize, pComp,
  fFile, fSha, fSize, fComp,
  minGlibc,
  feFile, feSha, feSize, feComp,
  feFbFile, feFbSha, feFbSize, feFbComp,
] = process.argv.slice(2);

const binaries = {};
for (const name of ["tofu", "tofu-server", "tofu-db", "tofu-sql-authority", "tofu-overleaf-mcp", "tofu-node"]) {
  const full = path.join(stage, "bin", name + exeSuffix);
  if (fs.existsSync(full)) {
    const data = fs.readFileSync(full);
    binaries[name] = {
      sha256: crypto.createHash("sha256").update(data).digest("hex"),
      size: data.length,
    };
  }
}

const platObj = {
  file: pFile,
  sha256: pSha,
  size: Number(pSize),
  compression: pComp,
};
if (fFile) {
  platObj.fallback_file = fFile;
  platObj.fallback_sha256 = fSha;
  platObj.fallback_size = Number(fSize);
  platObj.fallback_compression = fComp;
}
if (minGlibc) {
  platObj.min_glibc = minGlibc;
}
platObj.binaries = binaries;

fs.writeFileSync(platformOut, JSON.stringify({ platform, artifact: platObj }, null, 2) + "\n");

const feObj = {
  file: feFile,
  sha256: feSha,
  size: Number(feSize),
  compression: feComp,
};
if (feFbFile) {
  feObj.fallback_file = feFbFile;
  feObj.fallback_sha256 = feFbSha;
  feObj.fallback_size = Number(feFbSize);
  feObj.fallback_compression = feFbComp;
}
fs.writeFileSync(feOut, JSON.stringify({ component: "frontend", artifact: feObj }, null, 2) + "\n");
NODE

  rm -rf "$stage" "$fe_stage"
  echo "packaged $platform -> $out/$primary_file ($primary_size bytes, sha256=$primary_sha)"
}

cmd_manifest() {
  local version="" tag="" channel="stable" in_dir="" out="" rollout="100"
  local min_supported="" sign_secret="" tofu_bin="" git_commit=""
  local mirrors=()
  while [[ "$#" -gt 0 ]]; do
    case "$1" in
      --version) version="${2:?}"; shift 2 ;;
      --tag) tag="${2:?}"; shift 2 ;;
      --channel) channel="${2:?}"; shift 2 ;;
      --in-dir) in_dir="${2:?}"; shift 2 ;;
      --out) out="${2:?}"; shift 2 ;;
      --mirror) mirrors+=("${2:?}"); shift 2 ;;
      --rollout) rollout="${2:?}"; shift 2 ;;
      --min-supported) min_supported="${2:?}"; shift 2 ;;
      --git-commit) git_commit="${2:?}"; shift 2 ;;
      --sign-secret) sign_secret="${2:?}"; shift 2 ;;
      --tofu-bin) tofu_bin="${2:?}"; shift 2 ;;
      *) echo "unknown manifest option: $1" >&2; exit 2 ;;
    esac
  done
  [[ -n "$version" && -n "$in_dir" && -n "$out" ]] || {
    echo "manifest requires --version, --in-dir, and --out" >&2
    exit 2
  }
  [[ -n "$tag" ]] || tag="v${version}"
  if [[ -z "$git_commit" ]] && command -v git >/dev/null 2>&1; then
    git_commit="$(git -C "$ROOT" rev-parse HEAD 2>/dev/null || true)"
  fi
  if [[ "${#mirrors[@]}" -eq 0 ]]; then
    mirrors=("https://github.com/rangehow/ToFu/releases/download/${tag}")
  fi

  local mirrors_json
  mirrors_json="$(printf '%s\n' "${mirrors[@]}" | node -e 'const fs = require("node:fs"); console.log(JSON.stringify(fs.readFileSync(0,"utf8").trim().split("\n").filter(Boolean)));')"

  mkdir -p "$(dirname "$out")"
  node - "$in_dir" "$out" "$version" "$tag" "$channel" "$rollout" "$min_supported" "$git_commit" "$mirrors_json" <<'NODE'
const fs = require("node:fs");
const path = require("node:path");

const [inDir, outPath, version, tag, channel, rollout, minSupported, gitCommit, mirrorsJson] = process.argv.slice(2);
const platforms = {};
const components = {};

for (const entry of fs.readdirSync(inDir).sort()) {
  const full = path.join(inDir, entry);
  if (!entry.endsWith(".json") || !fs.statSync(full).isFile()) continue;
  if (entry.startsWith("platform-")) {
    const doc = JSON.parse(fs.readFileSync(full, "utf8"));
    platforms[doc.platform] = doc.artifact;
  } else if (entry.startsWith("component-")) {
    const doc = JSON.parse(fs.readFileSync(full, "utf8"));
    components[doc.component] = doc.artifact;
  }
}

if (Object.keys(platforms).length === 0) {
  throw new Error(`no platform-*.json fragments found in ${inDir}`);
}

const manifest = {
  schema: "tofu.release-manifest/v1",
  version,
  tag,
  channel,
  published_at: new Date().toISOString().replace(/\.\d{3}Z$/, "Z"),
  rollout_percent: Number(rollout),
  mirrors: JSON.parse(mirrorsJson),
  components,
  platforms,
};
if (gitCommit) manifest.git_commit = gitCommit;
if (minSupported) manifest.min_supported_version = minSupported;

fs.writeFileSync(outPath, JSON.stringify(manifest, null, 2) + "\n");
console.log(`assembled release manifest -> ${outPath} (${Object.keys(platforms).length} platforms)`);
NODE

  if [[ -n "$sign_secret" ]]; then
    if [[ -z "$tofu_bin" ]]; then
      for candidate in "$ROOT/target/dist/tofu" "$ROOT/target/release/tofu" "$(command -v tofu 2>/dev/null || true)"; do
        if [[ -n "$candidate" && -x "$candidate" ]]; then
          tofu_bin="$candidate"
          break
        fi
      done
    fi
    [[ -n "$tofu_bin" && -x "$tofu_bin" ]] || {
      echo "cannot sign manifest: tofu binary not found (pass --tofu-bin)" >&2
      exit 1
    }
    "$tofu_bin" update sign --manifest "$out" --secret "$sign_secret" --out "${out}.sig"
  fi
}

case "${1:-}" in
  bundle) shift; cmd_bundle "$@" ;;
  manifest) shift; cmd_manifest "$@" ;;
  -h|--help|"")
    sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'
    ;;
  *)
    echo "unknown subcommand: $1 (expected bundle|manifest)" >&2
    exit 2
    ;;
esac
