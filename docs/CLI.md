# Tofu CLI (`tofu`) — Operator & Portable Release Authority

The unified `tofu` binary (`packages/tofu-cli/`, `[[bin]] name = "tofu"`) is the
single Rust operator CLI, headless agent runner, in-process lifecycle manager
(`tofu manager` / hardlink `tofu-manager`), stdio MCP server (`tofu mcp-serve`),
and subcommand dispatcher (`packages/tofu-cli/AGENTS.md`).

## Core command groups

- **Headless agent execution**: `tofu run` and `tofu chat` execute the native
  `tofu-core-rs` agent loop directly in-process (`packages/tofu-core-rs/src/engine/agent_runner.rs`,
  `packages/tofu-core-rs/src/engine/headless_cli.rs`), supporting `--profile minimal|coding|full`,
  `--sandbox auto|workspace|none`, `--command-timeout`, `--reasoning-effort`,
  `--output-schema <FILE>` (JSON Schema validation + automatic conformance retry),
  `--verify-cmd <CMD>` (automated post-turn verification & repair), `--fork <NODE>`,
  `--mcp-config <FILE>` (plus repo `.mcp.json` / `.tofu/mcp.json` discovery via `McpHostClient`),
  `--hooks <FILE>` (declarative `.tofu/hooks.json` / `~/.tofu/hooks.json` `PreToolUse` /
  `PostToolUse` / `Stop` hooks in `packages/tofu-core-rs/src/engine/hooks_declarative.rs`),
  ambient provider/API-key/local-`tofu-server` auto-detection, persistent cross-turn PTY
  sessions, interactive `/fork`, `/plan`, `/mcp`, `/hooks` slash commands, and atomic
  `--export-atif`.
- **Native ACP v1 IDE server**: `tofu acp` (`packages/tofu-cli/src/acp_serve.rs`)
  exposes a JSON-RPC 2.0 Agent Client Protocol (ACP v1) server over stdio driving
  `AgentRunner`, `JsonlTreeSession`, `ApprovalGatePort` (`session/request_permission`),
  and `ShadowGitCheckpointService` (`initialize`, `session/new`, `session/load`,
  `session/fork`, `session/list`, `session/close`, `session/prompt` streaming deltas &
  file diffs, and `session/cancel`) for Zed, JetBrains, Neovim, and VS Code.
- **Lifecycle control**: `tofu ctl <start|stop|restart|status|reload|logs|health|doctor|ensure|install-recovery|login-url|support-bundle|inspect-conversation|prepare-frontend>`
  and `tofu manager` manage the local `tofu-server` / storage runtime over
  loopback HTTP (`packages/tofu-cli/src/http_client.rs`, zero ambient proxy).
- **Diagnostics & maintenance**: `tofu doctor`, `tofu healthcheck [--runtime]`,
  `tofu inspect-conversation <conv_id>`, and `tofu maintenance prune [--dry-run|--apply]`.
- **Signed self-update**: `tofu update [apply|check|stage|rollback|status|keygen|sign|verify]`
  (`packages/tofu-cli/src/update.rs`) verifies Ed25519 release manifests and
  downloads artifacts over the shared synchronous HTTP/HTTPS transport in
  `packages/tofu-core-utils/src/network_auth/sync_http.rs` (workspace-pinned
  `rustls` + `ring` + `webpki-roots` 1.x + `ProxyEnvironment`, zero `ureq` in
  `tofu-cli`).
- **Unified stdio MCP server**: `tofu mcp-serve` (`packages/tofu-cli/src/mcp_serve.rs`)
  exposes memory, knowledge, research, office, search, and conversation tools
  over `rmcp` stdio transport.
- **Sibling binary dispatch**: `tofu <serve|engine|db|sql-authority|node|mcp-host|agent-runtime|fabric|xtask>`
  resolves sibling binaries, unified root `target/{release,debug}`, or `PATH`
  (`packages/tofu-cli/src/dispatch.rs`).

## Portable static `x86_64-unknown-linux-musl` builds

Host-compiled glibc binaries link against the builder's glibc version (e.g.
`GLIBC_2.39` on Ubuntu 24.04), causing hard startup failures on Alpine Linux and
older Ubuntu/Debian containers and weak-symbol stderr warnings on Ubuntu 22.04
and Debian 12. For portable Linux distribution and container harnesses (including
`scripts/bench_harbor_docker.mjs`), build the 100% static musl binary.

### Prerequisites

- Rust target installed: `rustup target add x86_64-unknown-linux-musl`
- Musl C compiler for bundled native crates (`ring`, `zstd-sys`, `rusqlite`,
  `mimalloc`): `musl-gcc` (`apt-get install musl-tools`)
- ELF inspection tools: `readelf` (`binutils`), `ldd`, `file`

### Build and verification commands

Single authority: `packages/tofu-xtask/src/portable_musl.rs` (`tofu-xtask build-musl`),
configured with `.cargo/config.toml` (`-C target-feature=+crt-static -C relocation-model=static`)
and `CARGO_INCREMENTAL=0`:

