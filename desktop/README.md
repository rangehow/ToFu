# Tofu desktop builds

Standalone portable bundles for Linux, macOS and Windows from the native Rust
runtime — no Python, no conda, no bundled interpreter.

**One artifact** ([remote execution](../docs/modules/remote_execution.md)):
the bundle contains the application server, the desktop node/tray and the
built web UI. Every install is a peer node that joins servers by pairing
(owner decision 2026-11-15); there is no separate controlled-end build.

## Quick build

Requirements: Rust (with the workspace toolchain), Node 22.12+, `npm`, `make`,
and the platform packaging tools (`dpkg-deb` on Debian/Ubuntu, `hdiutil` on
macOS, PowerShell 5.1+ with `Compress-Archive` on Windows). On Windows, build
and package from Git Bash (MSYS2 or Cygwin) so the POSIX packaging scripts can
run; the native payload is still a normal Windows `.exe` tree.

```bash
make desktop-bundle
```

The script [`scripts/build_desktop_bundle.sh`](../scripts/build_desktop_bundle.sh)
runs `make build-native`, builds the frontend, and stages the same runtime tree
used by server releases
([`scripts/stage_native_bundle.sh`](../scripts/stage_native_bundle.sh)).

Outputs:

| Host | Artifact |
| --- | --- |
| Linux | `dist/Tofu-<version>-linux-<arch>.tar.gz` |
| macOS | `dist/Tofu-<version>-macos-<arch>.dmg` (unsigned local build) |
| Windows | `dist/Tofu-<version>-windows-<arch>.zip` (unsigned portable bundle) |

Use `--skip-build` to package binaries that are already built, or
`--out DIR` to change the output root. `--deb` additionally builds the
Debian package through `desktop/build-deb.sh`; that package installs under
`/opt/Tofu`, so use the tarball when the application root must be writable by
the user. When the host provides a SHA-256 tool, packaging writes a `.sha256`
sidecar alongside the archive (the Windows path uses PowerShell).

## What is included

- `Tofu` — the `tofu` binary copied under its desktop name; argv[0] starts the
  desktop launcher (`packages/tofu-cli/src/desktop_launcher.rs`). Native Windows
  builds use `Tofu.exe` and the `.exe` payload names.
- `tofu-server`, `tofu-engine`, `tofu-db`, `tofu-sql-authority`,
  `tofu-manager`, `tofu-node`, MCP and project CLIs.
- `static/` — the built browser application.
- `contracts/`, `scripts/`, sources and package manifests for in-place repair
  and provenance.
- `install.sh`, `tofu.desktop` and the application icon for Linux integration
  (not included in the Windows ZIP).

`Tofu` starts the application's `tofu-manager` on loopback, asks it to start
the worker (storage, engine and resident services), opens the default browser
when the worker is ready, and runs `tofu-node --tray --local-server` for the
system tray, pairing and the local device link. Quitting the tray stops the
worker and the manager. `TOFU_DESKTOP_AGENT_TOKEN` is a one-shot process
capability minted by the launcher, handed through the manager environment to
the worker and the local node, and accepted only at the desktop poll boundary;
it is never stored.

Useful launcher flags:

```bash
Tofu --no-tray          # server and browser only
Tofu --no-browser       # server and tray only
Tofu --port 15001       # explicit loopback port
Tofu --project PATH     # run a checkout or a relocated bundle
```

## Linux

Extract the tarball and run the per-user integration script:

```bash
tar -xzf Tofu-<version>-linux-x86_64.tar.gz -C Tofu
cd Tofu
./install.sh --autostart     # menu entry, icon and login startup
./install.sh --uninstall     # remove owned entries, keep the bundle and data
```

`install.sh` stages, locks and rolls back menu/icon/login entries; application
data and the bundle are never deleted by uninstall. The optional `.deb`
installs to `/opt/Tofu` and registers the menu entry and icon system-wide; its
application root is root-owned, so the lifecycle manager needs a writable app
root and the tarball remains the recommended user install.

## macOS release trust

`dist/desktop/Tofu.app` is a native app bundle; the launcher resolves
`Contents/Resources` as the application root. Local builds are ad-hoc signed.
`scripts/verify_macos_dmg.sh` is the release gate for the final image; it
accepts `unsigned` for signing-paused builds or a Developer ID team id for a
signed release.

## Data and logs

The app keeps `data/`, `logs/` and other durable state under the application
root when it is writable. When installed read-only (for example `/opt/Tofu`),
the server uses the per-user data directory (`XDG_DATA_HOME` /
`~/.local/share/Tofu`). Desktop lifecycle diagnostics are appended to
`logs/desktop.log` next to that root.

## Verification

```bash
make desktop-bundle
dist/desktop/Tofu/Tofu --help          # Linux/macOS stage
dist/desktop/Tofu/Tofu.exe --help      # Windows stage
cargo test --locked --offline -p tofu-cli
cargo test --locked --offline --manifest-path packages/tofu-front-rs/host/Cargo.toml \
  --lib routes::devices::poll::tests::process_agent_polls_without_a_registry_record
```

For a packaging change, smoke-test install, launch, upgrade and uninstall on
the affected platform. The release workflow builds the server runtime archives
with the same staging script; desktop artifacts are built by this script.

## Windows

The Windows artifact is an unsigned portable ZIP, not an installer. Extract it
and run `Tofu.exe`; the launcher behaves like the Linux/macOS entry (manager,
worker, browser and tray) and keeps `data/`, `logs/` and the rest of the
mutable state under the extracted application root when it is writable.

```powershell
Expand-Archive -Path Tofu-<version>-windows-x86_64.zip -DestinationPath Tofu
.\Tofu\Tofu.exe
```

The ZIP is assembled by `scripts/build_desktop_bundle.sh` from the native
`target/release/*.exe` tree staged by `scripts/stage_native_bundle.sh`, using
PowerShell `Compress-Archive`, and ships a `.sha256` sidecar. The release
workflow builds it on `windows-latest`.

There is no NSIS installer, no installer-driven Start Menu integration and no
Authenticode signing in this pipeline. Windows SmartScreen may warn on the
unsigned executable; a signed installer remains a separate follow-up. Build
from source in Git Bash when a local artifact is needed.
