# Rust migration status — 2026-12-03

This is a read-only progress record for the active Python→Rust migration. The
owner decision is to finish the migration first and restore service
availability afterwards; this record therefore names the landed Rust owners and
their verification, not a production-readiness claim.

## Landed in this round

| Lane | Main merge | Scope | Verification |
|---|---|---|---|
| `rust-cutover/w14-phase5-tofu-tasks-deep-retire-part2` | `e6c8d9ea` | compaction, tasks-core, tasks-runtime, tasks-handlers RPCs and bridge safety | `cargo test`: 75 + 20 + 48 + 70; `tests/compaction` 1879 passed, the 3 remaining failures reproduce on the prior main |
| `rust-cutover/w15-phase5-tofu-search-oauth-channels-media-research-deep-retire-part2` | `d289d343` | search fetch/search kernels, OAuth, scheduler, memory, channels, research, slides/media | 7 crates green; `packages/tofu-search` full suite exit 0; scheduler/memory/channels 108 passed, 2 skipped; lane-only regressions fixed |
| `rust-cutover/w14-phase5-rust-routes-wave8-100pct-complete` | `e7b32d0c` | every indexed HTTP endpoint claimed by `tofu-front-host` | audit 720/720 v4 + 67/67 non-v4; all host test binaries green; desktop/browser idle fallthroughs removed |
| `rust-cutover/w15-phase5-tofu-orch-conv-swarm-sync-routing-deep-retire-part2` | `186bb5d1` | orchestration, browser, model routing, conversation sync, conversations, swarm, turn lifecycle | 6 crates green; `tests/orchestration` 1150 passed, only 4 failures that also fail on the pre-landing main |
| `rust-cutover/w18-project-mod-core-native` | `3eecdc46` | run-command capture/settlement planners and write salvage in `tofu-project` | `tofu-project` 71 tests green; 321 targeted Python tests passed |
| `rust-cutover/w16-desktop-native-state` | `a711806c` | `packages/tofu-desktop` owns desktop agent/command/stream state; Python bridge is RPC-only | 23 Rust tests; desktop focused suites 199 + 203 + 94 + 13 + 2 passed |
| `rust-cutover/w20-media-native` | `769fed73` | PPTX export through the pure-Rust OOXML writer | 12 Rust tests; 114 targeted slides/motion tests passed with the MiSans fixture |
| `rust-cutover/w14-phase5-tofu-project-and-tools-deep-retire-part2` | `a125d9f4` | tools registry/gateway/artifact contracts and project Git landing | 43 + 31 + 20 Rust tests; lane-only failures 0; 196 main-baseline failures repaired (288 → 92) |
| `rust-cutover/w17-tasks-tool-dispatch-native` | `e75c2942` | tool-dispatch settlement, streaming admission, cache-sync and deferred-capability planners | 76 + 52 Rust tests; targeted task suites 146 passed, 2 skipped |
| `rust-cutover/w19-storage-native` | `12324ec8` | storage supervisor lifecycle and migration-resume planners | 23 Rust tests; 152 targeted storage tests passed |
| `rust-cutover/w14-phase5-tofu-paper-llm-agent-deep-retire-part2` | `1c6f19e0` | paper, LLM transport, dispatch and agent-core logic | stream/abort 60 passed; `tests/llm_dispatch` 8 failed (strict subset of main's 12); `tofu-llm` 37 Rust tests |
| `rust-cutover/w23-mcp-research-native` | `a2089a86` | MCP catalog/search-only and research survey planners | 44 + 35 + 13 Rust tests; 124 targeted Python tests passed |
| `rust-cutover/w28-rust-server-composition` | `8c3979f0` | standalone `packages/tofu-server` composition and front request gate | 20 + 6 server tests; all `tofu-front-host` suites pass; `/proc` has no Python child |
| `rust-cutover/w24-tasks-manager-events-native` | `0a35422e` | task manager readoption/withheld/terminal/delivery and event-log retention planners | 80 Rust tests; 82 targeted Python tests passed |
| `rust-cutover/w21-router-native` | `71ce537b` | router office facts, forwarding authority and watchdog quota plans | 29 channels-router + 133 sql-authority Rust tests; 112 targeted router tests passed |
| `rust-cutover/w29-tools-deep-retire-part3` | `5ade9566` | tools contracts, retained agents, Hope queue, JS cache and program budgets | 57 Rust tests; 240 targeted Python tests passed |
| `rust-cutover/w22-project-dispatch-native` | `b88fa599` | project dispatch scope/admission/continuation/delegation planners | 78 Rust tests; 210 + 276 + 263 targeted Python tests passed; stale-daemon contract guard added |
| `rust-cutover/w30-storage-v2-client-native` | `3e94c3f1` | PyO3 storage.v2 client, cancellation/session/pool seams and thin Python facade | 58 + 20 + 5 Rust tests; 164 client tests passed; 1,327-line Python client loop removed |
| `rust-cutover/w25-tasks-handlers-native` | `566c10b3` | task handler gateway/project/code-exec/human/agent planners | 83 Rust tests; 99 targeted Python tests passed |
| `rust-cutover/w26-tasks-background-workspace-native` | `6181f0a2` | background-command registry and workspace-delivery planners | 90 Rust tests; 127 + 325 targeted Python tests passed, remaining storage-bin failures reproduce on main |
| `rust-cutover/w31-paper-native-part2` | `2ad52f6e` | paper tool/ideate/survey/harvest/citation/layout planners | 47 Rust tests; paper targeted suites passed; 11 full-tools failures reproduce on main |
| `rust-cutover/w32-llm-native-part2` | `f6171597` | LLM SSE probe, non-stream parse, request tool names, Responses projection and payload capture | 46 Rust tests; 331 targeted Python tests passed; full `tests/llm` failures remain a main subset |
| `rust-cutover/w33-native-execution-host` | `029e7feb` | `tofu-execution-host` resident native task owner over `tofu-core-rs`; wired into `tofu-server` and task routes | core 187, execution-host 7, server 26 Rust tests; front-host suites pass |
| `rust-cutover/w34-retire-python-entrypoint` | `da5a8305` | `server.py`/`asgi.py` become exec shims; Docker/supervisor/bootstrap resolve `tofu-server`; no Python server backend | server 30 + 6, execution-host 7 + 1, front-host all suites, 226 entrypoint/deploy tests |

## Measured size after those merges

From the repository root, tracked files only:

```sh
git ls-files 'lib/**/*.py' 'routes/**/*.py' 'serverctl_pkg/**/*.py' \
  'bootstrap_pkg/**/*.py' 'tofu_agent/**/*.py' 'tofu_db/**/*.py' \
  'tofu_workers/**/*.py' 'export_pkg/**/*.py' | xargs wc -l | tail -1
# 486555 total

git ls-files 'packages/**/*.rs' | xargs wc -l | tail -1
# 2272811 total
```

The Python total is down from the 936,545 physical lines recorded in
`docs/evidence/rust-migration-status-20261126/README.md`. Most remaining Python
is thin transport or domain logic whose Rust owner now exists; the literal
"zero Python" target additionally requires deleting those bridges after every
caller moves, which is the next phase.

## Production entrypoint

`server.py` and `asgi.py` no longer construct a Python application. `server.py`
resolves the compiled `tofu-server` binary and `execv`s it in the same process;
`asgi.py` raises a retirement error. The container `CMD` and the supervisor
template launch `tofu-server serve`, and `bootstrap_pkg.server_entry` execs the
same binary. Black-box `packages/tofu-server/tests/server_binary.rs` asserts the
process has no Python child and no `libpython` mapping.

This means the production backend runtime is Rust-only. The remaining Python
tree is operational tooling (`serverctl.py`, `bootstrap.py`, `debug/`,
`scripts/`), native-extension build shims, and the behavioral test oracle
suite. Deleting that oracle tree is a separate decision from retiring the
production backend; it is not required for the runtime to boot.

## Active follow-up lanes

- `rust-cutover/w14-phase5-tofu-paper-llm-agent-deep-retire-part2` — paper,
  LLM transport, dispatch and agent-core logic. Rust crates are green; 16
  lane-only Python regressions (stream abort/watchdog and reasoning capability
  projection) are being closed against a measured main baseline.
- `rust-cutover/w14-phase5-tofu-project-and-tools-deep-retire-part2` — tools
  registry/gateway and project Git landing. Rust crates are green; wire
  diagnostic and artifact contract gaps are being closed. Baseline main
  `tests/tools`: 207 failed, 162 errors; the lane is already below that.
- `rust-cutover/w35-retire-python-ops-entrypoints` — converts
  `serverctl.py`/`bootstrap.py` to `tofu` CLI exec shims and retires the
  remaining Python lifecycle launch path.

## Verification rule used

A lane is landable only when its Rust crates pass and its Python failures are
no worse than the same tests on the pre-landing main. Failures that reproduce
on main are recorded as pre-existing rather than hidden by editing tests; tests
that reached into a deleted Python implementation are updated to the Rust
owner's public contract.
