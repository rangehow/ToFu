#!/usr/bin/env bash
# Windows-only desktop bundle validation, Inno Setup installer compilation,
# optional deduplicated portable ZIP packaging, checksum, and attestation.
#
# Owned under `desktop/windows/` so Windows packaging changes never conflict
# with Linux/macOS logic in `scripts/build_desktop_bundle.sh`.
#
# Usage:
#   desktop/windows/package.sh \
#     --root DIR --stage DIR --out DIR --version VER --arch ARCH \
#     --host-os OS --server-commit SHA --build-fingerprint FP [--portable-zip]
set -euo pipefail

ROOT=""
STAGE=""
OUT=""
VERSION=""
ARCH=""
HOST_OS=""
SERVER_COMMIT="unknown"
BUILD_FINGERPRINT=""
PORTABLE_ZIP=0

while [[ "$#" -gt 0 ]]; do
  case "$1" in
    --root) ROOT="${2:?--root requires a directory}"; shift 2 ;;
    --stage) STAGE="${2:?--stage requires a directory}"; shift 2 ;;
    --out) OUT="${2:?--out requires a directory}"; shift 2 ;;
    --version) VERSION="${2:?--version requires a value}"; shift 2 ;;
    --arch) ARCH="${2:?--arch requires a value}"; shift 2 ;;
    --host-os) HOST_OS="${2:?--host-os requires a value}"; shift 2 ;;
    --server-commit) SERVER_COMMIT="${2:?--server-commit requires a value}"; shift 2 ;;
    --build-fingerprint) BUILD_FINGERPRINT="${2:?--build-fingerprint requires a value}"; shift 2 ;;
    --portable-zip) PORTABLE_ZIP=1; shift ;;
    -h|--help)
      sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
done

[[ -n "$ROOT" && -n "$STAGE" && -n "$OUT" && -n "$VERSION" && -n "$ARCH" ]] || {
  echo "missing required arguments for desktop/windows/package.sh" >&2
  exit 2
}

write_attestation() {
  local artifact="$1"
  local os_name="$2"
  local arch_name="$3"
  local fmt="$4"
  local label="$5"
  local sha_file="${artifact}.sha256"
  local sha_val=""
  if [[ -f "$sha_file" ]]; then
    sha_val="$(awk '{print tolower($1)}' "$sha_file" | tr -d '[:space:]')"
  elif command -v sha256sum >/dev/null 2>&1; then
    sha_val="$(sha256sum "$artifact" | awk '{print tolower($1)}')"
  elif command -v shasum >/dev/null 2>&1; then
    sha_val="$(shasum -a 256 "$artifact" | awk '{print tolower($1)}')"
  fi
  local size_bytes
  size_bytes="$(wc -c < "$artifact" | tr -d '[:space:]')"
  local built_at
  built_at="$(date +%s)"
  local fname
  fname="$(basename "$artifact")"
  cat > "${artifact}.attestation.json" <<JSON
{
  "filename": "${fname}",
  "os": "${os_name}",
  "arch": "${arch_name}",
  "label": "${label}",
  "version": "${VERSION}",
  "kind": "full",
  "source": "built",
  "runtime_kind": "rust-native",
  "format": "${fmt}",
  "size": ${size_bytes},
  "sha256": "${sha_val}",
  "server_commit": "${SERVER_COMMIT}",
  "build_fingerprint": "${BUILD_FINGERPRINT}",
  "built_at": ${built_at}
}
JSON
}

# A Windows package must not silently omit a production binary, contract, icon,
# or built frontend manifest, and must store each unique `.exe` once
# (aliases live in `bin/hardlinks.tsv` and `target/release/` is omitted).
for required in \
  VERSION \
  .tofu-prebuilt \
  index.html \
  static/vite/manifest.json \
  static/icons/tofu.ico \
  contracts/storage_v2.json \
  contracts/native_storage_connection_v2.json \
  README-Windows.txt \
  Create-Tofu-Shortcut.ps1 \
  Tofu.exe \
  bin/hardlinks.tsv \
  bin/tofu-db.exe \
  bin/tofu-sql-authority.exe \
  bin/tofu-server.exe \
  bin/tofu-overleaf-mcp.exe \
  bin/tofu-fabric.exe \
  bin/tofu-node.exe; do
  [[ -e "$STAGE/$required" ]] || { echo "incomplete staged payload: $required" >&2; exit 1; }
  if [[ "$required" != ".tofu-prebuilt" ]]; then
    [[ -s "$STAGE/$required" ]] || { echo "empty staged payload file: $required" >&2; exit 1; }
  fi
done
if [[ -e "$STAGE/target/release" ]]; then
  echo "unexpected target/release directory in deduplicated Windows stage" >&2
  exit 1
