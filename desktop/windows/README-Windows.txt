Tofu Desktop for Windows
========================

Quick Start / 快速开始
----------------------
Open the Windows installer, select Install and launch Tofu from the final
screen. You can reopen it from the Start Menu or desktop shortcut.
双击安装包，选择 Install（安装），完成后即可启动。下次可从开始菜单或桌面打开。

Tofu opens in your browser. To share this computer, choose Join server.
To exit, right-click the Tofu tray icon and choose Quit.
Tofu 会自动打开浏览器。要共享这台电脑，请选择「加入服务器」。
要退出，请右键点击系统托盘中的 Tofu 图标，选择「退出」。

Use Windows Installed apps to uninstall. This keeps your data and logs.
可在 Windows「已安装的应用」中卸载，数据和日志会保留。

Portable ZIP users only / 仅限便携版
------------------------------------
Extract the complete archive before opening Tofu.exe.
请先解压整个压缩包，再双击 Tofu.exe。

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
Each unique native binary is stored once (at `Tofu.exe` and under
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
in the Tofu directory (or `%LOCALAPPDATA%\Tofu\logs\` for read-only
installs). Override the data/log root anytime with the `TOFU_DATA_DIR`
environment variable.