```bash
# Fast release static musl `tofu` binary + fail-closed ELF audit
make build-portable-cli
# Output: target/x86_64-unknown-linux-musl/release/tofu

# Thin-LTO distribution static musl `tofu` binary + fail-closed ELF audit
make build-portable-dist
# Output: target/x86_64-unknown-linux-musl/dist/tofu

# Verify static ELF + real multi-distro Docker execution (alpine, ubuntu:20.04, ubuntu:22.04)
make verify-portable-cli

# Machine-readable JSON verdict or full 6-binary static musl build
make verify-portable-cli MUSL_ARGS="--json"
bash scripts/build_portable_musl.sh --all --json
```

Pass the static binary directly to containerized benchmarks with zero glibc
wrapper hacks:

```bash
node scripts/bench_harbor_docker.mjs \
  --tofu-bin ./target/x86_64-unknown-linux-musl/dist/tofu \
  ...
```

## Measured binary sizes and dependency diet

Measured on Ubuntu 24.04 `x86_64` (`musl-gcc` 13.3.0, stripped ELF64):

| Artifact | Target / Profile | Size (Bytes) | Size (MiB) | Delta vs glibc `--release` | Dynamic Link / `GLIBC_*` |
|---|---|---:|---:|---:|---|
| `tofu` (baseline `24007ef66`) | `x86_64-unknown-linux-gnu` `--release` | 67,521,576 | 64.39 | baseline | `libc.so.6`, `libm.so.6`, `libgcc_s.so.1`; 25 `GLIBC_*` (up to `GLIBC_2.39`) |
| `tofu` (post-`sync_http`) | `x86_64-unknown-linux-gnu` `--release` | 67,758,032 | 64.62 | +0.35% | Same 25 `GLIBC_*` (`tofu-core-rs` still links `ureq`) |
| **`tofu` (static musl)** | `x86_64-unknown-linux-musl` `--release` | **63,047,536** | **60.13** | **-6.6% (-4.26 MiB)** | **0 `PT_INTERP`, 0 `PT_DYNAMIC`, 0 `NEEDED`, 0 `GLIBC_*`** |
| **`tofu` (static musl LTO)** | `x86_64-unknown-linux-musl` `--profile dist` | **53,548,752** | **51.07** | **-20.7% (-13.33 MiB)** | **0 `PT_INTERP`, 0 `PT_DYNAMIC`, 0 `NEEDED`, 0 `GLIBC_*`** |
| `tofu-db` (static musl) | `x86_64-unknown-linux-musl` `--release` | 25,092,800 | 23.93 | — | 0 `PT_INTERP`, 0 `NEEDED`, 0 `GLIBC_*` (`zstd-sys` + `mimalloc`) |
| `tofu-sql-authority` (static musl) | `x86_64-unknown-linux-musl` `--release` | 23,214,160 | 22.14 | — | 0 `PT_INTERP`, 0 `NEEDED`, 0 `GLIBC_*` (bundled `rusqlite`) |
| `tofu-server` (static musl) | `x86_64-unknown-linux-musl` `--release` | 154,836,608 | 147.66 | — | 0 `PT_INTERP`, 0 `NEEDED`, 0 `GLIBC_*` (multicall server/engine/mcp) |

Dependency graph audit (`Cargo.lock` = 458 packages, zero new crates added):
- `packages/tofu-cli/Cargo.toml`: direct normal dependencies reduced `21` -> `20`
  (`ureq` removed; `tofu-cli` normal resolved crates `328` -> `327`).
- Remaining `ureq 2.12` (and its sole transitive `webpki-roots 0.26.11`) edges:
  - `packages/tofu-core-rs/Cargo.toml`: 5 sync engine call sites ready for
    mechanical drop-in migration onto `tofu_core_utils::network_auth::sync_http`.
  - `packages/tofu-node/Cargo.toml`: leaf desktop node binary retaining `ureq` +
    non-Linux `native-tls` intentionally for its sync SSRF-resolver / cross-check seam.

## Multi-distro Docker container portability matrix

Verified directly in Docker 27.2.0 (`--network none`, read-only bind mount
`/usr/local/bin/tofu:ro`) running `tofu --version`, `tofu --help`, and
`tofu doctor --help`:

| Container Image | Base libc | Dynamic glibc `tofu` (`target/release/tofu`) | Static musl `tofu` (`--release` & `--profile dist`) |
|---|---|---|---|
| `alpine:latest` | musl | **FAIL (exit 1)**: `exec /usr/local/bin/tofu: no such file or directory` | **PASS (exit 0, 0 B stderr)** on all 3 commands |
| `ubuntu:18.04` | glibc 2.27 | **FAIL (exit 1)**: missing `GLIBC_2.28..2.39` | **PASS (exit 0, 0 B stderr)** on all 3 commands |
| `ubuntu:20.04` | glibc 2.31 | **FAIL (exit 1)**: missing `GLIBC_2.32..2.35`, weak `GLIBC_2.39` | **PASS (exit 0, 0 B stderr)** on all 3 commands |
| `ubuntu:22.04` | glibc 2.35 | **WARN (exit 0)**: `weak version 'GLIBC_2.39' not found` on stderr | **PASS (exit 0, 0 B stderr)** on all 3 commands |
| `ubuntu:24.04` | glibc 2.39 | PASS (exit 0, 0 B stderr) | **PASS (exit 0, 0 B stderr)** on all 3 commands |

See `docs/RUST_BUILDS.md` for build profiles, test runners, and shipping gates,
and `docs/NETWORK.md` for the shared outbound network authority.
