# tofu-manager guidance

Sole lifecycle manager for Tofu. `supervisor.sh` launches `tofu-manager`
and uses `TOFU_MANAGER_BINARY` as the explicit binary override. The current
process boundaries are in `docs/ARCHITECTURE.md`.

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
- `resident.rs` starts native storage and independent execution children.
  It preserves the selected storage connection and recognizes old process
  records for draining. `TOFU_CORE_RS_BIN` overrides native execution discovery.
  Clean shutdown joins the process and waits for inherited lease references
  within the caller's drain deadline before retiring the record.
- Threads: never size anything from the host; requests get a thread each.
  `resource_policy.rs` never reads CPU count; only evict-only `retention`
  defaults in `personal` mode consult memory and disk observations.
- Worker leases (`runtime.rs`, `bytecode_cache.rs`) and checkout ownership
  (`ownership.rs`, watching the native manager manifest) follow the exact
  lease and ownership contracts; kernel faults (`EDQUOT`, `TCP_NODELAY`) are
  verified with `parity_shim.c` (`LD_PRELOAD`).
- Verify with `cargo fmt -p tofu-manager --check`,
  `cargo clippy --locked --offline -p tofu-manager --all-targets -- -D warnings`,
  `cargo test --locked --offline -p tofu-manager`. The inventory in
  `tests/server/rust_manager_parity/mapping.json` records lifecycle contract coverage.