fi
if command -v node >/dev/null 2>&1; then
  node - "$STAGE" <<'NODE'
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const root = process.argv[2];

function isSafeRel(rel) {
  if (!rel || rel.startsWith("/") || rel.includes("\\") || rel.includes(":")) return false;
  return rel.split("/").every((seg) => seg && seg !== "." && seg !== "..");
}

const links = new Map();
for (const raw of fs.readFileSync(path.join(root, "bin", "hardlinks.tsv"), "utf8").split(/\r?\n/)) {
  const line = raw.trim();
  if (!line || line.startsWith("#")) continue;
  const parts = line.split("\t");
  if (parts.length !== 2) throw new Error(`invalid hardlinks.tsv line: ${raw}`);
  const [aliasRel, targetRel] = parts;
  if (!isSafeRel(aliasRel) || !isSafeRel(targetRel) || aliasRel === targetRel) {
    throw new Error(`unsafe hardlinks.tsv entry: ${aliasRel} -> ${targetRel}`);
  }
  if (links.has(aliasRel)) throw new Error(`duplicate alias in hardlinks.tsv: ${aliasRel}`);
  links.set(aliasRel, targetRel);
}
for (const [aliasRel, targetRel] of links) {
  if (links.has(targetRel)) {
    throw new Error(`chained hardlinks.tsv target is forbidden: ${aliasRel} -> ${targetRel}`);
  }
  const targetPath = path.join(root, targetRel);
  if (!fs.existsSync(targetPath) || !fs.statSync(targetPath).isFile() || fs.statSync(targetPath).size === 0) {
    throw new Error(`hardlinks.tsv target missing or empty: ${targetRel}`);
  }
  if (fs.existsSync(path.join(root, aliasRel))) {
    throw new Error(`hardlinks.tsv alias must not duplicate a file in stage: ${aliasRel}`);
  }
}

const logicalBins = [
  "Tofu.exe",
  "bin/tofu.exe",
  "bin/tofu-manager.exe",
  "bin/tofu-db.exe",
  "bin/tofu-sql-authority.exe",
  "bin/tofu-engine.exe",
  "bin/tofu-server.exe",
  "bin/tofu-mcp-host.exe",
  "bin/tofu-project-cli.exe",
  "bin/tofu-overleaf-mcp.exe",
  "bin/tofu-node.exe",
  "bin/tofu-fabric.exe",
];
for (const rel of logicalBins) {
  const hasFile = fs.existsSync(path.join(root, rel));
  const hasLink = links.has(rel);
  if (hasFile === hasLink) {
    throw new Error(`logical binary must be either canonical file or hardlink alias (not both/neither): ${rel}`);
  }
}

const digests = new Map();
function walk(dir) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      walk(full);
      continue;
    }
    if (!entry.isFile() || !entry.name.toLowerCase().endsWith(".exe")) continue;
    const rel = path.relative(root, full).split(path.sep).join("/");
    const digest = crypto.createHash("sha256").update(fs.readFileSync(full)).digest("hex");
    const prev = digests.get(digest);
    if (prev) {
      throw new Error(`duplicate .exe payload in Windows stage: ${prev} and ${rel} (${digest})`);
    }
    digests.set(digest, rel);
  }
}
walk(root);
NODE
fi
if command -v node >/dev/null 2>&1 && [[ -f "$ROOT/scripts/frontend_bundle_digest.mjs" ]]; then
  node "$ROOT/scripts/frontend_bundle_digest.mjs" --project "$STAGE" --quiet >/dev/null
fi

