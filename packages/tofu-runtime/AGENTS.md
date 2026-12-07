# Native runtime owner (`tofu-runtime`)

## Scope

`packages/tofu-runtime/` (binary `tofu-native`) provides shared pure-Rust
runtime primitives used by `tofu-core-rs`, `tofu-server`, `tofu-execution-host`,
and `tofu-db`: provider wire codecs, SSE framing, binary-packed BPE token
counting, checkpoint journals/leases, tool execution/scheduling, process
supervision, HTML text projection, flow graphs, pricing, and usage accounting.
Read `docs/ARCHITECTURE.md` and `docs/DEFENSIVE_PATTERNS.md` for repository-wide
lifecycle rules.

## Module map (1-hop entry)

- **Binary-packed BPE tokenizers**:
  - `src/token_rank_counter.rs` (count-only ordinary BPE pinned to `tiktoken-rs 0.11.0`), `src/token_ranks/cl100k_base.{bin,rs}`, `src/token_ranks/o200k_base.{bin,rs}`.
  - `src/token_pair_ranks.rs` (immutable two-byte rank index), `src/token_merge_linear.rs`, `src/token_merge_heap.rs` (indexed merges above 1 KiB preserving lowest-rank/leftmost ties), `src/token_ingress.rs`, `src/token_count_abi.rs`.
  - Forward keys borrow packed static `.bin` bytes directly and verify upstream + packed SHA digests before encoder admission. **Never hand-edit `token_ranks/*.bin`.**
- **Provider wire, SSE & HTTP**:
  - `src/sse.rs` (provider-neutral byte framing across arbitrary UTF-8/CRLF splits and byte budgets), `src/provider.rs`, `src/chat_wire.rs`, `src/chat_content.rs`, `src/anthropic.rs`, `src/anthropic_request.rs`, `src/responses.rs`, `src/responses_request.rs`, `src/model_content.rs`.
  - `src/http.rs`, `src/cli_http.rs`, `src/model_account.rs`, `src/model_admission.rs`, `src/round_admission.rs`. The maintained patched async HTTP connector lives in `packages/vendor/reqwest`.
- **Agent loop, session, task & scheduling**:
  - `src/agent.rs`, `src/agent_http.rs`, `src/session/mod.rs` (live resource settlement), `src/task.rs` (frozen terminal candidates & persistence debt), `src/executor.rs`, `src/reactor.rs`.
  - `src/tool_policy.rs`, `src/tool_assembly.rs`, `src/tool_contract.rs`, `src/tool_execution.rs`, `src/tool_scheduler.rs`, `src/model_tool_wire.rs`, `src/prepared_tool_wire.rs`, `src/approval.rs`, `src/progress.rs`.
- **Checkpoints, journals & goal actors**:
  - `src/agent_checkpoint.rs`, `src/checkpoint_journal.rs`, `src/checkpoint_owned.rs`, `src/checkpoint_writer.rs` (Linux boot/PID-namespace/start-tick + pidfd death proof), `src/checkpoint_lineage.rs`, `src/checkpoint_wallet.rs`.
  - `src/checkpoint_control.rs` & `src/checkpoint_control/AGENTS.md`, `src/checkpoint_goal_{claim,codec,consume,context,policy}.rs`, `src/checkpoint_actor_{accounts,fees,handoff}.rs`, `src/checkpoint_storage_{abi,goal,handoff,store}.rs`.
- **Process supervision, HTML projection, Flow & usage**:
  - `src/process_launch.rs`, `src/process_supervisor.rs` (dedicated worker reaping full process groups until `ECHILD`), `src/process_boundary.rs` (lock/allocation-free post-fork child policy).
  - `src/html_projection.rs`, `src/html_tokenizer.rs`, `src/html_projection_abi.rs`.
  - `src/flow_graph.rs`, `src/flow_abi.rs`, `src/flow_branch.rs`, `src/flow_loop.rs`, `src/verdict_policy.rs`.
  - `src/pricing*.rs`, `src/usage.rs`, `src/usage_aggregate.rs`, `src/billing_contract.rs`, `src/billing_credits.rs`, `src/capacity*.rs`, `src/cli_*.rs`.
- **Generated modules (`src/generated_*.rs`)**:
  - All 8 `src/generated_*.rs` files (`generated_checkpoint_storage_abi.rs`, `generated_flow_abi.rs`, `generated_html_projection.rs`, `generated_html_projection_abi.rs`, `generated_loop_policy.rs`, `generated_token_count_abi.rs`, `generated_usage_aggregate.rs`, `generated_verdict_policy.rs`) derive from `contracts/` via `make contracts`. Never hand-edit them.

## Critical invariants

- **Hardware never limits work**: `executor.rs`, `reactor.rs`, `http.rs`, and `tool_scheduler.rs` start all eligible work on demand; legacy counts/hints size idle reuse only and never grant admission quotas or queues.
- **Joined teardown**: Every scoped worker, reactor job, child process group, and C-ABI call handle joins before returning or closing (`joined_calls.rs`).
- **Feature parity**: Default feature `provider-json-order` preserves insertion order; checkpoint-only consumers (including `tofu-db`) disable defaults because canonical codecs require sorted JSON objects. Always verify both default and `--no-default-features` builds when touching JSON or checkpoint code.
- **Explicit recovery proof**: `Journal::recover` and `handoff` require proven writer-process death (`checkpoint_writer.rs`), monotonic generations, and exact frontier/wallet validation — elapsed time never grants takeover (`docs/contracts/TOOL_EFFECT_RECOVERY.md`).

## Verification

```sh
# Default feature set (unified root workspace)
cargo test --locked --offline -p tofu-runtime

# Sorted-map / checkpoint-only build
cargo test --locked --offline -p tofu-runtime --no-default-features

# Focused integration suite (e.g. sse, agent, checkpoint_journal, token_ingress)
cargo test --locked --offline -p tofu-runtime --test token_ingress --test checkpoint_journal

# Generated contracts parity
make contracts-check
```
