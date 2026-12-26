# Desktop clients and connection lifecycle

The [remote execution map](modules/remote_execution.md) owns code routing;
[installation](INSTALL.md) owns source/runtime environment provisioning.

Desktop shutdown resolves the runtime directory and supervisor fallback ports at
its production entry point. Tests pass only a private instance directory and
fixture-owned endpoints: inheriting the host launcher would target the wrong
lock, process or supervisor. Checkout discovery also supports scratch directories
nested under an existing source tree.

## Client roles and capability boundaries

| Client / Component | Responsibility | UI/business authority |
| --- | --- | --- |
| Standalone Desktop App (`Tofu.exe` / `Tofu`) | Local application lifecycle (`tofu-manager` + `tofu-server` + `tofu-db`), isolated desktop app window (own profile, Win32 DWM outer frame, DPI-aware centered proportions, Tofu icon & AppUserModelID), system tray, and local/remote peer node (`tofu-node`) | Retained web application + shared runtime owners; node permissions and bridge protocol ([nodes and pairing](modules/remote_execution.md#nodes-and-pairing)) |
| Web Browser Tab | Authenticated access to the local desktop server (`http://127.0.0.1:<port>`) or a remote Home server; switchable anytime from the tray ("Open in Browser") | Retained web application (same backend engine as standalone window) |
| Browser Extension (`Tofu Browser Bridge`) | Bridges the user's **everyday Chrome/Edge browser** (already-logged-in sessions, cookies, open tabs, Site Packs) into either the standalone Desktop App or a remote server; public web pages already work built-in via headless Chromium CDP | Browser bridge protocol (`packages/tofu-browser/`); [browser automation](modules/browser_automation.md) |
| Android | Native profiles, credentials/cookies, WebView and supervisor integration | Retained web application; `android/AGENTS.md` |
| Headless node (`tofu node`) | The same node runtime without a UI or local server | Node permissions and bridge protocol; no application server/database |

**Why Standalone App, Browser Extension, and Computer Control are orthogonal (not redundant):**
- **Standalone App + Browser Extension**: The standalone app runs in its own isolated shell profile (`data/app-shell`) with zero browser clutter, and uses built-in headless Chromium CDP for public web pages. Your everyday logged-in accounts and open tabs still live in your daily Chrome/Edge browser, so installing `Tofu Browser Bridge` in your daily Chrome/Edge lets the standalone app read and act on those logged-in tabs over loopback (`127.0.0.1`).
- **Web Browser Tab + Computer Control**: A web page is strictly sandboxed by the browser and cannot capture external windows, inject mouse/keyboard input (`SendInput`/GDI), or run local shells/builds. Running the installed desktop app/tray node (`tofu-node`) supplies Computer Control, local file access, and terminal execution whether you interact with Tofu in the standalone desktop window OR in a web browser tab (local or remote Home paired via `tofu://pair`).

A client shell never creates a second conversation state machine or storage
authority. Conversation synchronization continues through the generated v3
schema served on HTTP v4. Device control is a separate authenticated capability
boundary, with owner/device addressing on enqueue, streams and settlement.

## Device connection and recovery

The [bridge v3 schema](../contracts/desktop_bridge_v3.schema.json) owns negotiation,
limits and replay lifetimes. An agent reports remaining execution slots and active
IDs. The server prioritizes cancellation, delivers only available new work, and
includes the addressed device plus the command's original pickup deadline.
Expired finite-deadline records reclaim only after execution and output ACK; a
monotonic server-time watermark refuses their stale replay. The clock conservatively
charges request elapsed time, so delayed first delivery cannot execute expired
work; very short pickup TTLs may be refused early. Legacy servers stay
compatible through pinned records and demand-driven local admission; incompatible explicit versions require an
upgrade, and an established v3 run never silently downgrades. Restart-durable
exactly-once device execution is not provided by this ephemeral bridge.

Each connection run owns one reusable HTTP Session and bounded wire prefixes.
Output-bearing polls ACK immediately; queued remainder drains before idle sleep.
Ordinary empty polls keep the async long-poll window. Waiters wake only for the
matching owner and explicit device. Proxy and CA configuration remain honored;
redirects and ambient netrc never change credential authority. Same-address
credential refresh can rebind a configured route in place.

Problem: unbounded lifetime ID retention and fixed worker limits eventually
refused useful work or underused larger devices. Decision: negotiated expiry
fences permit reclaim; each poll advertises the fixed `command_batch` delivery
credit and execution stays demand-driven. Only the resident output memory
budget follows the cached memory probe; overflow spools privately, wire
prefixes stay bounded, and shutdown joins execution before reclaiming spools.
CPU count and memory never size delivery or execution. Alternatives rejected:
forgetting IDs without expiry replays side effects; growing an entire HTTP body
with resident capacity can produce permanent 413 failures. See the bounded
[resource measurements](RESOURCE_CONTROL.md#desktop-device-resources).

## Native desktop bundle

`scripts/build_desktop_bundle.sh` stages the same lean native runtime tree as a
server release (`scripts/stage_native_bundle.sh`), asserts the built Vite
frontend digest before and after staging (`scripts/frontend_bundle_digest.mjs`),
and adds `Tofu` (`Tofu.exe` on Windows) — the `tofu` binary under its desktop
name. That entry starts the project's `tofu-manager`, asks it to start the
worker, opens the browser when the worker is ready, and runs `tofu-node --tray
--local-server`. The launcher mints one process capability, passes it through
the manager environment to the worker, and hands the same value to the local
node; only the desktop poll boundary accepts it. Quitting the tray stops the
worker and the manager.

An incomplete bundle can pass `tofu version --json` with exit code zero.
Both desktop bundles and updater archives require the standalone
`tofu-fabric` executable alongside `tofu-node`. The slot and platform
metadata share one binary digest list. On a matching host, the desktop
workflow checks the inventory for missing executables or paths outside the
bundle and runs `bin/tofu fabric self-check` with closed stdin. The command
must report `resource-center`. A browser shortcut or connection QR opens an
existing server and cannot supply this native runtime.

- **Unified cross-platform desktop launch, port auto-fallback & branded UI**
  (`packages/tofu-desktop/src/launcher/`, `packages/tofu-desktop/src/shell/`,
  `packages/tofu-desktop-shell/`, `packages/tofu-node/src/tray/`):
  - **Automatic loopback port resolution**: on Windows, macOS, and Linux,
    default launches probe IPv4 and IPv6 listeners (`GetExtendedTcpTable` for
    `AF_INET` + `AF_INET6` on Windows, `/proc/net/tcp{,6}` on Linux, `lsof` on
    macOS, plus IPv4/IPv6 loopback connect & bind checks). If default port
    `15000` is occupied by another application, Tofu automatically selects the
    next open loopback port (excluding the manager port), passes `PORT` and
    `BIND_HOST` explicitly in `POST /start` `serverEnv` so stale persisted
    manager state never pins an occupied port, retries across TOCTOU bind races,
    and notes the port switch in the splash UI and tray menu instead of failing.
    Only an explicit `--port N` fails closed (and offers one-click "Auto-Switch
    Free Port" recovery in the interactive shell).
  - **Instant branded splash & recovery shell + true standalone app window**:
    interactive launches bind an ephemeral loopback splash server immediately
    (<100ms) and open a warm-paper light/dark bilingual startup window in an
    isolated Chromium `--app=` profile (`data/app-shell` for Workspace, ephemeral
    profile for Splash and `tofu://pair` Dialog) with `--disable-extensions` and
    clean Edge/Chrome flags so everyday browser themes, sidebars, and extension
    icons never pollute Tofu's chrome. Window dimensions and centered placement
    are derived dynamically from the monitor's DPI-normalized usable work area
    (`SystemParametersInfoW(SPI_GETWORKAREA)` + `GetDeviceCaps(LOGPIXELSX)` on
    Windows) so 1080p@125%/150% laptops never clip behind the taskbar, and
    Windows 11/10 DWM attributes (`DWMWA_CAPTION_COLOR`, `DWMWA_BORDER_COLOR`,
    `DWMWA_TEXT_COLOR`, `DWMWA_WINDOW_CORNER_PREFERENCE`, `WM_SETICON` from
    `static/icons/tofu.ico`, and `AppUserModelID = Tofu.Desktop.App`) harmonize
    the outer frame with Tofu's 44px unified desktop chrome band (`index.html`
    `<meta name="theme-color">` + `39-shell-polish.css`). Users can switch to a
    regular browser tab anytime via `--browser-tab`, `TOFU_DESKTOP_WINDOW_MODE=browser`,
    or the system tray's **Open in Browser** action.
    The splash displays live startup stages, port-switch notices, seamless
    workspace handoff, and an interactive failure recovery view (Retry,
    Auto-Switch Free Port, Copy Diagnostics). If no browser can open, native OS
    error dialogs (`MessageBoxW`, `osascript`, `zenity`/`kdialog`) report the
    localized failure and log paths.
    - **One-click Resource Fabric enrollment (`tofu://pair`) & live tray hot-reload**
      (`packages/tofu-desktop/src/join/`, `packages/tofu-node/src/links.rs`,
      `packages/tofu-node/src/tray/`, `frontend/src/features/devices/wizard.ts`):
      - Windows Inno Setup (`HKCU\Software\Classes\tofu`, plus idempotent per-user
        HKCU self-registration in `Tofu.exe` for portable installs), macOS
        (`CFBundleURLTypes`), and Linux (`MimeType=x-scheme-handler/tofu;` +
        `xdg-mime default`) register the `tofu://` custom URL protocol with zero
        Administrator privileges.
      - Clicking "Connect this computer in Tofu Desktop" in the Home server's
        Add Device wizard starts `ensureRelay()` (so SSO-gated Homes bridge
        automatically) and opens `tofu://pair?link=...`. `Tofu` validates the
        pairing link, shows one calm bilingual local-consent dialog (full
        collaboration vs read-only, login autostart, background service),
        redeems via `tofu-node attach`, persists permissions and autostart,
        ensures the background tray/node is running, and displays the
        verification fingerprint. An already-running `tofu-node --tray`
        hot-reloads `~/.tofu/desktop_agent.json` changes within 1 second
        without restart. On the server side, Step 3 offers one-click
        "Confirm & Enable Full Access".
  - **Unified branded system tray across Windows, macOS, and Linux**: `tofu-node`
    decodes `static/icons/pwa-192.png` at compile time (`tray/icon.rs`) into
    crisp RGBA (Windows/macOS) and multi-resolution ARGB32 HiDPI pixmaps
    (Linux SNI), displays live status tooltips and active local address + copy
    action, opens Tofu on Windows double-click or Linux SNI activate, uses
    instant Win32 `MessageBoxW` / `ShellExecuteW` on Windows, and registers the
    packaged `Tofu --no-browser` launcher when enabling login autostart.
- On Windows, the launcher and lifecycle manager use native Win32 primitives:
  - `Tofu.exe` builds under the GUI subsystem (`windows_subsystem = "windows"`)
    so launching from Explorer or the installer never flashes a console window;
    CLI invocations attach to a parent console via `AttachConsole` and preserve
    redirected handles. Background processes spawn with `CREATE_NO_WINDOW` and
    attach to Win32 Job Objects (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) to prevent
    orphan process trees; `Tofu.exe` holds `Local\TofuNativeDesktopInstance` and
    exposes `Tofu.exe desktop --stop` for graceful storage drain, while Inno
    Setup (`desktop/windows/Tofu.iss`) pairs branded HiDPI PNG wizard artwork
    (`wizard-sidebar.png`, `wizard-small.png`) with `[Code]` `PrepareToInstall`
    / `InitializeUninstall` service detection (`OpenMutexW` + `CreateFileW`
    lock probes), interactive bilingual force-close confirmation (automatic in
    silent installs), graceful `Tofu.exe desktop --stop` drain, ordered
    `taskkill.exe /F /T` cleanup across all Tofu daemons, and lock-release
    verification before replacing files.
  - Startup diagnostics write to `logs\desktop.log` and `logs\server-manager.log`;
    interactive failures surface in the recovery shell or native bilingual
    `MessageBoxW` fallback (suppressed in headless `--no-browser --no-tray` runs
    or when `TOFU_DESKTOP_NO_DIALOG=1`).
  - Default browser fallback uses `ShellExecuteW("open", url)` (falling back to
    `rundll32` only if `ShellExecuteW` fails), and TCP listener port attribution
    uses `iphlpapi::GetExtendedTcpTable` across both IPv4 and IPv6.
- **Windows verbatim path (`\\?\`) normalization & engine state-file handoff**:
  Problem: raw `std::fs::canonicalize` on Windows returns `\\?\C:\...` verbatim
  paths; the NT kernel disables `/` normalization on verbatim paths, so joining
  POSIX relative literals (`static/vite`, `assets/...`,
  `projections/tofudb-search`) failed with `ERROR_INVALID_NAME` (`os error
  123`) during `prepare-frontend` and storage-plan setup, causing silent exits
  under the GUI subsystem. Separately, spawning `tofu-engine.exe` before
  publishing its `starting` record could race a fast `ready` write. Decision:
  converge canonicalization onto `tofu_manager::win32::{canonical_path,
  normalize_path}`, join slash-separated relative paths component-by-component
  (`join_posix_rel`), align `tofu-front-host::auth_mode::data_dir()` with
  `%LOCALAPPDATA%\Tofu\data`, and pre-publish `execution-service.json`
  (`pid: 0, state: "starting"`) before `CreateProcess` so `tofu-engine.exe`
  owns all subsequent state writes. Alternatives rejected: replacing `/` only
  inside `frontend_artifact` leaves `TOFU_PROJECT_PATH` and `TOFU_DATA_DIR`
  poisoned for every downstream crate (`resident.rs`, `native_engine.rs`,
  `tofu-server`, `tofu-front-host`).
- A per-runtime-root launcher lock prevents duplicate instances and opens the
  running browser URL on a second double-click.
- Supervised worker (`tofu-server.exe`), execution engine (`tofu-engine.exe`),
  and storage authority (`tofu-db.exe` / `tofu-sql-authority.exe`) drain cleanly
  on supervised stdin EOF before forced termination; the tray posts `WM_QUIT`
  and drops its notification icon before exit.
- Read-only installs (such as `C:\Program Files\Tofu`, `/opt/Tofu`, or macOS
  `Tofu.app`) automatically fall back to the per-user runtime root resolved by
  `packages/tofu-manager/src/datapaths.rs`: `$XDG_DATA_HOME/Tofu` (default
  `~/.local/share/Tofu`) on Linux and macOS, and `%LOCALAPPDATA%\Tofu` on
  Windows (`data/` and `logs/`). On Windows, run `Create-Tofu-Shortcut.ps1`
  once as Administrator to materialize the `bin\` runtime aliases inside a
  read-only folder (and optionally create Desktop/Start Menu shortcuts or
  `HKCU\...\Run` autostart pointing to `Tofu.exe --no-browser` via
  `--app-path` / `--arg --no-browser` / `--cwd`).
- The default Windows package is a per-user installer. The optional
  portable ZIP shares the same deduplicated payload. Repeating multicall
  aliases in the package would duplicate entire executables.
  `scripts/stage_native_bundle.sh`
  (automatically for `.exe`, or via `--no-hardlink-dups`) and
  `scripts/build_desktop_bundle.sh` omit `target/release/`, move `bin/tofu.exe`
  to `Tofu.exe`, store each unique `.exe` once, and write `bin/hardlinks.tsv`
  (`alias<TAB>target`). `tofu-cli` (`Tofu.exe` / `bin/tofu.exe`) and
  `Create-Tofu-Shortcut.ps1` materialize those aliases idempotently via NTFS
  hardlinks (no Administrator privileges required, with atomic copy fallback on
  non-NTFS drives), while Unix `.tar.gz`/`.tar.zst` bundles keep POSIX
  hardlinks directly in the archive. The multi-resolution Windows icon lives at
  `static/icons/tofu.ico` (16/32/48/256 px PNG-compressed RGBA frames);
  `packages/tofu-cli/build.rs` embeds it into the Windows `tofu` binary when
  `llvm-rc`, `rc.exe`, or `windres` is present without adding crates to
  `Cargo.lock`.
- The desktop download index (`packages/tofu-front-rs/host/src/routes/devices/distribution.rs`)
  serves only attested `rust-native` artifacts. For Windows it verifies the
  native EXE's build metadata, PE header, size and SHA-256. It also
  quarantines legacy pre-Rust `.exe` installers (which had broken NSIS BMP
  wizard resources) and normalizes `aarch64` manifests to `arm64`.
- `POST /api/v4/desktop/build` (`packages/tofu-front-rs/host/src/routes/devices/desktop_release.rs`)
  returns `501 Not Implemented` (`code: "desktop_builder_unavailable"`,
  `in_process_builder: false`, `execution_mode: "external_workflow"`) without
  writing a phantom `queued` entry to `desktop_dist/manifest.json`, because no
  in-process builder exists. The storage route census checks the exact status
  and problem code for this operation.

Windows users previously had to extract a ZIP and find the launcher.
The [Windows installer](../desktop/README.md#windows) now uses Inno Setup
to install for the current user and create shortcuts. The Windows runner in
`.github/workflows/desktop.yml` checks installation, reinstallation, runtime
inventory, the frontend digest, **a live headless launch of
`Tofu.exe --no-browser --no-tray` reaching `/api/ready` (`ready: true`) and `/`**,
live in-place upgrade while services are verified ready (failing closed if
`/api/ready` does not reach `ready: true`), and removal while retaining user
data. The EXE is unsigned. The optional `--portable-zip` path remains for
manual deployments. `scripts/build_desktop_bundle.sh` detects the Windows PE
machine architecture (`x86_64` vs `aarch64`) directly from `tofu.exe` so
cross-packaging never depends on host `uname -m`, and both desktop and release
paths check each staged executable's PE signature, 64-bit optional header,
executable flags and machine type. The installer loader itself may be 32-bit.
Both Inno Setup and `.NET ZipFile` release/portable ZIP paths explicitly
include the hidden `.tofu-prebuilt` marker. During first launch, storage
preparation preserves the Windows drive or UNC share when resolving paths
whose final components do not exist yet.

The macOS builder reads the architecture from the staged launcher with
`lipo`, passes `--platform darwin-<arch>` to `scripts/stage_native_bundle.sh`
so Mach-O architecture checks run at staging time, omits Linux-only
`tofu.desktop`/`install.sh` from `Tofu.app`, and calls
`scripts/verify_macos_dmg.sh` on the final DMG before writing the checksum and
attestation. The read-only mount must contain the expected app identity,
version, frontend and runtime binaries of the same architecture. The verifier
checks signature integrity for ad-hoc builds and requires the configured team,
stapled ticket and Gatekeeper checks for Developer ID builds. Renaming a
host-labelled image after packaging could leave an incorrect label on a
mixed-architecture build.

Run `node --test tests/windows_desktop_packaging.test.cjs tests/unix_desktop_packaging.test.cjs` (executed
automatically on every push/PR by `.github/workflows/ci.yml` alongside
`tests/android_apk_verification.test.cjs` and the Linux `ios-core` Swift suite)
for the isolated Windows EXE/ZIP/updater and Linux/macOS archive verification
fixtures. Local Windows development can run `desktop/windows/dev_build.ps1` and
`node desktop/windows/smoke_test.mjs` directly to execute the exact same live
launch and installer smoke checks as CI.

## Linux bundle integration and login startup

For an extracted full-app Linux bundle, `bash install.sh --autostart` registers
the menu/icon and opts into desktop-login startup. `--no-autostart` disables it;
a plain rerun preserves the existing choice and refreshes an enabled entry when
the bundle moves. `--uninstall` removes owned integration entries only, retaining
the executable and all application data. This bundle script is distinct from the
source-checkout dependency installer described above.

Problem: copying an icon before validating/publishing the menu could corrupt a
previous installation on failure. Decision: preflight all inputs, acquire a
per-user writer lock, stage menu/icon/login candidates and backups, then publish;
errors or catchable termination roll back the entries. Symlink targets and an
uninstall from a superseded bundle fail without deleting the current entries.
A hard kill can leave a lock/backups for explicit recovery; rollback failure
reports and retains the backup path. Alternative rejected: independent writes
leave mixed versions and make an unsuccessful upgrade look installed.

The desktop app's login-startup toggle uses HKCU Run on Windows, XDG
autostart on Linux and a per-user LaunchAgent on macOS. No administrator rights
or credentials in startup entries are needed. Publication is atomic on Unix;
a failed toggle keeps the prior entry and does not persist success. Unix entries
take effect at the next login. Native installer/build smoke gates remain the
platform release authority.
