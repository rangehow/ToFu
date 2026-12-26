# Tofu desktop builds

Native Rust desktop packages for Linux, macOS and Windows.

**One artifact** ([remote execution](../docs/modules/remote_execution.md)):
the bundle contains the application server, the desktop node/tray and the
built web UI. Every install is a peer node that joins servers by pairing
(owner decision 2026-11-15); there is no separate controlled-end build.

## Quick build

Requirements: Rust (with the workspace toolchain), Node 22.12+, `npm`, `make`,
and the platform packaging tools (`dpkg-deb` on Debian/Ubuntu, `hdiutil` on
macOS, Inno Setup 6.3+ on Windows). On Windows, build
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
| Windows | `dist/Tofu-<version>-windows-<arch>.exe` (per-user installer) |

Use `--skip-build` to package binaries that are already built, `--bin-dir DIR`
to point at a specific Cargo target output directory (used by CI), or `--out DIR`
to change the output root. `--deb` additionally builds the Debian package
through `desktop/build-deb.sh`; that package installs under `/opt/Tofu`, so use
the tarball when the application root must be writable by the user. Every
packaging path verifies the built frontend bundle with
`scripts/frontend_bundle_digest.mjs` before and after staging, and writes
`.sha256` and `.attestation.json` files beside the package.

Linux tarballs and Debian packages use the ELF architecture of the staged
launcher. Cross builds can pass an ARM64 or x86-64 output directory via
`--bin-dir`. Packaging stops if any bundled Tofu binary targets another CPU.

## What is included

- `Tofu` — the `tofu` binary copied under its desktop name; argv[0] starts the
  desktop launcher (`packages/tofu-desktop/src/launcher/`). Native Windows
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
- `install.sh` and `tofu.desktop` on Linux only (never bundled inside macOS
  `Tofu.app`); `README-Windows.txt` and `Create-Tofu-Shortcut.ps1` on Windows.

For a local resource center check, run `./bin/tofu fabric self-check </dev/null`
from the extracted runtime root (on macOS, `Tofu.app/Contents/Resources`).
On Windows, open the install directory, run `.\Tofu.exe --help` once to create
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
Tofu --no-tray          # server and desktop window only
Tofu --no-browser       # server and tray only (background/login startup)
Tofu --browser-tab      # open in the default browser tab instead of standalone app window
Tofu --stop             # gracefully stop a running desktop instance for this install
Tofu --port 15001       # explicit loopback port (default 15000 auto-switches if busy)
Tofu --project PATH     # run a checkout or a relocated bundle
```

Set `TOFU_DESKTOP_WINDOW_MODE=browser` to always open Tofu in your default
browser tab instead of standalone Chromium `--app=` window mode, or `TOFU_LANG=zh|en`
to override OS locale detection for the splash screen and system tray.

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
durable data and logs under the per-user directory resolved by
`packages/tofu-manager/src/datapaths.rs`:

- Linux and macOS: `$XDG_DATA_HOME/Tofu` (default `~/.local/share/Tofu`)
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

Open `Tofu-<version>-windows-x86_64.exe` and choose Install. The branded Inno
Setup wizard detects any running Tofu services (`Tofu.exe`, `tofu-manager.exe`,
`tofu-server.exe`, `tofu-engine.exe`, `tofu-db.exe`, `tofu-node.exe`), offers
one-click force-close after a graceful storage flush (`Tofu.exe desktop --stop`),
creates Start Menu and optional desktop shortcuts (`AppUserModelID: Tofu.Desktop.App`),
optionally registers login autostart (`HKCU\...\Run\TofuAgent`), and offers to
launch Tofu. The default directory is `%LOCALAPPDATA%\Programs\Tofu` (editable on
fresh install, preserved automatically on in-place upgrade). Use Windows Installed
apps to uninstall (running services are stopped cleanly; user data and logs stay
intact). The EXE is unsigned and Windows may show a publisher warning.

The build runs `ISCC.exe` from the PATH or the standard Inno Setup 6 directory.
On an x86-64 Linux host with MinGW-w64, the Rust Windows GNU target and
Wine with WoW64, install Inno Setup into the Wine prefix. Put the directory
containing `ISCC.exe` on PATH and run in a graphical session or under Xvfb.

```bash
cargo build --locked --release --target x86_64-pc-windows-gnu \
  --bin tofu --bin tofu-server --bin tofu-manager --bin tofu-db --bin tofu-node \
  --bin tofu-fabric --bin tofu-sql-authority --bin tofu-overleaf-mcp
npm run build:frontend
bash scripts/build_desktop_bundle.sh --skip-build --bin-dir target/x86_64-pc-windows-gnu/release
```

An EXE-only binary directory selects Windows packaging. `scripts/build_desktop_bundle.sh`
reads the PE target architecture (`x86_64` or `aarch64`) directly from `tofu.exe`
rather than host `uname -m`, and `scripts/stage_native_bundle.sh` rejects PE
(or macOS Mach-O) payloads that do not match the detected target architecture.
Native Windows CI exercises installation, live-running in-place upgrade
(failing explicitly if `/api/ready` never reaches `ready: true`), and removal
on Windows itself.

For a portable archive, run `scripts/build_desktop_bundle.sh --portable-zip`
in Git Bash with PowerShell and .NET ZipFile. Extract the whole archive
before opening `Tofu.exe`. Settings offers the installer only.

Runtime behavior on Windows:
- **Zero console popups, visible startup errors & anti-orphan process trees**:
  `Tofu.exe` uses the GUI subsystem (attaching to a parent console only for
  CLI invocations), writes lifecycle diagnostics to `logs\desktop.log`, and
  surfaces any interactive startup failure in a native Win32 error dialog with
  the exact error and log file paths (suppressed under `--no-browser --no-tray`
  or `TOFU_DESKTOP_NO_DIALOG=1`). Background daemons (`tofu-server.exe`,
  `tofu-engine.exe`, `tofu-db.exe`, `tofu-sql-authority.exe`, `tofu-node.exe`)
  spawn with `CREATE_NO_WINDOW` and attach to Win32 Job Objects
  (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`).
- **Single-instance launch & native browser opening**: starting `Tofu.exe` a
  second time for the same data root reuses the active instance and opens its
  loopback URL via `ShellExecuteW` instead of colliding on the port.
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
  shortcuts, or add `-Autostart` to register `Tofu.exe --no-browser` for login
  startup via `bin\tofu-node.exe autostart --enable --app-path Tofu.exe --arg --no-browser --cwd <bundle_root>`
  (`HKCU\...\Run`, avoiding any console window at login).

The [installer definition](windows/Tofu.iss) consumes the checked native
tree from `scripts/stage_native_bundle.sh` via `desktop/windows/package.sh`.
For fast native Windows iteration without rebuilding `tofu-server`/`tofu-db`/Vite,
run `.\desktop\windows\dev_build.ps1 -Fast -Run` (or `-Test`, `-Full -Smoke`).
The Windows job in `.github/workflows/desktop.yml` and local Windows dev share
`desktop/windows/smoke_test.mjs` to check installation, reinstallation, runtime
inventory, the frontend digest, **a live headless launch of
`Tofu.exe --no-browser --no-tray` reaching `/api/ready` (`ready: true`), `/`
Vite assets, and `data/tofudb-authority/CONTROL`**, live in-place upgrade, and
removal while retaining user data.
