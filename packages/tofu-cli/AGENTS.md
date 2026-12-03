# tofu-cli guidance

Unified single `tofu` CLI binary (`packages/tofu-cli`, root Cargo workspace
member, `[[bin]] name = "tofu"`), the sole Rust CLI/control-plane owner
replacing `serverctl.py`, `healthcheck.py`, and `bootstrap_pkg/` entry glue
(`docs/RUST_REWRITE_EVIDENCE.md`).

- **In-process lifecycle manager (`src/manager_cmd.rs`)**: `tofu manager`
  invokes `tofu_manager` library entrypoints directly in-process with zero
  extra fork, retaining signal-pipe shutdown (`SIGTERM`/`SIGINT`) and in-place
  `/reload` re-exec with preserved resident-service descriptors.
- **Native lifecycle controller (`src/ctl.rs`, `src/approval.rs`,
  `src/login_url.rs`, `src/support_bundle.rs`)**: `tofu ctl
  <start|stop|restart|status|reload|logs|health|doctor|ensure|install-recovery|login-url|support-bundle|inspect-conversation|prepare-frontend>`
  speaks loopback HTTP directly to `tofu-manager` (`src/http_client.rs`, no
  ambient proxy) with exact `supervisor_protocol` JSON payload parity,
  native human-approval gating (`lifecycle_approvals.json`), crontab boot
  recovery, redacted support bundles, and first-run login URL recovery.
- **Native artifact preflight (`src/prepare.rs`)**: `tofu ctl prepare-frontend`
  owns the manager's frontend build lock, canary browser admission, Vite
  validation/rebuild loop and storage-engine child decision relay. It is the
  surface the retired `serverctl.py` shim forwards to.
- **Native diagnostics (`src/doctor.rs`, `src/healthcheck.rs`)**:
  `tofu doctor` and `tofu healthcheck [--runtime]` probe `/healthz`,
  `/api/health`, `/api/ready`, `/` HTML, supervisor `/health` and `/status`,
  `tofu-sql-authority status`, TofuDB/SQLite storage roots, `.server.lock`,
  `.storage-sidecar-lease.json`, cgroup memory, disk usage, listener PIDs,
  Chromium launch & glyph rendering, static HTML/CDN/ESM asset integrity, and
  the compiled Rust binary inventory.
- **Native bootstrap, installer & repair (`src/bootstrap.rs`, `src/bootstrap_status.rs`,
  `src/bootstrap_providers.rs`, `src/bootstrap_install.rs`, `src/bounded_exec.rs`,
  `src/install_tx.rs`, `src/runtime_repair.rs`, `src/python_wheels.rs`)**:
  `tofu bootstrap`, `tofu status-page`, `tofu install <exec|tx|wheels|artifacts|pip|conda-deps|requirements|mypyc>`,
  and `tofu repair [--check|--repair]` own the pre-boot repair launcher,
  loopback SSE status server + API config form, provider template/discovery/staging,
  bounded subprocess watchdog/redaction, transactional environment commit/cleanup,
  portable Python wheelhouse admission, and Wasmtime native runtime verification/repair.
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
  - `pytest -q tests/meta/test_tofu_cli.py tests/server/test_serverctl.py tests/test_healthcheck.py`
