# Desktop packaging guidance

## Scope

`desktop/` owns the native desktop bundle contract: the `Tofu` launcher entry,
Linux menu/login integration, Debian metadata, the Windows installer, the
optional portable ZIP and the platform packaging scripts. The launcher implementation lives in
`packages/tofu-cli/src/desktop_launcher.rs`; the tray, pairing and device
protocol live in `packages/tofu-node/`. Server lifecycle and settings logic do
not move into this directory.

## Editing rules

- Package the native runtime tree staged by
  `scripts/stage_native_bundle.sh`; never reintroduce a bundled interpreter,
  PyInstaller `_internal/` layout or `requirements.txt`.
- `Tofu` is the `tofu` binary under its desktop name. Keep argv[0] dispatch,
  the desktop entry `Exec` path and installer naming in sync.
- Preserve platform install, update, launch and uninstall semantics. Paths and
  subprocess arguments must be quoted and validated.
- Never embed credentials, signing material, machine-specific paths or private
  endpoints in source or installers. The process capability is minted per
  launch and is never written to disk.
- Keep installer artifact names, versions, checksums and release publication
  rules aligned with the build script.

## Verification

Build the affected artifact with `make desktop-bundle`, then smoke-test
install, launch, upgrade and cleanup. Focused checks:

```sh
cargo test --locked --offline -p tofu-cli
cargo test --locked --offline --manifest-path packages/tofu-front-rs/host/Cargo.toml \
  --lib routes::devices::poll::tests::process_agent_polls_without_a_registry_record
```

Windows ships a per-user EXE built by Inno Setup from the staged native
payload. Git Bash and Linux cross builds under Wine use the same script.
Keep `desktop/windows/Tofu.iss`, the default EXE build, its attestation,
the authenticated download checks and the Windows install/upgrade/uninstall
job in sync. Preserve user data on removal. The opt-in `--portable-zip` path
uses PowerShell and .NET ZipFile. Both use the same validated staging tree.
The Windows build currently has no Authenticode signing step.
