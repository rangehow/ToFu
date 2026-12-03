# Bootstrap guidance

## Scope

`bootstrap_pkg/` retains the standard-library install and runtime-probe
helpers that the installer and packaging tools still import directly:
`process_roles.py`, `resource_policy_generated.py`, `env_reexec.py`,
`runtime*.py`, the installer transaction/wheel modules and the thin Rust-CLI
bridges (`providers.py`, `runtime_checks.py`, `runtime_repair.py`).

The pre-boot **launcher** is Rust: `tofu bootstrap` in `packages/tofu-cli`
owns dependency diagnosis, bounded repair, the status page, the SIGKILL
watchdog and dotenv preflight. `bootstrap.py` is a pure `execv` shim and
`bootstrap_pkg/launcher.py` was deleted with that retirement.

## Editing rules

- Keep import-time dependencies minimal and tolerate the documented lean
  fallback environment. Do not import application modules merely for constants.
- `process_roles.py` owns the standard-library role/capability map used by
  application lifespan composition; `lib/process_roles.py` is its application
  import port.
- Preserve explicit environment re-exec, install status, and error reporting.
  A partial install must be recoverable and must not be reported as healthy.
- Derive resource defaults through the canonical runtime probe; do not add a
  second CPU, memory, or disk sizing heuristic.
- Make downloads, subprocesses, retries, temporary files, and cleanup bounded.
  Never print tokens or provider credentials.
- New launcher behavior belongs in `packages/tofu-cli/src/bootstrap.rs`, not in
  a new Python entrypoint.

## Verification

Run focused tests located with
`rg --files tests | rg '(bootstrap|install|runtime_probe)'`, then
`python3 scripts/check_developer_runtime_artifacts.py` when packaged bootstrap
behavior changes.
