#!/usr/bin/env bash
# Build and statically verify portable `x86_64-unknown-linux-musl` Tofu binaries
# (zero PT_INTERP, zero PT_DYNAMIC, zero GLIBC_* symbols).
#
# Single authority: delegates directly to `tofu-xtask build-musl`.
#
# Examples:
#   scripts/build_portable_musl.sh                           # build + ELF-verify `tofu` (release)
#   scripts/build_portable_musl.sh --dist                    # thin-LTO dist build + ELF-verify `tofu`
#   scripts/build_portable_musl.sh --docker-verify           # build + ELF-verify + Docker smoke
#   scripts/build_portable_musl.sh --all --json              # build + verify all 6 release binaries
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
exec "${CARGO:-cargo}" run --quiet --locked --offline \
  --manifest-path "${ROOT}/Cargo.toml" \
  -p tofu-xtask -- --root "${ROOT}" build-musl "$@"
