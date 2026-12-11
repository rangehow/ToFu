#!/usr/bin/env bash
# Render Homebrew (`tofu.rb`) and Scoop (`tofu.json`) manifests directly from a
# verified `release-manifest.json`.
#
# Usage: scripts/gen_package_manifests.sh <release-manifest.json> <out-dir>
set -euo pipefail

if [[ "$#" -ne 2 ]]; then
  echo "usage: scripts/gen_package_manifests.sh <release-manifest.json> <out-dir>" >&2
  exit 2
fi

MANIFEST="$1"
OUT_DIR="$2"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
mkdir -p "$OUT_DIR"

node - "$MANIFEST" "$ROOT/deploy/packaging" "$OUT_DIR" <<'NODE'
const fs = require("node:fs");
const path = require("node:path");

const [manifestPath, tmplRoot, outDir] = process.argv.slice(2);
const m = JSON.parse(fs.readFileSync(manifestPath, "utf8"));
const baseMirror = (m.mirrors && m.mirrors[0] ? m.mirrors[0] : "").replace(/\/+$/, "");

function pickGzipOrPrimary(platformKey) {
  const art = m.platforms && m.platforms[platformKey];
  if (!art) return { url: "", sha256: "" };
  // Homebrew natively extracts .tar.gz everywhere without requiring zstd formula deps.
  const file = art.fallback_file || art.file;
  const sha256 = art.fallback_sha256 || art.sha256;
  return { url: `${baseMirror}/${file}`, sha256 };
}

const darwinArm = pickGzipOrPrimary("darwin-arm64");
const darwinX64 = pickGzipOrPrimary("darwin-x86_64");
const linuxX64 = pickGzipOrPrimary("linux-x86_64-musl");
const linuxArm = pickGzipOrPrimary("linux-aarch64-musl");
const winX64 = pickGzipOrPrimary("windows-x86_64");

function render(tmplPath, outPath, vars) {
  let text = fs.readFileSync(tmplPath, "utf8");
  for (const [k, v] of Object.entries(vars)) {
    text = text.split(`{{${k}}}`).join(v);
  }
  fs.writeFileSync(outPath, text);
}

render(
  path.join(tmplRoot, "homebrew", "tofu.rb.tmpl"),
  path.join(outDir, "tofu.rb"),
  {
    VERSION: m.version,
    DARWIN_ARM64_URL: darwinArm.url,
    DARWIN_ARM64_SHA256: darwinArm.sha256,
    DARWIN_X86_64_URL: darwinX64.url,
    DARWIN_X86_64_SHA256: darwinX64.sha256,
    LINUX_X86_64_URL: linuxX64.url,
    LINUX_X86_64_SHA256: linuxX64.sha256,
    LINUX_AARCH64_URL: linuxArm.url,
    LINUX_AARCH64_SHA256: linuxArm.sha256,
  }
);

render(
  path.join(tmplRoot, "scoop", "tofu.json.tmpl"),
  path.join(outDir, "tofu.json"),
  {
    VERSION: m.version,
    WINDOWS_X86_64_URL: winX64.url,
    WINDOWS_X86_64_SHA256: winX64.sha256,
  }
);

console.log(`rendered Homebrew + Scoop manifests for Tofu ${m.version} into ${outDir}`);
NODE
