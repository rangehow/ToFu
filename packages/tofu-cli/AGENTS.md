# tofu-cli guidance

Unified single `tofu` CLI binary (`packages/tofu-cli`, unified root Cargo
workspace member, `[[bin]] name = "tofu"`), the sole Rust CLI/control-plane
owner (`docs/RUST_REWRITE_EVIDENCE.md`).

- **In-process lifecycle manager (`src/manager_cmd.rs`)**: `tofu manager`
  invokes `tofu_manager` library entrypoints directly in-process with zero
  extra fork, retaining signal-pipe shutdown (`SIGTERM`/`SIGINT`) and in-place
  `/reload` re-exec with preserved resident-service descriptors.
- **Native lifecycle controller (`src/ctl/`, `src/approval.rs`,
  `src/login_url.rs`, `src/support_bundle.rs`)**: `tofu ctl
  <start|stop|restart|status|reload|logs|health|doctor|ensure|install-recovery|login-url|support-bundle|inspect-conversation|inspect-llm|prepare-frontend>`
  speaks loopback HTTP directly to `tofu-manager` (`src/http_client.rs`, no
  ambient proxy) with exact `supervisor_protocol` JSON payload parity,
  native human-approval gating (`lifecycle_approvals.json`), crontab boot
  recovery, redacted support bundles, and first-run login URL recovery.
- **Native artifact preflight (`src/prepare.rs`)**: `tofu ctl prepare-frontend`
  owns the manager's frontend build lock, canary browser admission, Vite
  validation/rebuild loop, and storage-engine child decision relay. When invoked
  by the manager (`TOFU_MANAGED_BY=supervisor-preflight`) it is validate-only:
  it never rebuilds or modifies `static/vite`, requires the on-disk manifest to
  match the slot deploy receipt's `frontend.manifestSha256`, and refuses a
  mismatch with both digests plus the recovery command; manual repair and
  `tofu install source` keep the rebuild loop.
- **Native diagnostics (`src/doctor.rs`, `src/healthcheck.rs`)**:
  `tofu doctor` and `tofu healthcheck [--runtime]` probe `/healthz`,
  `/api/health`, `/api/ready`, `/` HTML, supervisor `/health` and `/status`,
  live authority health, TofuDB/SQLite storage roots, `.server.lock`,
  `.storage-sidecar-lease.json`, cgroup memory, disk usage, listener PIDs,
  Chromium launch & glyph rendering, static HTML/CDN/ESM asset integrity, and
  the compiled Rust binary inventory.
- **Native bootstrap & installer (`src/bootstrap.rs`, `src/bootstrap_status.rs`,
  `src/bootstrap_providers.rs`, `src/bootstrap_install.rs`, `src/bounded_exec.rs`,
  `src/runtime_repair.rs`, `src/python_wheels.rs`)**:
  `tofu bootstrap`, `tofu status-page`, and `tofu install <source|exec>`
  own foreground native server supervision, loopback SSE status server + API
  config form, provider template/discovery/staging, native Rust source
  installation, and bounded subprocess watchdog/redaction. Legacy Python
  subcommands (`tofu install <pip|conda-deps|requirements|mypyc|wheels|artifacts|deps-json|tx|validate-pkgs>`
  and `tofu repair`) are retired and fail closed pointing to
  `tofu install source` or `install.sh`.
- **Packaged desktop dispatch (`tofu-desktop`, `tofu-desktop-shell`)**:
  `Tofu` / `Tofu.exe` / `tofu desktop` delegates cleanly via `tofu_desktop::DesktopHost`
  into `packages/tofu-desktop/` (launcher, splash/recovery, `tofu://pair`) and
  `packages/tofu-desktop-shell/` (Chromium `--app=`, Win32 DWM/icons/dialogs/locale).
- **Subcommand binary dispatch (`src/dispatch.rs`)**: `serve`, `engine`, `db`,
  `sql-authority`, `node`, `mcp-host`, `channel-stdio-link`, `agent-runtime`,
  `fabric`, and `xtask` discover sibling -> unified root `target/{release,debug}`
  -> `PATH` and `exec` cleanly on Unix, failing closed (exit 127) with searched
  paths and build hint when absent.
- **Constraints**: zero new third-party dependencies beyond root `Cargo.lock`,
  all environment knobs registered in `contracts/config_knobs_v1.json`, and
  zero hardware-derived limits (`contracts/resource_policy_v1.json`,
  `packages/tofu-manager/src/resource_policy.rs`).
- **Verify**:
  - `cargo fmt -p tofu-cli --check`
  - `cargo clippy --locked --offline -p tofu-cli --all-targets -- -D warnings`
  - `cargo test --locked --offline -p tofu-cli`
