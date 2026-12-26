# `tofu-desktop-shell` — Cross-Platform Native Desktop Window Shell

## Scope & boundaries

Lightweight, zero-async desktop shell crate (`packages/tofu-desktop-shell/`)
shared by both `tofu-desktop` (the `Tofu` / `Tofu.exe` desktop launcher and
`tofu://pair` flow) and `tofu-node` (the system tray).

- **Owns**:
  - `src/geometry.rs` — `WorkArea`, `SurfaceKind`, `WindowGeometry`, DPI work-area normalization (`work_area_from_rect_and_dpi`), and balanced window placement (`compute_surface_geometry`).
  - `src/window.rs` — `WindowFrameStyle`, `rgb_to_win32_colorref`, `WINDOWS_APP_USER_MODEL_ID`, and cross-platform facades for native framing, icons, AppUserModelID, HKCU URL protocol registration, and `CREATE_NO_WINDOW`.
  - `src/windows.rs` — **sole Win32 desktop UI FFI module** (`#[cfg(windows)]`: `DwmSetWindowAttribute`, `LoadImageW`/`WM_SETICON`, `SPI_GETWORKAREA`/`GetDeviceCaps`, `ShellExecuteW`, `MessageBoxW`, `SetCurrentProcessExplicitAppUserModelID`, `RegCreateKeyExW`/`RegSetValueExW`, `GetUserDefaultLocaleName`).
  - `src/browser.rs` — standalone Chromium `--app=` discovery across Windows/macOS/Linux, isolated profile seeding (`prepare_isolated_shell_profile`), `?desktop=1` URL decoration, and OS default browser fallback.
  - `src/dialog.rs` — cross-platform native OS error dialog (`MessageBoxW`, `osascript`, `zenity`/`kdialog`) and path opener.
  - `src/locale.rs` — unified `DesktopLang` (`TOFU_LANG` -> OS locale -> POSIX locale -> EN).
- **Does not own**: server lifecycle supervision (`tofu-manager`), launcher state machine or splash/join HTTP servers (`tofu-desktop`), tray menus or node RPC (`tofu-node`).

## Invariants

- Depends only on `tofu-bytes-util` and `serde_json` (zero `tofu-manager`, `tokio`, or `tofu-core-rs` dependencies) so `tofu-node` and `tofu-desktop` share one single window/chrome authority without circular dependencies or heavy rebuilds.
- All `unsafe` Win32 FFI is isolated inside `src/windows.rs` behind `#[cfg(windows)]`.
- Zero production `.unwrap()`, `.expect()`, or `panic!()` macros.

## Verification

```sh
cargo test --locked --offline -p tofu-desktop-shell
cargo clippy --locked --offline -p tofu-desktop-shell --all-targets -- -D warnings
cargo check --locked --offline --target x86_64-pc-windows-gnu -p tofu-desktop-shell
```
