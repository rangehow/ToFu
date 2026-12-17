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
macOS, PowerShell 5.1+ with .NET `ZipFile` on Windows). On Windows, build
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

Use `--skip-build` to package binaries that are already built, `--bin-dir DIR`
to point at a specific Cargo target output directory (used by CI), or `--out DIR`
to change the output root. `--deb` additionally builds the Debian package
through `desktop/build-deb.sh`; that package installs under `/opt/Tofu`, so use
the tarball when the application root must be writable by the user. Every
packaging path verifies the built frontend bundle with
`scripts/frontend_bundle_digest.mjs` before and after staging, and writes a
`.sha256` sidecar alongside the archive (the Windows path uses PowerShell).

## What is included

- `Tofu` — the `tofu` binary copied under its desktop name; argv[0] starts the
  desktop launcher (`packages/tofu-cli/src/desktop_launcher.rs`). Native Windows
  builds use `Tofu.exe` and the `.exe` payload names.
- `bin/` (with `target/release/` compatibility links on Unix) contains `tofu`, `tofu-manager`,
  `tofu-server`, `tofu-db`, `tofu-sql-authority`, `tofu-overleaf-mcp`,
  `tofu-node`, `tofu-fabric`, plus multicall aliases `tofu-engine`, `tofu-mcp-host`, and
  `tofu-project-cli` (hardlinked to `tofu-server` with automatic copy fallback).
- `static/` — the built browser application (pruned to files referenced by
  `static/vite/manifest.json` and digest-verified).
- `contracts/` — runtime contracts (`storage_v2.json`,
  `native_storage_connection_v2.json`, `tofudb_ir_v1.json`,
  `release_signing_public_v1.json`), `VERSION`, and `.tofu-prebuilt`.
- `install.sh` and `tofu.desktop` on Linux; `README-Windows.txt` and
  `Create-Tofu-Shortcut.ps1` on Windows.

For a local resource center check, run `./bin/tofu fabric self-check </dev/null`
from the extracted runtime root (on macOS, `Tofu.app/Contents/Resources`).
On Windows, extract the entire ZIP, run `.\Tofu.exe --help` once to create
the aliases, then run `'{}' | .\bin\tofu.exe fabric self-check` in PowerShell.
Check for `"ok":true` and `resource-center` in the result. Pairing and access
to a second device require a separate connection test.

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
root when it is writable. When installed read-only (for example `/opt/Tofu`,
macOS `Tofu.app`, or `C:\Program Files\Tofu`), the launcher and manager store
durable data and logs under the per-user directory:

- Linux: `$XDG_DATA_HOME/Tofu` (default `~/.local/share/Tofu`)
- macOS: `~/Library/Application Support/Tofu`
- Windows: `%LOCALAPPDATA%\Tofu` (fallback `%USERPROFILE%\AppData\Local\Tofu`)

Override the runtime root explicitly with `TOFU_DATA_DIR`. Desktop lifecycle
diagnostics are appended to `logs/desktop.log` and `logs/server-manager.log`
under that root.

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

The Windows artifact is an unsigned portable ZIP (`Tofu-<version>-windows-x86_64.zip`
plus `.sha256`), not an installer. Extract the full archive and double-click
`Tofu.exe` (or run it from PowerShell):

```powershell
Expand-Archive -Path Tofu-<version>-windows-x86_64.zip -DestinationPath Tofu
.\Tofu\Tofu.exe
```

Runtime behavior on Windows:
- **Zero console popups & anti-orphan process trees**: `Tofu.exe` and
  `tofu-manager.exe` launch background daemons (`tofu-server.exe`,
  `tofu-engine.exe`, `tofu-db.exe`, `tofu-sql-authority.exe`, `tofu-node.exe`)
  with `CREATE_NO_WINDOW` and attach managed child trees to Win32 Job Objects
  (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`).
- **Single-instance launch**: starting `Tofu.exe` a second time for the same
  data root reuses the active instance and opens its loopback URL in the
  default browser instead of colliding on the port.
- **Graceful shutdown & clean tray teardown**: clicking **Quit** in the system
  tray posts `WM_QUIT` to remove the Win32 notification icon cleanly, asks the
  manager to drain `tofu-server.exe`, `tofu-engine.exe`, and storage via
  supervised stdin EOF, and exits without leaving background processes.
- **Writable portable folder or read-only install**: extracting to a writable
  folder keeps `data/` and `logs/` beside `Tofu.exe`; installing read-only
  under `C:\Program Files\Tofu` automatically stores state under
  `%LOCALAPPDATA%\Tofu`.
- **Shortcuts & login autostart**: run `.\Create-Tofu-Shortcut.ps1` (bundled in
  the ZIP alongside `README-Windows.txt`) to create Desktop and Start Menu
  shortcuts, or add `-Autostart` to register login startup via
  `bin\tofu-node.exe autostart --enable` (`HKCU\...\Run`).

The ZIP is assembled by `scripts/build_desktop_bundle.sh` from the native
`bin/*.exe` and `target/release/*.exe` tree staged by
`scripts/stage_native_bundle.sh` using PowerShell `Compress-Archive`, after
verifying the built Vite frontend digest (`scripts/frontend_bundle_digest.mjs`).
`.github/workflows/desktop.yml` builds all desktop binaries (including
`tofu-manager.exe`) on `windows-latest`, assembles the ZIP, unpacks it, and
runs an executable smoke gate across `Tofu.exe`, `tofu.exe`, `tofu-manager.exe`,
`tofu-server.exe`, `tofu-db.exe`, `tofu-node.exe`, and multicall aliases
(`tofu-engine.exe`, `tofu-mcp-host.exe`, `tofu-project-cli.exe`) before
uploading the artifact.

There is no NSIS installer and no Authenticode code-signing certificate in this
pipeline. Windows Defender SmartScreen may warn on first run of the unsigned
executable ("More info" -> "Run anyway"); a signed installer remains a separate
follow-up. Build locally from source in Git Bash when a local Windows artifact
is needed.
