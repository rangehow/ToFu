"""Single theme source for every Tofu tkinter dialog.

Both native dialogs (first-launch component picker, remote-connect prompt)
used to be stock gray ttk with hardcoded English strings and ad-hoc colors
(``foreground='gray'`` / ``'#666'`` / ``'#b00'``) — a different universe
from the web UI's design-token system sitting one process away. This module
is the ONE place that owns:

* **Palettes** — LIGHT and DARK, derived from the web UI's own ``:root``
  tokens (static/styles.css), so the native chrome and the web UI read as
  one product. Identical key sets: a token added to one palette and not
  the other fails the palette parity test instead of KeyErroring a dialog.
* **Dark-mode detection** — TOFU_THEME override → Windows registry →
  macOS ``defaults`` → Linux ``gsettings``; every failure shape falls back
  to LIGHT (a wrong-light dialog is readable; a crashed one is not).
* **Bilingual strings** — zh/en by TOFU_LANG → OS locale → env; every key
  carries both languages (the web UI is fully bilingual; native chrome was
  the only English-only surface left).
* **ttk style application** — clam base + named ``Tofu.*`` styles, plus
  logo loading and DPI awareness (3-level fallback, moved here from the
  two private copies that had already diverged).

Rules for consumers: never hardcode a color, a font size family, or a
user-facing string in a dialog — add a token/key HERE and reference it.

Headless rule: tkinter is imported LAZILY inside functions (never at module
level) so tests can import this module on a display-less CI runner.
"""

import locale
import os
import subprocess
import sys

# ═══════════════════════════════════════════════════════════════
#  Palettes — from static/styles.css :root / [data-theme="light"]
# ═══════════════════════════════════════════════════════════════

DARK = {
    'bg': '#131316',
    'bg2': '#1a1a1f',
    'bg3': '#232329',
    'hover': '#2a2a31',
    'active': '#32323a',
    'border': '#2d2d35',
    'border_light': '#3b3b45',
    'text': '#e8e8ec',
    'text2': '#a0a0ab',
    'text3': '#6e6e78',
    'accent': '#6e56cf',
    'accent_hover': '#7f68da',
    'accent_fg': '#ffffff',
    'success': '#10b981',
    'error': '#e06060',
}

# Clean neutral grays (no warm tint) — the previous khaki ramp
# (#f4f2ed/#eceae4/…) is what made the window read dated and murky.
LIGHT = {
    'bg': '#f5f5f7',
    'bg2': '#ffffff',
    'bg3': '#f0f0f4',
    'hover': '#e6e6ec',
    'active': '#dcdce4',
    'border': '#e0e0e6',
    'border_light': '#cfcfd8',
    'text': '#1c1c21',
    'text2': '#565661',
    'text3': '#8a8a95',
    'accent': '#6366f1',
    'accent_hover': '#4f46e5',
    'accent_fg': '#ffffff',
    'success': '#15803d',
    'error': '#c0392b',
}


def detect_dark() -> bool:
    """True when the OS is in dark mode. Light fallback on ANY failure.

    Order: explicit TOFU_THEME override (wins over the OS probe, and costs
    no subprocess), then the per-platform probe. Never raises.
    """
    override = (os.environ.get('TOFU_THEME') or '').strip().lower()
    if override in ('dark', 'light'):
        return override == 'dark'
    try:
        if sys.platform.startswith('win'):
            # HKCU\...\Themes\Personalize:AppsUseLightTheme — 0 means dark.
            import winreg  # noqa: PLC0415 — Windows-only module, lazy by design
            key = winreg.OpenKey(
                winreg.HKEY_CURRENT_USER,
                r'Software\Microsoft\Windows\CurrentVersion\Themes\Personalize')
            try:
                value, _ = winreg.QueryValueEx(key, 'AppsUseLightTheme')
            finally:
                winreg.CloseKey(key)
            return value == 0
        if sys.platform == 'darwin':
            # The key EXISTS only in dark mode — exit 1 means light.
            r = subprocess.run(
                ['defaults', 'read', '-g', 'AppleInterfaceStyle'],
                capture_output=True, text=True, timeout=2)
            return r.returncode == 0 and 'dark' in (r.stdout or '').lower()
        if sys.platform.startswith('linux'):
            # GNOME 42+ color-scheme; absent gsettings/old GNOME → light.
            r = subprocess.run(
                ['gsettings', 'get', 'org.gnome.desktop.interface',
                 'color-scheme'],
                capture_output=True, text=True, timeout=2)
            return 'dark' in (r.stdout or '').lower()
    except Exception:
        return False
    return False


def current_palette() -> dict:
    """The DARK or LIGHT token dict for the current OS state."""
    return DARK if detect_dark() else LIGHT


# ═══════════════════════════════════════════════════════════════
#  Font stacks — never let tk pick the family by itself
# ═══════════════════════════════════════════════════════════════
# The old dialogs styled everything with the empty-family tuple ('', 10).
# On a Chinese-locale Windows that resolves through the system default GUI
# font to SimSun (宋体) — a SERIF face — so the entire native surface
# rendered in serifs (owner report 2026-08-04). Pick an explicit family at
# runtime: the first stack entry tk actually has, CJK-first when the UI
# language is zh, '' (= tk default) only as the last resort.
_FONT_STACKS = {
    'win': ('Segoe UI', 'Microsoft YaHei UI', 'Tahoma', 'Arial'),
    'win_zh': ('Microsoft YaHei UI', 'Segoe UI', 'Tahoma', 'Arial'),
    'darwin': ('Helvetica Neue', 'PingFang SC', 'Lucida Grande', 'Arial'),
    'darwin_zh': ('PingFang SC', 'Helvetica Neue', 'Lucida Grande', 'Arial'),
    'linux': ('Noto Sans', 'DejaVu Sans', 'Liberation Sans', 'Arial'),
    'linux_zh': ('Noto Sans CJK SC', 'WenQuanYi Micro Hei', 'Noto Sans',
                 'DejaVu Sans', 'Arial'),
}


def pick_font_family(available, platform=None, lang=None) -> str:
    """First stack family present in ``available``, else '' (tk default).

    Pure — takes the family list as an argument so headless tests drive it
    without a display. ``platform``/``lang`` default to the real probes.
    """
    platform = platform if platform is not None else sys.platform
    lang = lang or detect_lang()
    if platform.startswith('win'):
        key = 'win_zh' if lang == 'zh' else 'win'
    elif platform == 'darwin':
        key = 'darwin_zh' if lang == 'zh' else 'darwin'
    else:
        key = 'linux_zh' if lang == 'zh' else 'linux'
    avail = {str(f).lower() for f in available}
    for family in _FONT_STACKS[key]:
        if family.lower() in avail:
            return family
    return ''


