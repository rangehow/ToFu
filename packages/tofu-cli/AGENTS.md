# tofu-cli guidance

Unified single `tofu` CLI binary (`packages/tofu-cli`, root Cargo workspace
member, `[[bin]] name = "tofu"`), establishing the Rust CLI/control-plane
owner that replaces `serverctl.py`, `healthcheck.py`, and `bootstrap_pkg/`
entry glue (`docs/RUST_REWRITE_EVIDENCE.md`).

- **In-process lifecycle manager (`src/manager_cmd.rs`)**: `tofu manager`
  invokes `tofu_manager` library entrypoints directly in-process with zero
  extra fork, retaining signal-pipe shutdown (`SIGTERM`/`SIGINT`) and in-place
  `/reload` re-exec with preserved resident-service descriptors.
- **Native lifecycle controller (`src/ctl.rs`)**: `tofu ctl
  <start|stop|restart|status|reload|logs|health|doctor>` speaks loopback HTTP
  directly to `tofu-manager` (`src/http_client.rs`, no ambient proxy) with
  exact `supervisor_protocol` JSON payload parity, reusing
  `tofu_manager::resource_policy`, `datapaths`, `fingerprint`, and
  `lockstatus` as single sources of truth.
- **Native diagnostics (`src/doctor.rs`)**: `tofu doctor` / `tofu ctl health`
  probe `/healthz`, `/api/health`, `/api/ready`, supervisor `/health` and
  `/status`, `.server.lock`, `.storage-sidecar-lease.json`, listener PIDs,
  and the compiled Rust binary inventory.
- **Standalone binary dispatch (`src/dispatch.rs`)**: `serve`, `engine`, `db`,
  `sql-authority`, `node`, `mcp-host`, `channel-stdio-link`, `agent-runtime`,
  `fabric`, and `xtask` discover sibling -> repo `target/{release,debug}` ->
  package `target/{release,debug}` -> `PATH` and `exec` cleanly on Unix,
  failing closed (exit 127) with searched paths and build hint when absent.
- **Constraints**: zero new third-party dependencies beyond root `Cargo.lock`,
  zero unregistered environment knobs (`scripts/check_config_knobs.py`), and
  zero hardware-derived limits (`tests/meta/test_hardware_never_limits_work.py`).
- **Verify**:
  - `cargo fmt -p tofu-cli --check`
  - `cargo clippy --locked --offline -p tofu-cli --all-targets -- -D warnings`
  - `cargo test --locked --offline -p tofu-cli`
  - `pytest -q tests/meta/test_tofu_cli.py`