if [[ "$PORTABLE_ZIP" -eq 0 ]]; then
  # ISCC's bootstrap executable can be 32-bit even for a 64-bit payload.
  # The staged executables above determine the installer architecture.
  target_arch=x64compatible
  [[ "$ARCH" != aarch64 ]] || target_arch=arm64
  compiler="$(command -v ISCC.exe || true)"
  if [[ -z "$compiler" && "$HOST_OS" != Linux ]]; then
    local_inno=""
    if [[ -n "${LOCALAPPDATA:-}" ]]; then
      localappdata_unix="$(cygpath -u "$LOCALAPPDATA" 2>/dev/null || printf '%s' "$LOCALAPPDATA")"
      local_inno="$localappdata_unix/Programs/Inno Setup 6/ISCC.exe"
    fi
    if [[ -n "$local_inno" && -x "$local_inno" ]]; then
      compiler="$local_inno"
    else
      compiler="/c/Program Files (x86)/Inno Setup 6/ISCC.exe"
    fi
  fi
  [[ -x "$compiler" ]] || { echo "Inno Setup compiler (ISCC.exe) is required" >&2; exit 1; }
  compile=("$compiler")
  convert_path=cygpath
  if [[ "$HOST_OS" == Linux ]]; then
    compile=(wine "$compiler")
    convert_path=winepath
  fi
  output_win="$("$convert_path" -w "$OUT")"
  stage_win="$("$convert_path" -w "$STAGE")"
  script_win="$("$convert_path" -w "$ROOT/desktop/windows/Tofu.iss")"
  base="Tofu-${VERSION}-windows-${ARCH}"
  setup="$OUT/$base.exe"
  rm -f "$setup" "$setup.sha256" "$setup.attestation.json"
  MSYS2_ARG_CONV_EXCL='*' "${compile[@]}" /Qp "/O$output_win" "/F$base" \
    "/DStageDir=$stage_win" "/DTargetArch=$target_arch" "/DAppVersion=$VERSION" "$script_win"
  [[ -s "$setup" ]] || { echo "missing Windows installer: $setup" >&2; exit 1; }
  exe_sha="$(sha256sum "$setup" | awk '{print tolower($1)}')"
  printf '%s  %s\n' "$exe_sha" "$(basename "$setup")" > "$setup.sha256"
  write_attestation "$setup" "windows" "$ARCH" "exe" "Windows ($ARCH)"
  echo "built: $setup"
  exit 0
fi

POWERSHELL=""
for candidate in pwsh powershell powershell.exe; do
  if command -v "$candidate" >/dev/null 2>&1; then
    POWERSHELL="$candidate"
    break
  fi
done
[[ -n "$POWERSHELL" ]] || {
  echo "PowerShell (pwsh or powershell) is required to create the Windows zip" >&2
  exit 1
}
command -v cygpath >/dev/null 2>&1 || {
  echo "cygpath is required to translate paths for PowerShell" >&2
  exit 1
}

ps_quote() {
  local value="$1"
  [[ "$value" != *"'"* ]] || { echo "path contains a single quote: $value" >&2; exit 1; }
  printf "'%s'" "$value"
}

ZIP="$OUT/Tofu-${VERSION}-windows-${ARCH}.zip"
rm -f "$ZIP" "$ZIP.sha256" "$ZIP.attestation.json"
STAGE_WIN="$(cygpath -w "$STAGE")"
ZIP_WIN="$(cygpath -w "$ZIP")"
SHA_WIN="$(cygpath -w "$ZIP.sha256")"
case "$STAGE_WIN" in
  *'['*|*']'*|*'*'*|*'?'*)
    echo "stage path contains PowerShell wildcard characters: $STAGE_WIN" >&2
    exit 1
    ;;
