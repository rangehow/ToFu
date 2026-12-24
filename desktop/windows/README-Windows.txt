Tofu Desktop for Windows
========================

Quick Start / 快速开始
----------------------
Open the Windows installer, select Install and launch Tofu from the final
screen. You can reopen it from the Start Menu or desktop shortcut.
双击安装包，选择安装，完成后即可启动。下次可从开始菜单或桌面图标打开。

Tofu opens in a clean standalone desktop app window (with its own taskbar icon
and DPI-aware window proportions). From the system tray you can also choose
"Open in Browser" anytime, toggle Computer Control, join a remote server, or Quit.
Tofu 默认以独立桌面应用窗口打开（拥有独立任务栏图标、自适应屏幕缩放的居中窗口比例与
原生窗口外框）。右键点击系统托盘中的 Tofu 图标，可随时切换「在默认浏览器中打开」、
开关电脑控制、接入远程服务器或退出。

Upgrading while Tofu is running / 运行中覆盖升级
-----------------------------------------------
The installer automatically detects running Tofu services (`Tofu.exe`,
`tofu-manager.exe`, `tofu-server.exe`, `tofu-engine.exe`, `tofu-db.exe`,
`tofu-node.exe`), offers one-click force-close after a graceful storage flush,
and preserves all conversations, settings, and local data.
覆盖升级或卸载时，安装程序会自动检测正在运行的 Tofu 服务，先优雅落盘再强制关闭残留进程，
您的对话记录、配置与本地数据都会完整保留。

How Standalone App, Browser Extension & Computer Control Work Together
独立 App、浏览器扩展与电脑控制的关系
----------------------------------------------------------------------
- Standalone App vs Browser Tab: Both connect to the exact same local Tofu
  engine (`tofu-server` + `tofu-db`). Switch anytime from the system tray.
  独立窗口与浏览器网页共享同一个本地引擎，可在系统托盘随时切换。
- Browser Extension (Tofu Browser Bridge): Ordinary public web browsing works
  built-in via headless Chromium. Install the browser extension in your everyday
  Chrome/Edge ONLY when you want Tofu (in standalone app OR web mode) to read
  your already-logged-in tabs, cookies, and Site Packs.
  浏览器扩展：普通公开网页已由内置无头浏览器支持；只有当你需要 AI 读取或操作你日常
  Chrome/Edge 中已登录的账号、已打开的标签页与 Site Packs 时才需要安装扩展，独立 App
  同样可以直接调用你的日常浏览器扩展。
- Computer Control (`tofu-node`): Web pages cannot control desktop apps or
  system mouse/keyboard. Even if you open Tofu in a browser tab (local or
  remote server), this installed desktop app provides Computer Control, local
  files, and terminal tools via the tray node.
  电脑控制：网页受浏览器沙箱限制无法操控桌面。无论你在独立 App 还是在浏览器网页中
  使用本地或远程 Tofu，都由本机安装的桌面节点提供截屏、键鼠、本地文件与终端能力。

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
  .\Tofu.exe desktop --stop
  .\bin\tofu.exe doctor
  .\bin\tofu.exe ctl status

Troubleshooting / 排障日志
--------------------------
Check `logs\desktop.log`, `logs\server-manager.log`, and `logs\server.log`
in the Tofu directory (or `%LOCALAPPDATA%\Tofu\logs\` for read-only
installs). Override the data/log root anytime with the `TOFU_DATA_DIR`
environment variable.
