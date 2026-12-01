# tofu-manager guidance

Rust lifecycle manager, Phase 2 of `docs/RUST_REWRITE_EVIDENCE.md` ("Phase 2
progress"). It replaces `supervisor.py` + `server_manager.LifecycleManager`
behind the same HTTP protocol, state file and `logs/server-manager.log` layout;
`supervisor.sh` auto-selects a compiled `tofu-manager` binary by default (set
`TOFU_MANAGER_BINARY=python` to force `supervisor.py`, or a path to override).

- Behaviour parity is defined by the Python owner. Change both, or change the
  Python one first and port it; never let the two drift silently.
- Every refusal is decided before `stop_locked(.., keep_desired_running=true)`
  in `LifecycleManager::restart` (the commit point); after it, failures go to
  `replacement_failed` and the failure budget, never to a latch.
- Zero policy bridge: `serverctl_pkg/manager_bridge.py` and `src/bridge.rs`
  have been eliminated. Resource composition (`resource_policy.rs`, derived
  from `contracts/resource_policy_v1.json`), local placement
  (`local_placement.rs`), bytecode cache leasing/sweeps (`bytecode_cache.rs`),
  worker runtime replica selection/rejection/builds (`runtime.rs`), storage
  contract identity, known-good retention/rollback deployment and background
  precertification gating (`toml_lite.rs`, `native_engine.rs`,
  `certification.rs`), log retention (`log_retention.rs`), lead audit
  (`lead_audit.rs`), process-owner exit records (`process_owner.rs`), and
  execution-plan drift checks (`execution_plan.rs`) all run natively in Rust.
  Only the external preparation (`serverctl.py prepare-frontend`), detached
  background workers (`runtime_replica build`, `python_bytecode_cache sweep`,
  `engine_precertify --run`), resident host children (`resident.rs`), and the
  optional front-door child (`front_door.rs`, activated only when
  `TOFU_FRONT_LISTEN` is explicitly set; zero new env knobs) remain subprocess
  boundaries.
- Threads: never size anything from the host; requests get a thread each.
  `resource_policy.rs` never reads CPU count; only evict-only `retention`
  defaults in `personal` mode consult memory and disk observations.
- Worker leases (`runtime.rs`, `bytecode_cache.rs`) and checkout ownership
  (`ownership.rs`) are ports with the Python owners' exact rules; parity
  faults that cannot be monkeypatched into a process are injected by
  `parity_shim.c` (`LD_PRELOAD`).
- Verify with `nice -n 19 ionice -c3 cargo test|clippy -p tofu-manager`,
  `cargo fmt -p tofu-manager --check`, then
  `tests/server/rust_manager_parity` (both implementations) and update
  `tests/server/rust_manager_parity/mapping.json` when coverage changes.
