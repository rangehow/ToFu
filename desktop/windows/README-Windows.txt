Tofu Desktop for Windows (Native Rust Portable Bundle)
======================================================

This is the standalone native Rust portable ZIP (`Tofu-<version>-windows-x86_64.zip`).
It has ZERO Python runtime, ZERO NSIS/Inno wizard installers, and ZERO external DLL
dependencies. Do NOT use legacy `Tofu-Setup-*.exe` installers from older releases.

Quick Start / 快速开始
----------------------
1. Extract the ENTIRE ZIP archive into a folder of your choice:
   - Portable mode (data & logs stored beside Tofu.exe):
     e.g. C:\Users\<YourName>\Tofu\
   - Read-only install (e.g. C:\Program Files\Tofu\):
     Run `.\Create-Tofu-Shortcut.ps1` once from an Administrator PowerShell so
     the `bin\` runtime aliases are created inside the install folder; Tofu
     automatically stores user data and logs in %LOCALAPPDATA%\Tofu\.

2. Double-click `Tofu.exe`.
   - Tofu starts the local Rust lifecycle manager, storage engine, web server,
     and Windows system-tray icon, then opens Tofu in your default browser.
   - Launching `Tofu.exe` a second time reuses the running instance and opens
     its browser window instead of starting a duplicate server.

3. Windows SmartScreen Notice / SmartScreen 提示:
   - This portable ZIP is currently unsigned (no Authenticode certificate).
   - If Windows Defender SmartScreen prompts on first launch, click
     "More info" (更多信息) -> "Run anyway" (仍要运行).

4. Quit Cleanly / 安全退出:
   - Right-click the Tofu icon in the Windows notification area (system tray)
     and choose "Quit" (退出). This gracefully stops the server, storage
     authority, and execution engine with zero leftover background processes.

Desktop / Start Menu Shortcuts & Login Autostart / 快捷方式与开机自启
--------------------------------------------------------------------
Right-click `Create-Tofu-Shortcut.ps1` -> "Run with PowerShell" to create
Desktop and Start Menu shortcuts for `Tofu.exe`.

From PowerShell you can also run:
  .\Create-Tofu-Shortcut.ps1                       # Create Desktop + Start Menu shortcuts
  .\Create-Tofu-Shortcut.ps1 -Autostart            # Also enable Tofu Node login autostart
  .\Create-Tofu-Shortcut.ps1 -Remove               # Remove shortcuts
  .\Create-Tofu-Shortcut.ps1 -Remove -Autostart    # Also disable Tofu Node login autostart

CLI & Diagnostics / 命令行诊断
------------------------------
Each unique native binary is stored once in the ZIP (at `Tofu.exe` and under
`bin\`). On first launch of `Tofu.exe` (or when running
`Create-Tofu-Shortcut.ps1`), the multicall aliases listed in `bin\hardlinks.tsv`
(`tofu.exe`, `tofu-engine.exe`, `tofu-mcp-host.exe`, `tofu-project-cli.exe`,
and `tofu-manager.exe` when aliased) are materialized as zero-extra-byte NTFS
hardlinks (with automatic copy fallback on non-NTFS drives).

  .\Tofu.exe version
  .\bin\tofu.exe version
  .\bin\tofu.exe doctor
  .\bin\tofu.exe ctl status

Troubleshooting / 排障日志
--------------------------
Check `logs\desktop.log`, `logs\server-manager.log`, and `logs\server.log`
inside your portable folder (or `%LOCALAPPDATA%\Tofu\logs\` for read-only
installs). Override the data/log root anytime with the `TOFU_DATA_DIR`
environment variable.