esac
"$POWERSHELL" -NoProfile -NonInteractive -Command "
\$ErrorActionPreference = 'Stop'
\$ProgressPreference = 'SilentlyContinue'
Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem
\$stage = $(ps_quote "$STAGE_WIN")
\$zip = $(ps_quote "$ZIP_WIN")
\$sha = $(ps_quote "$SHA_WIN")
\$name = $(ps_quote "$(basename "$ZIP")")
\$parseErrors = \$null
[void][System.Management.Automation.Language.Parser]::ParseFile((Join-Path \$stage 'Create-Tofu-Shortcut.ps1'), [ref]\$null, [ref]\$parseErrors)
if (\$parseErrors -and \$parseErrors.Count -gt 0) {
  throw ('Create-Tofu-Shortcut.ps1 parse error: ' + \$parseErrors[0].Message)
}
\$stagePrefix = \$stage.TrimEnd('\', '/') + [System.IO.Path]::DirectorySeparatorChar
\$files = Get-ChildItem -LiteralPath \$stage -Recurse -File -Force | Sort-Object FullName
\$outZip = [System.IO.Compression.ZipFile]::Open(\$zip, [System.IO.Compression.ZipArchiveMode]::Create)
try {
  foreach (\$f in \$files) {
    \$rel = \$f.FullName.Substring(\$stagePrefix.Length).Replace('\', '/')
    [void][System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile(\$outZip, \$f.FullName, \$rel, [System.IO.Compression.CompressionLevel]::Optimal)
  }
} finally {
  \$outZip.Dispose()
}
\$archive = [System.IO.Compression.ZipFile]::OpenRead(\$zip)
try {
  \$entries = @(\$archive.Entries | ForEach-Object { \$_.FullName.Replace('\', '/') })
  \$required = @(
    'Tofu.exe',
    'VERSION',
    '.tofu-prebuilt',
    'index.html',
    'bin/tofu-server.exe',
    'bin/tofu-db.exe',
    'bin/tofu-sql-authority.exe',
    'bin/tofu-overleaf-mcp.exe',
    'bin/tofu-node.exe',
    'bin/tofu-fabric.exe',
    'bin/hardlinks.tsv',
    'static/vite/manifest.json',
    'static/icons/tofu.ico',
    'contracts/storage_v2.json',
    'contracts/native_storage_connection_v2.json',
    'README-Windows.txt',
    'Create-Tofu-Shortcut.ps1'
  )
  foreach (\$req in \$required) {
    if (-not (\$entries -contains \$req)) {
      throw ('ZIP missing required entry: ' + \$req)
    }
  }
  \$bad = \$entries | Where-Object { \$_ -match '(^|/)_internal/|(^|/)__pycache__/|\\.bmp\$|\\.nsi\$|\\.pyc\$' }
  if (\$bad) {
    throw ('ZIP contains forbidden legacy artifact: ' + (\$bad -join ', '))
  }
  \$dupTarget = \$entries | Where-Object { \$_ -match '^target/release/.*\\.exe\$' }
  if (\$dupTarget) {
    throw ('ZIP contains duplicated target/release executable: ' + (\$dupTarget -join ', '))
  }
  \$sha256 = [System.Security.Cryptography.SHA256]::Create()
  \$seenExe = @{}
  try {
    foreach (\$entry in \$archive.Entries) {
      \$entryName = \$entry.FullName.Replace('\', '/')
      if (-not \$entryName.EndsWith('.exe', [System.StringComparison]::OrdinalIgnoreCase)) { continue }
      \$stream = \$entry.Open()
      try {
        \$digest = [System.BitConverter]::ToString(\$sha256.ComputeHash(\$stream)).Replace('-', '').ToLowerInvariant()
      } finally {
        \$stream.Dispose()
      }
      if (\$seenExe.ContainsKey(\$digest)) {
        throw ('ZIP contains duplicate .exe payload: ' + \$seenExe[\$digest] + ' and ' + \$entryName + ' (' + \$digest + ')')
      }
      \$seenExe[\$digest] = \$entryName
    }
  } finally {
    \$sha256.Dispose()
  }
  \$manifestEntry = \$archive.Entries | Where-Object { \$_.FullName.Replace('\', '/') -eq 'bin/hardlinks.tsv' } | Select-Object -First 1
  \$reader = New-Object System.IO.StreamReader(\$manifestEntry.Open(), [System.Text.Encoding]::UTF8)
  try {
    \$links = @{}
    while (\$null -ne (\$rawLine = \$reader.ReadLine())) {
      \$line = \$rawLine.Trim()
      if (-not \$line -or \$line.StartsWith('#')) { continue }
      \$parts = \$line.Split([char]9)
      if (\$parts.Length -ne 2) { throw ('ZIP hardlinks.tsv invalid line: ' + \$rawLine) }
      \$aliasRel = \$parts[0]
      \$targetRel = \$parts[1]
      if (-not (\$entries -contains \$targetRel)) { throw ('ZIP hardlinks.tsv target missing: ' + \$targetRel) }
      if (\$entries -contains \$aliasRel) { throw ('ZIP hardlinks.tsv alias duplicated as file: ' + \$aliasRel) }
      \$links[\$aliasRel] = \$targetRel
    }
    foreach (\$alias in @('bin/tofu.exe', 'bin/tofu-engine.exe', 'bin/tofu-mcp-host.exe', 'bin/tofu-project-cli.exe')) {
      if (-not \$links.ContainsKey(\$alias)) { throw ('ZIP hardlinks.tsv missing alias: ' + \$alias) }
    }
    if (-not (\$entries -contains 'bin/tofu-manager.exe') -and -not \$links.ContainsKey('bin/tofu-manager.exe')) {
      throw 'ZIP missing bin/tofu-manager.exe (neither file nor hardlinks.tsv alias)'
    }
  } finally {
    \$reader.Dispose()
  }
} finally {
  \$archive.Dispose()
}
\$hash = (Get-FileHash -LiteralPath \$zip -Algorithm SHA256).Hash.ToLowerInvariant()
[System.IO.File]::WriteAllText(\$sha, \"\$hash  \$name\" + [char]10)
"
[[ -s "$ZIP" ]] || { echo "zip was not created: $ZIP" >&2; exit 1; }
[[ -s "$ZIP.sha256" ]] || { echo "checksum was not created: $ZIP.sha256" >&2; exit 1; }
if [[ "$ARCH" == "aarch64" ]]; then
  WIN_LABEL="Windows (ARM64) portable ZIP"
else
  WIN_LABEL="Windows (x64) portable ZIP"
fi
write_attestation "$ZIP" "windows" "$ARCH" "zip" "$WIN_LABEL"
echo "built: $ZIP"