def _center_geometry(screen_w, screen_h, win_w, win_h) -> str:
    """'+x+y' placing the window optically centred (slightly above middle).

    Pure math, headless-testable; clamps so a window larger than the
    screen never opens with its title bar off the top edge.
    """
    x = max(0, (int(screen_w) - int(win_w)) // 2)
    y = max(0, int((int(screen_h) - int(win_h)) * 0.38))
    return '+%d+%d' % (x, y)


def center_on_screen(root, width=None) -> None:
    """Move ``root`` to the screen centre at its requested (or given) size.

    Best-effort: a window in the wrong place is still a window, so every
    failure is swallowed.
    """
    try:
        root.update_idletasks()
        w = int(width or root.winfo_reqwidth())
        h = int(root.winfo_reqheight())
        root.geometry('%dx%d%s' % (w, h, _center_geometry(
            root.winfo_screenwidth(), root.winfo_screenheight(), w, h)))
    except Exception:
        pass


def set_window_icon(root) -> None:
    """Brand the window's title bar / taskbar entry (best-effort).

    iconphoto works everywhere tk does; iconbitmap with the bundled .ico
    additionally fixes the Windows taskbar/alt-tab icon (the tk-feather
    default was part of the「窗口最小化后找不到」confusion).
    """
    try:
        photo = load_logo_photo(root, size=64)
        if photo is not None:
            root.iconphoto(True, photo)
    except Exception:
        pass
    if not sys.platform.startswith('win'):
        return
    try:
        base = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
        if getattr(sys, 'frozen', False):
            bundle = os.path.join(os.path.dirname(sys.executable),
                                  '_internal')
            if os.path.isdir(bundle):
                base = bundle
        ico = os.path.join(base, 'static', 'icons', 'tofu.ico')
        if os.path.isfile(ico):
            root.iconbitmap(ico)
    except Exception:
        pass


def detect_lang() -> str:
    """'zh' or 'en'. TOFU_LANG wins, then the OS locale, then LANG-family
    env vars; 'en' when nothing says otherwise. Never raises.

    Windows gotcha (owner report 2026-08-04 — a zh-CN machine rendered the
    whole native surface in English): ``locale.getlocale()`` there returns
    DISPLAY names, not ISO codes — ``'Chinese (Simplified)_China'`` /
    ``'Chinese (Traditional)_Taiwan'`` — which do not start with ``'zh'``,
    so the old code hard-fell to English. Normalise (lowercase; dashes and
    spaces to underscores) and accept both the ISO prefix and the Windows
    display-name prefix.
    """
    override = (os.environ.get('TOFU_LANG') or '').strip().lower()
    if override.startswith('zh'):
        return 'zh'
    if override.startswith('en'):
        return 'en'
    try:
        loc = locale.getlocale()[0] or ''
    except Exception:
        loc = ''
    norm = loc.strip().lower().replace('-', '_').replace(' ', '_')
    if norm.startswith('zh') or norm.startswith('chinese'):
        return 'zh'
    if loc:
        return 'en'
    for var in ('LC_ALL', 'LC_MESSAGES', 'LANG'):
        v = (os.environ.get(var) or '').strip().lower()
        if v:
            return 'zh' if v.startswith('zh') else 'en'
    return 'en'


# ═══════════════════════════════════════════════════════════════
#  Strings — every user-facing native-chrome string, both languages
# ═══════════════════════════════════════════════════════════════

STRINGS = {
    'desktop.components.title': {
        'en': 'Optional Components',
        'zh': '可选组件',
    },
    'desktop.components.subtitle': {
        'en': 'These components can be downloaded now or later. '
              'Recommended components are pre-selected.',
        'zh': '以下组件可以现在下载，也可以稍后通过系统托盘安装。推荐组件已默认勾选。',
    },
    'desktop.components.install': {
        'en': 'Install Selected',
        'zh': '安装所选',
    },
    'desktop.components.skip': {
        'en': 'Skip for now',
        'zh': '暂不安装',
    },
    'desktop.components.close': {
        'en': 'Close',
        'zh': '关闭',
    },
    'desktop.components.pending': {
        'en': 'Pending',
        'zh': '等待中',
    },
    'desktop.components.installing': {
        'en': 'Installing…',
        'zh': '安装中…',
    },
    'desktop.components.installed': {
        'en': 'Installed',
        'zh': '已安装',
    },
    'desktop.components.alreadyInstalled': {
        'en': 'Already installed.',
        'zh': '已安装。',
    },
    'desktop.components.failed': {
        'en': 'Failed',
        'zh': '失败',
    },
    'desktop.components.summaryOk': {
        'en': 'All selected components are installed.',
        'zh': '所选组件已全部安装完成。',
    },
    'desktop.components.summaryFail': {
        'en': '{n} component(s) failed — details above. '
              'You can retry from the tray menu.',
        'zh': '有 {n} 个组件安装失败，详见上方信息。可稍后从系统托盘菜单重试。',
    },
    'desktop.join.title': {
        'en': 'Join a Tofu server',
        'zh': '加入 Tofu 服务器',
    },
    'desktop.join.heading': {
        'en': 'Let a Tofu server use this computer',
        'zh': '让一个 Tofu 服务器使用这台电脑',
    },
    'desktop.join.instructions': {
        'en': 'In Tofu on the server, open Local Control and choose '
              '"Add a machine", then paste the pairing link here. The link '
              'works once, for 5 minutes. This computer starts read-only; '
              'you choose what else Tofu may do.',
        'zh': '在服务器的 Tofu 里打开「本机控制」→「添加电脑」，把配对链接粘贴到这里。'
              '链接一次有效，5 分钟内使用。这台电脑默认只读，其余权限由你开启。',
    },
    'desktop.join.cancel': {
        'en': 'Cancel',
        'zh': '取消',
    },
    'desktop.join.join': {
        'en': 'Join',
        'zh': '加入',
    },
    'desktop.join.joining': {
        'en': 'Pairing with the server…',
        'zh': '正在与服务器配对…',
    },
    'desktop.comp.chromium.name': {
        'en': 'Browser Engine (Chromium)',
        'zh': '浏览器引擎（Chromium）',
    },
    'desktop.comp.chromium.desc': {
        'en': 'Enables fetching JavaScript-rendered pages and browser '
              'automation. Required for fetch_url on JS-heavy sites.',
        'zh': '支持抓取需要 JavaScript 渲染的网页与浏览器自动化，'
              '是 fetch_url 应对重 JS 站点的前提。',
    },
    # ── System-tray strings (pystray menus of BOTH launchers) ──
    # The tray was the last English-only surface: every MenuItem literal was
    # hardcoded. tests/desktop/test_desktop_tray_i18n.py AST-ratchets both launchers
    # so a literal can never come back. Placeholder tokens ({tag}/{url}/
    # {port}) are filled by the call sites via .replace().
    'desktop.tray.open': {
        'en': 'Open Tofu',
        'zh': '打开 Tofu',
    },
    'desktop.tray.downloadUpdate': {
        'en': 'Download update ({tag})',
        'zh': '下载更新（{tag}）',
    },
    'desktop.tray.enableCC': {
        'en': 'Enable Computer Control',
        'zh': '启用电脑控制',
    },
    'desktop.tray.permissions': {
        'en': 'Permissions',
        'zh': '权限',
    },
    'desktop.tray.permWrite': {
        'en': 'Allow file writes',
        'zh': '允许写入文件',
    },
    'desktop.tray.permExec': {
        'en': 'Allow run commands / open apps',
        'zh': '允许运行命令 / 打开应用',
    },
    'desktop.tray.permGui': {
        'en': 'Allow mouse / keyboard / screenshot',
        'zh': '允许鼠标 / 键盘 / 截图',
    },
    'desktop.tray.permCodexLogin': {
        'en': 'Share the local Codex login with Tofu',
        'zh': '允许 Tofu 复用本机 Codex 登录态',
    },
    'desktop.role.tierCodexLoginDesc': {
        'en': 'Use the existing Codex login for the connected Tofu server. Codex keeps control of sign-in and renewal.',
        'zh': '让已连接的 Tofu 服务器复用 Codex 登录态。登录和续期仍由 Codex 管理。',
    },
    'desktop.tray.permEgress': {
        'en': 'Allow relaying subscription API traffic',
        'zh': '允许转发订阅 API 流量',
    },
    'desktop.role.copyDiag': {
        'en': 'Copy diagnostics',
        'zh': '复制诊断信息',
    },
    'desktop.role.copyDiagDone': {
        'en': 'Copied — paste it into the Tofu chat',
        'zh': '已复制——粘贴到 Tofu 对话框即可',
    },
    'desktop.role.copyDiagReportFailed': {
        'en': 'Could not prepare diagnostics. Try again.',
        'zh': '无法生成诊断信息，请重试。',
    },
    'desktop.role.copyDiagClipboardFailed': {
        'en': 'Could not copy diagnostics. Try again.',
        'zh': '无法复制诊断信息，请重试。',
    },
    'desktop.tray.installComponents': {
        'en': 'Install Components...',
        'zh': '安装组件...',
    },
    'desktop.tray.join': {
        'en': 'Join a server…',
        'zh': '加入服务器…',
    },
    'desktop.tray.servers': {
        'en': 'Joined servers',
        'zh': '已加入的服务器',
    },
    'desktop.tray.noServers': {
        'en': '(none yet)',
        'zh': '（暂无）',
    },
    'desktop.tray.serverRow': {
        'en': '{label} — {status}',
        'zh': '{label}——{status}',
    },
    'desktop.tray.leave': {
        'en': 'Leave {label}',
        'zh': '退出 {label}',
    },
    'desktop.tray.autostart': {
        'en': 'Start at login',
        'zh': '开机自启',
    },
    'desktop.tray.quit': {
        'en': 'Quit',
        'zh': '退出',
    },
    'desktop.tray.controlPanel': {
        'en': 'Control panel…',
        'zh': '控制面板…',
    },
    'desktop.tray.linkState': {
        'en': 'Link: {status}',
        'zh': '链路：{status}',
    },
    'desktop.tray.stOk': {
        'en': 'connected',
        'zh': '已连上',
    },
    'desktop.tray.stOkBrowser': {
        'en': 'connected through the signed-in browser',
        'zh': '已通过登录中的浏览器安全连接',
    },
    'desktop.tray.stAuth': {
        'en': 'removed on the server — join again with a new pairing link',
        'zh': '已在服务器上被移除——用新的配对链接重新加入即可',
    },
    'desktop.tray.stProxy': {
        'en': 'blocked by a proxy/SSO gateway — keep the Tofu page open and '
              'choose "Connect through browser"',
        'zh': '被代理/SSO 网关拦截——保持 Tofu 网页打开并点「通过浏览器连接」',
    },
    'desktop.tray.browserRelay': {
        'en': 'Connect through browser',
        'zh': '通过浏览器连接',
    },
    'desktop.tray.stUnreachable': {
        'en': 'server unreachable — retrying and re-discovering the route '
              'by itself',
        'zh': '连不上服务器——正在自动重试并重找通路',
    },
    'desktop.tray.stHttp': {
        'en': 'server answered HTTP {code}',
        'zh': '服务器返回 HTTP {code}',
    },
    # A joined node the Home's owner has not confirmed yet (Rust tray,
    # packages/tofu-node/src/tray): the fingerprint both ends show.
    'desktop.tray.stPending': {
        'en': 'waiting for the owner to confirm it on that Tofu (fingerprint {fingerprint})',
        'zh': '等待服务器主人在该 Tofu 上确认（指纹 {fingerprint}）',
    },
    'desktop.tray.stStarting': {
        'en': 'connecting…',
        'zh': '连接中…',
    },
    'desktop.tray.stOff': {
        'en': 'computer control is off',
        'zh': '电脑控制未开启',
    },
    # ── Startup role window (desktop/role_window.py) ──
    # Both launchers show this window at startup so the machine's ROLE is
    # never implicit again; it doubles as the control panel that used to
    # be tray-only.
    'desktop.role.serverTitle': {
        'en': 'This computer runs your Tofu server',
        'zh': '这台电脑是 Tofu 服务器',
    },
    'desktop.role.serverSub': {
        'en': 'Tofu is running locally. The web app opens in your '
              'browser automatically.',
        'zh': 'Tofu 正在本机运行，网页版会自动在浏览器中打开。',
    },
    'desktop.role.serversTitle': {
        'en': 'Servers that can use this computer',
        'zh': '可以使用这台电脑的服务器',
    },
    'desktop.role.leave': {
        'en': 'Leave',
        'zh': '退出',
    },
    'desktop.role.serversHint': {
        'en': 'This computer\'s own server is always included. Join other '
              'servers with a pairing link from their Local Control panel.',
        'zh': '本机服务器始终包含在内。用其他服务器「本机控制」面板里的配对链接加入它们。',
    },
    'desktop.role.ccTitle': {
        'en': 'Computer control',
        'zh': '电脑控制',
    },
    'desktop.role.ccOn': {
        'en': 'Enabled — remote control is ON',
        'zh': '已启用——远程控制开启中',
    },
    'desktop.role.ccOff': {
        'en': 'Disabled — this computer cannot be controlled',
        'zh': '未启用——这台电脑不可被控制',
    },
    'desktop.role.enable': {
        'en': 'Enable',
        'zh': '启用',
    },
    'desktop.role.disable': {
        'en': 'Disable',
        'zh': '停用',
    },
    'desktop.role.permHint': {
        'en': 'Permission tiers apply on the next command poll.',
        'zh': '权限档位在下一次指令轮询时生效。',
    },
    'desktop.role.showAtStartup': {
        'en': 'Show this window at startup',
        'zh': '启动时显示此窗口',
    },
    'desktop.role.minimize': {
        'en': 'Minimize to tray',
        'zh': '最小化到托盘',
    },
    'desktop.role.serverCardLabel': {
        'en': 'SERVER',
        'zh': '服务器',
    },
    # One-line tier explanations — the tray never had room for these, so a
    # tier like「转发订阅 API 流量」was guesswork. The window has the room.
    'desktop.role.tierWriteDesc': {
        'en': 'Create, edit and delete files on this machine.',
        'zh': '在本机创建、修改和删除文件。',
    },
    'desktop.role.tierExecDesc': {
        'en': 'Run shell commands and open applications.',
        'zh': '运行命令、打开应用程序。',
    },
    'desktop.role.tierGuiDesc': {
        'en': 'Move the mouse, type and capture the screen.',
        'zh': '操作鼠标键盘、截取屏幕画面。',
    },
    'desktop.role.tierEgressDesc': {
        'en': 'Relay subscription API traffic through this machine.',
        'zh': '经本机转发订阅 API 流量。',
    },
    'desktop.role.autostartDesc': {
        'en': 'Launch Tofu automatically when you sign in, so joined '
              'servers can reach this computer.',
        'zh': '登录系统时自动启动 Tofu，让已加入的服务器随时能使用这台电脑。',
    },
    # Live server/link facts on the full app's panel (2026-11-10: the
    # server child had crashed while the panel still looked healthy).
    'desktop.role.serverRunning': {
        'en': 'Running',
        'zh': '运行中',
    },
    'desktop.role.serverStarting': {
        'en': 'Starting…',
        'zh': '正在启动…',
    },
    'desktop.role.serverStopped': {
        'en': 'Stopped',
        'zh': '已停止',
    },
    'desktop.role.serverStoppedDetail': {
        'en': 'The Tofu server exited (code {code}). The log shows why; '
              'restart Tofu after fixing it.',
        'zh': 'Tofu 服务器已退出（退出码 {code}）。日志里有原因，处理后重启 Tofu 即可。',
    },
    'desktop.role.openLog': {
        'en': 'Open log',
        'zh': '查看日志',
    },
    'desktop.role.ccEnableFirst': {
        'en': 'Turn on computer control first, then choose what Tofu may do.',
        'zh': '先打开右上角的开关，再选择允许 Tofu 做哪些操作。',
    },
    'desktop.role.ccFailed': {
        'en': 'Could not enable — {detail}',
        'zh': '启用失败——{detail}',
    },
    'desktop.role.linkOk': {
        'en': 'Enabled — linked to this computer\'s Tofu server',
        'zh': '已启用——已连上本机 Tofu 服务器',
    },
    'desktop.role.linkWaiting': {
        'en': 'Enabled — connecting to this computer\'s Tofu server…',
        'zh': '已启用——正在连接本机 Tofu 服务器…',
    },
    'desktop.role.linkDown': {
        'en': 'Enabled — the Tofu server is not answering; retrying',
        'zh': '已启用——Tofu 服务器暂无响应，正在重试',
    },
    'desktop.role.linkRefused': {
        'en': 'Enabled — the Tofu server refused this computer ({detail}); '
              'restart Tofu',
        'zh': '已启用——Tofu 服务器拒绝了这台电脑（{detail}），请重启 Tofu',
    },
    # ── Machine-token → phrase mapping (the 2026-08-04 i18n sweep) ──
    # lib modules (probe/pair/config/post_install workers) return MACHINE
    # TOKENS, never prose; the UI boundary maps them HERE so a Chinese
    # dialog never shows a raw English token. Unknown tokens pass through
    # verbatim (a new token is visible in dev, and the census ratchet in
    # tests/desktop/test_desktop_native_i18n.py demands a key for it).
    'desktop.reason.unreachable': {
        # No 'reach'/'连' here — the shells already say「连不上 / Cannot
        # reach」, and the composed sentence must not double the verb on
        # the most-read failure copy in the product (owner final polish).
        'en': 'no answer from the server',
        'zh': '服务器无响应',
    },
    'desktop.reason.timeout': {
        'en': 'the connection timed out',
        'zh': '连接超时',
    },
    'desktop.reason.error': {
        'en': 'a network error occurred',
        'zh': '发生网络错误',
    },
    'desktop.reason.notTofu': {
        'en': 'the address answers but is not a Tofu server',
        'zh': '该地址可达，但不是 Tofu 服务器',
    },
    'desktop.reason.badResponse': {
        'en': 'the server returned an unreadable response',
        'zh': '服务器返回了无法理解的响应',
    },
    'desktop.reason.http': {
        'en': 'the server answered HTTP {code}',
        'zh': '服务器返回 HTTP {code}',
    },
    # Join refusals (PairingInputError / JoinError .code → message).
    'desktop.join.errNotALink': {
        'en': 'That is not a pairing link. In Tofu open Local Control → '
              '"Add a machine" and copy the link it shows.',
        'zh': '这不是配对链接。请在 Tofu 打开「本机控制」→「添加电脑」，复制显示的链接。',
    },
    'desktop.join.errMissingParts': {
        'en': 'Paste the whole pairing link from Tofu.',
        'zh': '请粘贴 Tofu 给出的完整配对链接。',
    },
    'desktop.join.errBadUrl': {
        'en': 'The link\'s server address must start with http:// or https://.',
        'zh': '链接里的服务器地址必须以 http:// 或 https:// 开头。',
    },
    'desktop.join.errInvalidCode': {
        'en': 'This pairing link is expired or already used. Create a new '
              'one in Tofu (Local Control → "Add a machine").',
        'zh': '配对链接已过期或已被使用。请在 Tofu（本机控制 →「添加电脑」）重新生成。',
    },
    'desktop.join.errRateLimited': {
        'en': 'Too many failed attempts from this network. Wait a few '
              'minutes, then use a new link.',
        'zh': '此网络失败次数过多。请等几分钟，再用新链接重试。',
    },
    'desktop.join.errBrowserUnavailable': {
        'en': 'This computer cannot reach the server directly, and no '
              'signed-in Tofu page carried the pairing. Keep the Local Control '
              'page with the pairing link open in a browser on this computer '
              'and join again.',
        'zh': '这台电脑无法直连服务器，也没有已登录的 Tofu 网页代为配对。请在这台电脑的'
              '浏览器里保持显示配对链接的「本机控制」页面打开，然后重新加入。',
    },
    'desktop.join.errUnreachable': {
        'en': 'Cannot reach the server from this computer ({reason}). Check '
              'the network, VPN or ssh tunnel to it, then try again.',
        'zh': '这台电脑连不上该服务器（{reason}）。请检查网络、VPN 或到它的 ssh 隧道后重试。',
    },
    # Component-card size hints (were hardcoded English attributes).
    'desktop.comp.chromium.size': {
        'en': '~115 MB download',
        'zh': '需下载约 115 MB',
    },
    # Component worker messages (install() + progress_callback tokens).
    'desktop.compmsg.chromiumOk': {
        'en': 'Chromium browser installed successfully.',
        'zh': 'Chromium 浏览器安装成功。',
    },
    'desktop.compmsg.chromiumTimeout': {
        'en': 'Download timed out (10 min). Check your network connection.',
        'zh': '下载超时（10 分钟）——请检查网络连接。',
    },
    'desktop.compmsg.chromiumNoModule': {
        'en': 'Playwright module not found in bundle.',
        'zh': '安装包内缺少 Playwright 模块。',
    },
    'desktop.compmsg.chromiumDownloading': {
        'en': 'Downloading Chromium…',
        'zh': '正在下载 Chromium…',
    },
    # Dynamic worker details (stderr etc.) stay raw but get a localized
    # prefix — the owner rule for the sweep.
    'desktop.components.failedDetail': {
        'en': 'Installation failed',
        'zh': '安装失败',
    },
    # The tray link line's error branch (detail is the raw exception).
    'desktop.tray.stError': {
        'en': 'error — {detail}',
        'zh': '出错——{detail}',
    },
    # The no-tkinter terminal fallback's interactive lines.
    'desktop.terminal.installPrompt': {
        'en': '  Install {name} ({size})? [{default}/{other}]: ',
        'zh': '  安装 {name}（{size}）？[{default}/{other}]: ',
    },
    'desktop.terminal.alreadyInstalled': {
        'en': '  [OK] {name} — already installed',
        'zh': '  [OK] {name}——已安装',
    },
}


def t(key: str, lang: str = None) -> str:
    """Look up a string in the current (or given) language.

    Missing key → the key itself (visible in dev, never a crash); missing
    translation → English.
    """
    lang = lang or detect_lang()
    pair = STRINGS.get(key)
    if not pair:
        return key
    return pair.get(lang) or pair.get('en') or key


# ═══════════════════════════════════════════════════════════════
#  Machine-token → localized text (lib returns tokens; the UI maps)
# ═══════════════════════════════════════════════════════════════

_REASON_KEYS = {
    'unreachable': 'desktop.reason.unreachable',
    'timeout': 'desktop.reason.timeout',
    'error': 'desktop.reason.error',
    'not_tofu': 'desktop.reason.notTofu',
    'bad_response': 'desktop.reason.badResponse',
}

_JOIN_ERROR_KEYS = {
    'not_a_pairing_link': 'desktop.join.errNotALink',
    'bad_secret': 'desktop.join.errNotALink',
    'missing_parts': 'desktop.join.errMissingParts',
    'too_many_parts': 'desktop.join.errNotALink',
    'bad_url': 'desktop.join.errBadUrl',
    'invalid_code': 'desktop.join.errInvalidCode',
    'rate_limited': 'desktop.join.errRateLimited',
    'browser_unavailable': 'desktop.join.errBrowserUnavailable',
}

_COMP_MSG_KEYS = {
    'chromium_ok': 'desktop.compmsg.chromiumOk',
    'chromium_timeout': 'desktop.compmsg.chromiumTimeout',
    'chromium_no_module': 'desktop.compmsg.chromiumNoModule',
    'chromium_downloading': 'desktop.compmsg.chromiumDownloading',
}


def reason_text(token, lang=None) -> str:
    """Map a probe/pair machine token to a localized short phrase.

    ``http_404`` fills the {code} placeholder of a shared key; an unknown
    token passes through verbatim (visible in dev, never a crash — and the
    census ratchet demands a key for every token the lib can emit).
    """
    tok = str(token or '')
    if tok.startswith('http_'):
        return t('desktop.reason.http', lang).replace('{code}', tok[5:])
    key = _REASON_KEYS.get(tok)
    return t(key, lang) if key else tok


def join_error_text(err, lang=None) -> str:
    """Map a coded join refusal (``PairingInputError`` / ``JoinError``) to text.

    Transport reasons (unreachable, http_502, not_tofu…) render inside the
    unreachable sentence; an uncoded exception passes through ``str()`` so
    a refusal is never swallowed.
    """
    code = getattr(err, 'code', '')
    key = _JOIN_ERROR_KEYS.get(code)
    if key:
        return t(key, lang)
    if code:
        return t('desktop.join.errUnreachable', lang).replace(
            '{reason}', reason_text(code, lang))
    return str(err)


def component_msg(msg, lang=None) -> str:
    """Map a component-worker message to localized text.

    Tokens (``chromium_timeout`` …) map to keys; ``detail:<raw>`` keeps the
    raw tail (a stderr excerpt) behind a localized「安装失败」prefix — the
    owner rule for dynamic details; anything else passes through.
    """
    s = str(msg or '')
    if s.startswith('detail:'):
        return '%s: %s' % (t('desktop.components.failedDetail', lang),
                           s[7:].strip())
    key = _COMP_MSG_KEYS.get(s)
    return t(key, lang) if key else s


# ═══════════════════════════════════════════════════════════════
#  tk application — LAZY imports (headless CI must import this file)
# ═══════════════════════════════════════════════════════════════

# Windows DPI constants (WinUser.h / ShellScalingApi.h). These are external
# API values, not tuning knobs.
_DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = -4
_DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE = -3
_DPI_AWARENESS_CONTEXT_SYSTEM_AWARE = -2
_DPI_AWARENESS_CONTEXT_UNAWARE = -1
_PROCESS_PER_MONITOR_DPI_AWARE = 2
_LOGPIXELSX = 88


def _windows_api():
    """The Windows DLL surface used by the DPI helpers, or None.

    One seam so headless tests can drive the fallback ladder on any host.
    Never raises.
    """
    if not sys.platform.startswith('win'):
        return None
    try:
        import ctypes
        return ctypes.windll
    except Exception:
        return None


def ensure_dpi_awareness(log=lambda msg: None) -> None:
    """Mark the process per-monitor DPI-aware so HiDPI rendering is crisp.

    THE 3-level fallback (Per-Monitor v2 → Per-Monitor → System), moved here
    from launcher.py / post_install.py whose two private copies had already
    diverged (the post_install one lacked the v2 level). Must run before any
    window is created. No-op off Windows. Never raises.

    The packaged executable also declares PerMonitorV2 in its manifest
    (desktop/windows.manifest via tofu.spec): the manifest wins before Python
    starts, and this call is the source-run / older-build fallback. Every
    level's return value is checked — the old unconditional ``return`` after
    ``SetProcessDpiAwareness`` skipped ``SetProcessDPIAware`` even when that
    call failed, leaving the process DPI-unaware and Windows bitmap-stretching
    every window at 125%/150%/200%.
    """
    if not sys.platform.startswith('win'):
        return
    api = _windows_api()
    if api is None:
        log('DPI awareness unavailable: no Windows API')
        return
    try:
        import ctypes
        context = ctypes.c_void_p(
            _DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
        if api.user32.SetProcessDpiAwarenessContext(context):
            return
    except Exception:
        pass
    try:
        # PROCESS_PER_MONITOR_DPI_AWARE = 2 (Win 8.1+). S_OK is 0; a
        # failure (commonly E_ACCESSDENIED when awareness is already set)
        # must fall through to the last resort, not silently return.
        if api.shcore.SetProcessDpiAwareness(_PROCESS_PER_MONITOR_DPI_AWARE) == 0:
            return
    except Exception:
        pass
    try:
        api.user32.SetProcessDPIAware()
    except Exception as e:
        log('Could not set DPI awareness: %s' % e)


def process_dpi_awareness() -> str:
    """Effective DPI awareness of this process, for the ``dpi:`` log record.

    The owner cannot attach a debugger to a Windows desktop: one line in
    desktop.log must prove whether the manifest took effect. ``per-monitor-v2``
    is the crisp path; ``unaware`` means Windows is stretching the window.
    Never raises.
    """
    api = _windows_api()
    if api is None:
        return 'n/a'
    try:
        import ctypes
        user32 = api.user32
        try:
            user32.GetThreadDpiAwarenessContext.restype = ctypes.c_void_p
            context = user32.GetThreadDpiAwarenessContext()
            if context:
                try:
                    user32.AreDpiAwarenessContextsEqual.argtypes = [
                        ctypes.c_void_p, ctypes.c_void_p]
                    user32.AreDpiAwarenessContextsEqual.restype = ctypes.c_bool
                    for value, name in (
                            (_DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                             'per-monitor-v2'),
                            (_DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE,
                             'per-monitor'),
                            (_DPI_AWARENESS_CONTEXT_SYSTEM_AWARE, 'system'),
                            (_DPI_AWARENESS_CONTEXT_UNAWARE, 'unaware')):
                        if user32.AreDpiAwarenessContextsEqual(
                                context, ctypes.c_void_p(value)):
                            return name
                except Exception:
                    pass
                raw = (context if isinstance(context, int)
                       else ctypes.cast(context, ctypes.c_void_p).value)
                if raw is not None:
                    bits = ctypes.sizeof(ctypes.c_void_p) * 8
                    if raw >= 1 << (bits - 1):
                        raw -= 1 << bits
                    named = {
                        _DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2:
                            'per-monitor-v2',
                        _DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE:
                            'per-monitor',
                        _DPI_AWARENESS_CONTEXT_SYSTEM_AWARE: 'system',
                        _DPI_AWARENESS_CONTEXT_UNAWARE: 'unaware',
                    }
                    if raw in named:
                        return named[raw]
        except Exception:
            pass
        try:
            level = ctypes.c_int()
            if api.shcore.GetProcessDpiAwareness(
                    None, ctypes.byref(level)) == 0:
                return {0: 'unaware', 1: 'system',
                        2: 'per-monitor'}.get(level.value, 'unknown')
        except Exception:
            pass
        try:
            return 'system' if user32.GetProcessDPIAware() else 'unaware'
        except Exception:
            pass
    except Exception:
        pass
    return 'unknown'


def _win_dpi_for_window(root) -> int:
    """Actual DPI of the monitor hosting ``root`` (0 when unknown)."""
    api = _windows_api()
    if api is None:
        return 0
    try:
        import ctypes
        user32 = api.user32
        hwnd = 0
        try:
            hwnd = int(root.winfo_id())
        except Exception:
            pass
        if hwnd:
            try:
                user32.GetDpiForWindow.argtypes = [ctypes.c_void_p]
                user32.GetDpiForWindow.restype = ctypes.c_uint
                dpi = int(user32.GetDpiForWindow(ctypes.c_void_p(hwnd)))
                if dpi > 0:
                    return dpi
            except Exception:
                pass
        try:
            user32.GetDpiForSystem.restype = ctypes.c_uint
            dpi = int(user32.GetDpiForSystem())
            if dpi > 0:
                return dpi
        except Exception:
            pass
        try:
            user32.GetDC.restype = ctypes.c_void_p
            hdc = user32.GetDC(None)
            if hdc:
                try:
                    api.gdi32.GetDeviceCaps.restype = ctypes.c_int
                    dpi = int(api.gdi32.GetDeviceCaps(
                        ctypes.c_void_p(hdc), _LOGPIXELSX))
                finally:
                    user32.ReleaseDC(None, ctypes.c_void_p(hdc))
                if dpi > 0:
                    return dpi
        except Exception:
            pass
    except Exception:
        pass
    return 0


def apply_dpi_scale(root, log=lambda msg: None) -> float:
    """Make tk's point→pixel scale follow the window's real monitor DPI.

    Windows only; off Windows this returns the existing scale without
    touching a single widget setting, so other platforms render exactly as
    before. Tk 8.6 freezes ``tk scaling`` when its interpreter starts, from
    the system DPI rather than the monitor the window opens on. After a
    PerMonitorV2 manifest, Windows no longer bitmap-stretches the window, so
    a stale scale would render the whole surface at the wrong device scale.
    Re-anchor it from ``GetDpiForWindow`` BEFORE widgets are built; fonts and
    every ``px()``/image size then use the monitor's real scale.

    Tk 8.6 has no WM_DPICHANGED handler, so a live window dragged between
    monitors with different scaling keeps this launch scale (crisp, but
    sized for the old monitor); reopening the window adopts the new one.
    """
    if not sys.platform.startswith('win'):
        return ui_scale(root)
    before = 0
    try:
        before = round(float(root.winfo_fpixels('1i')))
    except Exception:
        pass
    dpi = _win_dpi_for_window(root)
    if dpi > 0:
        try:
            root.tk.call('tk', 'scaling', dpi / 72.0)
        except Exception as e:
            log('Could not set tk scaling from %d dpi: %s' % (dpi, e))
    try:
        log('dpi: awareness=%s monitor_dpi=%d tk_dpi_before=%d tk_dpi=%d '
            'scale=%.2f' % (
                process_dpi_awareness(), dpi, before,
                round(float(root.winfo_fpixels('1i'))), ui_scale(root)))
    except Exception as e:
        log('dpi: could not read window scale: %s' % e)
    return ui_scale(root)


def apply_theme(root, palette=None) -> dict:
    """Theme a tk root: background + clam-based ``Tofu.*`` ttk styles.

    Returns the palette in use so the dialog can color non-ttk widgets
    (tk Frames used as cards, the window itself).
    """
    import tkinter as tk  # noqa: PLC0415 — lazy, headless rule
    from tkinter import ttk

    p = palette or current_palette()
    root.configure(bg=p['bg'])

    style = ttk.Style(root)
    try:
        style.theme_use('clam')
    except tk.TclError:
        pass  # clam is shipped with every std tk; belt-and-braces only

    # The font family is RESOLVED, never '' (see _FONT_STACKS): on a
    # Chinese-locale Windows '' fell through to SimSun and the whole
    # surface rendered in serifs. '' only when no stack family exists.
    try:
        from tkinter import font as tkfont  # noqa: PLC0415 — lazy
        _family = pick_font_family(set(tkfont.families(root)))
    except Exception:
        _family = ''

    def _f(size, weight='normal'):
        return (_family, size, weight) if _family else ('', size, weight)

    base_font = _f(10)
    style.configure('Tofu.TFrame', background=p['bg'])
    style.configure('Card.TFrame', background=p['bg2'])
    style.configure('Tofu.TLabel', background=p['bg'], foreground=p['text'],
                    font=base_font)
    style.configure('Tofu.Title.TLabel', background=p['bg'],
                    foreground=p['text'], font=_f(16, 'bold'))
    style.configure('Tofu.Sub.TLabel', background=p['bg'],
                    foreground=p['text2'], font=_f(10))
    style.configure('Tofu.Err.TLabel', background=p['bg'],
                    foreground=p['error'], font=_f(9))
    style.configure('Card.TLabel', background=p['bg2'], foreground=p['text'],
                    font=base_font)
    style.configure('CardName.TLabel', background=p['bg2'],
                    foreground=p['text'], font=_f(11, 'bold'))
    style.configure('CardSub.TLabel', background=p['bg2'],
                    foreground=p['text2'], font=_f(9))
    style.configure('TileSub.TLabel', background=p['bg3'],
                    foreground=p['text2'], font=_f(9))
    # Section eyebrow inside a card (the「SERVER / 服务器」label row).
    style.configure('CardHead.TLabel', background=p['bg2'],
                    foreground=p['text3'], font=_f(8, 'bold'))
    style.configure('Status.Ok.TLabel', background=p['bg2'],
                    foreground=p['success'], font=_f(9))
    style.configure('Status.Err.TLabel', background=p['bg2'],
                    foreground=p['error'], font=_f(9))
    style.configure('Tofu.TCheckbutton', background=p['bg2'],
                    foreground=p['text'], font=base_font)
    style.map('Tofu.TCheckbutton',
              background=[('active', p['bg2'])],
              foreground=[('disabled', p['text3'])])
    # A checkbutton row with breathing room (tier rows in the role window).
    style.configure('Tier.TCheckbutton', background=p['bg2'],
                    foreground=p['text'], font=base_font, padding=(2, 2))
    style.map('Tier.TCheckbutton',
              background=[('active', p['bg2'])],
              foreground=[('disabled', p['text3'])])
    style.configure('Tile.TCheckbutton', background=p['bg3'],
                    foreground=p['text'], font=base_font, padding=(2, 2))
    style.map('Tile.TCheckbutton',
              background=[('active', p['bg3'])],
              foreground=[('disabled', p['text3'])])
    # A checkbutton sitting directly on the window background (the bottom
    # bar) — the card-flavoured one would paint a bg2 patch behind itself.
    style.configure('Bg.TCheckbutton', background=p['bg'],
                    foreground=p['text'], font=base_font)
    style.map('Bg.TCheckbutton',
              background=[('active', p['bg'])],
              foreground=[('disabled', p['text3'])])
    # bordercolor + lightcolor/darkcolor: clam's default element borders
    # stay dark-gray unless ALL three are mapped, which is what made
    # buttons/entries look Win95 against a light card.
    style.configure('Tofu.TButton', padding=(14, 7), background=p['bg3'],
                    foreground=p['text'], borderwidth=1,
                    bordercolor=p['border_light'], lightcolor=p['bg3'],
                    darkcolor=p['bg3'], focuscolor=p['accent'],
                    font=base_font)
    style.map('Tofu.TButton',
              background=[('active', p['hover']), ('disabled', p['bg3'])],
              foreground=[('disabled', p['text3'])],
              bordercolor=[('focus', p['accent'])])
    style.configure('Tofu.Accent.TButton', padding=(14, 7),
                    background=p['accent'], foreground=p['accent_fg'],
                    borderwidth=1, bordercolor=p['accent'],
                    lightcolor=p['accent'], darkcolor=p['accent'],
                    focuscolor=p['accent_hover'], font=_f(10, 'bold'))
    style.map('Tofu.Accent.TButton',
              background=[('active', p['accent_hover']),
                          ('disabled', p['bg3'])],
              foreground=[('disabled', p['text3'])],
              bordercolor=[('active', p['accent_hover']),
                           ('disabled', p['bg3'])])
    style.configure('Tofu.Horizontal.TProgressbar', background=p['accent'],
                    troughcolor=p['bg3'], bordercolor=p['border'],
                    lightcolor=p['accent'], darkcolor=p['accent'])
    style.configure('Tofu.TEntry', fieldbackground=p['bg3'],
                    foreground=p['text'], insertcolor=p['text'],
                    bordercolor=p['border_light'], lightcolor=p['bg3'],
                    darkcolor=p['bg3'], padding=5)
    style.map('Tofu.TEntry',
              bordercolor=[('focus', p['accent'])])
    # Role-window redesign (2026-11-10): tile titles, a compact secondary
    # button, and the panel's section title.
    style.configure('CardTitle.TLabel', background=p['bg2'],
                    foreground=p['text'], font=_f(12, 'bold'))
    style.configure('CardUrl.TLabel', background=p['bg2'],
                    foreground=p['text2'], font=_f(10))
    style.configure('Status.Muted.TLabel', background=p['bg2'],
                    foreground=p['text2'], font=_f(9))
    style.configure('TileName.TLabel', background=p['bg3'],
                    foreground=p['text'], font=_f(10, 'bold'))
    style.configure('TileName.Off.TLabel', background=p['bg3'],
                    foreground=p['text3'], font=_f(10, 'bold'))
    style.configure('TileSub.Off.TLabel', background=p['bg3'],
                    foreground=p['text3'], font=_f(9))
    style.configure('Bg.TLabel', background=p['bg'], foreground=p['text2'],
                    font=_f(9))
    style.configure('Tofu.Small.TButton', padding=(10, 4),
                    background=p['bg2'], foreground=p['text'],
                    borderwidth=1, bordercolor=p['border_light'],
                    lightcolor=p['bg2'], darkcolor=p['bg2'],
                    focuscolor=p['accent'], font=_f(9))
    style.map('Tofu.Small.TButton',
              background=[('active', p['hover'])],
              bordercolor=[('focus', p['accent'])])
    return p


def ui_scale(root) -> float:
    """Pixels per 96-dpi pixel, so drawn images match the DPI-aware fonts."""
    try:
        return max(1.0, float(root.winfo_fpixels('1i')) / 96.0)
    except Exception:
        return 1.0


def _smooth_image(root, width, height, draw):
    """An antialiased PhotoImage: ``draw(ImageDraw, factor)`` paints at 4x,
    then it is downsampled. None when PIL is unavailable."""
    try:
        from PIL import Image, ImageDraw, ImageTk  # noqa: PLC0415 — lazy
    except Exception:
        return None
    factor = 4
    big = Image.new('RGBA', (width * factor, height * factor), (0, 0, 0, 0))
    draw(ImageDraw.Draw(big), factor)
    small = big.resize((width, height), Image.LANCZOS)
    photo = ImageTk.PhotoImage(small, master=root)
    photos = getattr(root, '_tofu_logo_photos', None)
    if photos is None:
        photos = root._tofu_logo_photos = []
    photos.append(photo)
    return photo


def dot_image(root, color):
    """A small round status dot (cached per color on the root)."""
    cache = getattr(root, '_tofu_dot_images', None)
    if cache is None:
        cache = root._tofu_dot_images = {}
    if color not in cache:
        size = round(10 * ui_scale(root))
        cache[color] = _smooth_image(
            root, size, size,
            lambda d, f: d.ellipse((f, f, size * f - f, size * f - f),
                                   fill=color))
    return cache[color]


def _switch_images(root, palette):
    """{(on, enabled): PhotoImage} for the toggle switch, or None."""
    cache = getattr(root, '_tofu_switch_images', None)
    if cache is not None:
        return cache or None
    scale = ui_scale(root)
    width, height = round(40 * scale), round(22 * scale)
    images = {}
    for on in (True, False):
        for enabled in (True, False):
            if on:
                track = palette['accent'] if enabled else palette['border_light']
            else:
                track = palette['border_light'] if enabled else palette['border']
            knob = '#ffffff' if enabled else palette['bg3']

            def draw(d, f, on=on, track=track, knob=knob):
                w, h = width * f, height * f
                d.rounded_rectangle((0, 0, w - 1, h - 1), radius=h // 2,
                                    fill=track)
                pad = round(2.5 * scale * f)
                left = w - h + pad if on else pad
                d.ellipse((left, pad, left + h - 2 * pad, h - pad),
                          fill=knob)

            images[(on, enabled)] = _smooth_image(root, width, height, draw)
    if any(image is None for image in images.values()):
        images = {}
    root._tofu_switch_images = images
    return images or None


class Switch:
    """A two-state toggle switch drawn with antialiased images.

    Falls back to a ttk Checkbutton when PIL is unavailable. ``command`` runs
    on click while enabled; the owner calls :meth:`set` with fresh facts.
    """

    def __init__(self, parent, root, palette, bg, command):
        import tkinter as tk  # noqa: PLC0415 — lazy, headless rule
        from tkinter import ttk  # noqa: PLC0415
        self._images = _switch_images(root, palette)
        self._command = command
        self._on = False
        self._enabled = True
        if self._images:
            self.widget = tk.Label(parent, bg=bg, bd=0, highlightthickness=0,
                                   image=self._images[(False, True)])
            self.widget.bind('<Button-1>', lambda _e: self.invoke())
            self._var = None
        else:
            self._var = tk.BooleanVar(value=False)
            self.widget = ttk.Checkbutton(parent, variable=self._var,
                                          style='Bg.TCheckbutton',
                                          command=self.invoke)

    def invoke(self):
        if self._var is not None:
            self._var.set(self._on)
        if self._enabled:
            self._command()

    def set(self, on, enabled=True):
        self._on, self._enabled = bool(on), bool(enabled)
        if self._var is not None:
            self._var.set(self._on)
            self.widget.state(['!disabled'] if self._enabled else ['disabled'])
            return
        self.widget.configure(image=self._images[(self._on, self._enabled)],
                              cursor='hand2' if self._enabled else '')


def load_logo_photo(root, size=56):
    """Load the brand logo as a tk PhotoImage resized to ``size`` px.

    ``size`` is a LOGICAL size. On Windows it is multiplied by the monitor
    scale, so a 1.5x/2x surface gets a 1.5x/2x bitmap instead of a 1x asset
    sitting inside device-scaled text. Other platforms keep their existing
    size exactly (their Tk image behavior is not part of this fix).

    Returns None (never raises) when PIL or the asset is unavailable — a
    dialog without a logo is still a dialog. The image is anchored on the
    root so the garbage collector cannot reclaim it mid-display (the classic
    tk blank-image bug).
    """
    try:
        from PIL import Image, ImageTk  # noqa: PLC0415 — lazy
        base = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
        if getattr(sys, 'frozen', False):
            bundle = os.path.join(os.path.dirname(sys.executable), '_internal')
            if os.path.isdir(bundle):
                base = bundle
        path = os.path.join(base, 'static', 'icons', 'logo.png')
        if not os.path.isfile(path):
            return None
        if sys.platform.startswith('win'):
            size = max(1, round(size * ui_scale(root)))
        img = Image.open(path).convert('RGBA').resize((size, size),
                                                      Image.LANCZOS)
        photo = ImageTk.PhotoImage(img, master=root)
        # Anchor EVERY photo on the root — a single-slot anchor meant the
        # 64px iconphoto was GC'd the moment the 40px header logo loaded
        # (the classic tk blank-image bug, one window over).
        photos = getattr(root, '_tofu_logo_photos', None)
        if photos is None:
            photos = root._tofu_logo_photos = []
        photos.append(photo)
        return photo
    except Exception:
        return None


def card_label_style(palette, style):
    """The ttk style a label uses when placed directly on a tk card.

    card_frame() is a tk.Frame (ttk frames cannot take a real border), so
    children are laid out with grid's ``padx``/``pady`` — which, unlike
    ttk padding, leaves the FRAME's own bg2 strips visible between rows.
    Any ttk label spanning the full card width must therefore paint bg2
    itself, or it leaves a halo of the window background behind its text.
    """
    return 'CardSub.TLabel' if palette['bg2'] == palette['bg'] else style

def card_frame(parent, palette):
    """A bordered 'card' container matching the web UI's component cards.

    tk.Frame (not ttk) because only tk frames take a real border color via
    highlightthickness/highlightbackground — ttk frames ignore both.
    """
    import tkinter as tk  # noqa: PLC0415 — lazy
    return tk.Frame(parent, bg=palette['bg2'],
                    highlightthickness=1,
                    highlightbackground=palette['border'],
                    highlightcolor=palette['border'])
