# tofu-manager guidance

Sole lifecycle manager for Tofu, completing Phase 2 of
`docs/RUST_REWRITE_EVIDENCE.md` ("Phase 2 progress"). The Python lifecycle
daemon (`supervisor.py` HTTP server + `server_manager.LifecycleManager`) has
been retired and deleted. `supervisor.py` is now a thin `os.execv` shim that
delegates directly to `tofu-manager manager --source-root <root>` while
serving as the checkout ownership sentinel, `supervisor.sh` runs `tofu-manager`
exclusively (failing closed if no binary is built; `TOFU_MANAGER_BINARY=<path>`
overrides binary lookup), and `server_manager.py` retains only small pure
inspection/probe/environment helpers imported by `serverctl.py`,
`supervisor_protocol.py`, `lib/`, and `serverctl_pkg/resident_service.py`.

- `packages/tofu-manager` is the single authority for lifecycle state, the
  supervisor HTTP protocol, `data/server-manager-state.json`, and
  `logs/server-manager.log`.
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
  Only the external preparation (the retired `serverctl.py` shim forwards to
  Rust `tofu ctl prepare-frontend`), detached
  background workers (`runtime_replica build`, `python_bytecode_cache sweep`,
  `engine_precertify --run`), resident host children (`resident.rs`), and the
  optional front-door child (`front_door.rs`, activated only when
  `TOFU_FRONT_LISTEN` is explicitly set; zero new env knobs) remain subprocess
  boundaries.
- Threads: never size anything from the host; requests get a thread each.
  `resource_policy.rs` never reads CPU count; only evict-only `retention`
  defaults in `personal` mode consult memory and disk observations.
- Worker leases (`runtime.rs`, `bytecode_cache.rs`) and checkout ownership
  (`ownership.rs`, watching the `supervisor.py` sentinel) follow the exact
  lease and ownership contracts; kernel faults (`EDQUOT`, `TCP_NODELAY`) are
  verified with `parity_shim.c` (`LD_PRELOAD`).
- Verify with `cargo fmt -p tofu-manager --check`,
  `cargo clippy --locked --offline -p tofu-manager --all-targets -- -D warnings`,
  `cargo test --locked --offline -p tofu-manager` (unit + Python oracle
  contract tests), and the Rust-only black-box suite
  `tests/server/rust_manager_parity/`; update
  `tests/server/rust_manager_parity/mapping.json` when coverage changes.
