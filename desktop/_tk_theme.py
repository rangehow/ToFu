"""Single theme source for every Tofu tkinter dialog.

Pure domain tables, palettes, ttk style specs, font-stack resolution, i18n
lookup, dark-mode probe parsing, optical geometry, and DPI classification live
in Rust (``packages/tofu-ops-tools/src/desktop/theme.rs``). Tkinter stays
imported lazily inside functions so headless CI can import this module without
a display.
"""

import locale
import os
import subprocess
import sys

from tofu_db import _ops_rust_bridge as _ops_bridge

_DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = -4
_DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE = -3
_DPI_AWARENESS_CONTEXT_SYSTEM_AWARE = -2
_DPI_AWARENESS_CONTEXT_UNAWARE = -1
_PROCESS_PER_MONITOR_DPI_AWARE = 2
_LOGPIXELSX = 88


def _load_palettes() -> None:
    palettes = _ops_bridge.call('desktop.theme_palettes', {})
    globals()['DARK'] = palettes['dark']
    globals()['LIGHT'] = palettes['light']


def _load_i18n_tables() -> None:
    tables = _ops_bridge.call('desktop.i18n_tables', {})
    globals()['_FONT_STACKS'] = {k: tuple(v) for k, v in tables['font_stacks'].items()}
    globals()['_REASON_KEYS'] = tables['reason_keys']
    globals()['_JOIN_ERROR_KEYS'] = tables['join_error_keys']
    globals()['_COMP_MSG_KEYS'] = tables['comp_msg_keys']


def __getattr__(name: str):
    if name in ('DARK', 'LIGHT'):
        _load_palettes()
        return globals()[name]
    if name == 'STRINGS':
        value = _load_strings()
        globals()['STRINGS'] = value
        return value
    if name in ('_FONT_STACKS', '_REASON_KEYS', '_JOIN_ERROR_KEYS', '_COMP_MSG_KEYS'):
        _load_i18n_tables()
        return globals()[name]
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def detect_dark() -> bool:
    """True when the OS is in dark mode. Light fallback on ANY failure."""
    override = (os.environ.get('TOFU_THEME') or '').strip().lower()
    decision = _ops_bridge.call(
        'desktop.parse_dark_mode_probe', {'override': override, 'stage': 'override'}
    )
    if decision['decided']:
        return bool(decision['dark'])
    try:
        if sys.platform.startswith('win'):
            import winreg  # noqa: PLC0415 — Windows-only module, lazy by design
            key = winreg.OpenKey(
                winreg.HKEY_CURRENT_USER,
                r'Software\Microsoft\Windows\CurrentVersion\Themes\Personalize',
            )
            try:
                value, _ = winreg.QueryValueEx(key, 'AppsUseLightTheme')
            finally:
                winreg.CloseKey(key)
            probe = {'platform': sys.platform, 'win_reg_value': value}
        elif sys.platform == 'darwin':
            r = subprocess.run(
                ['defaults', 'read', '-g', 'AppleInterfaceStyle'],
                capture_output=True, text=True, timeout=2,
            )
            probe = {'platform': sys.platform, 'returncode': r.returncode, 'stdout': r.stdout or ''}
        elif sys.platform.startswith('linux'):
            r = subprocess.run(
                ['gsettings', 'get', 'org.gnome.desktop.interface', 'color-scheme'],
                capture_output=True, text=True, timeout=2,
            )
            probe = {'platform': sys.platform, 'returncode': r.returncode, 'stdout': r.stdout or ''}
        else:
            probe = {'platform': sys.platform}
        return bool(_ops_bridge.call('desktop.parse_dark_mode_probe', probe)['dark'])
    except Exception:
        return False


def current_palette() -> dict:
    """The DARK or LIGHT token dict for the current OS state."""
    if 'DARK' not in globals():
        _load_palettes()
    return globals()['DARK'] if detect_dark() else globals()['LIGHT']


def pick_font_family(available, platform=None, lang=None) -> str:
    """First stack family present in ``available``, else '' (tk default)."""
    res = _ops_bridge.call('desktop.pick_font_family', {
        'available': [str(f) for f in available],
        'platform': sys.platform if platform is None else platform,
        'lang': lang or detect_lang(),
    })
    return str(res['family'])


def _center_geometry(screen_w, screen_h, win_w, win_h) -> str:
    """'+x+y' placing the window optically centred (slightly above middle)."""
    res = _ops_bridge.call('desktop.center_geometry', {
        'screen_w': int(screen_w),
        'screen_h': int(screen_h),
        'win_w': int(win_w),
        'win_h': int(win_h),
    })
    return str(res['geometry'])


def center_on_screen(root, width=None) -> None:
    """Move ``root`` to the screen centre at its requested (or given) size."""
    try:
        root.update_idletasks()
        w = int(width or root.winfo_reqwidth())
        h = int(root.winfo_reqheight())
        root.geometry('%dx%d%s' % (w, h, _center_geometry(
            root.winfo_screenwidth(), root.winfo_screenheight(), w, h)))
    except Exception:
        pass


def set_window_icon(root) -> None:
    """Brand the window's title bar / taskbar entry (best-effort)."""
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
            bundle = os.path.join(os.path.dirname(sys.executable), '_internal')
            if os.path.isdir(bundle):
                base = bundle
        ico = os.path.join(base, 'static', 'icons', 'tofu.ico')
        if os.path.isfile(ico):
            root.iconbitmap(ico)
    except Exception:
        pass


def detect_lang() -> str:
    """'zh' or 'en'. TOFU_LANG wins, then OS locale, then LANG-family env vars."""
    override = (os.environ.get('TOFU_LANG') or '').strip().lower()
    try:
        loc = locale.getlocale()[0] or ''
    except Exception:
        loc = ''
    env_langs = []
    for var in ('LC_ALL', 'LC_MESSAGES', 'LANG'):
        env_langs.append((os.environ.get(var) or '').strip().lower())
    res = _ops_bridge.call('desktop.detect_lang', {
        'tofu_lang': override,
        'locale_name': loc,
        'env_langs': env_langs,
    })
    return str(res['lang'])


def _strings_contract_path() -> str:
    """Locate contracts/desktop_ui_strings_v1.json in source and frozen builds."""
    candidates = []
    if getattr(sys, 'frozen', False):
        meipass = getattr(sys, '_MEIPASS', None)
        if meipass:
            candidates.append(os.path.join(meipass, 'contracts', 'desktop_ui_strings_v1.json'))
        exe_dir = os.path.dirname(os.path.abspath(sys.executable))
        candidates.append(os.path.join(exe_dir, '_internal', 'contracts', 'desktop_ui_strings_v1.json'))
        candidates.append(os.path.join(exe_dir, 'contracts', 'desktop_ui_strings_v1.json'))
    repo_root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    candidates.append(os.path.join(repo_root, 'contracts', 'desktop_ui_strings_v1.json'))
    for path in candidates:
        if os.path.isfile(path):
            return path
    return candidates[-1]


def _load_strings() -> dict:
    """Load bilingual native-chrome strings from contracts/desktop_ui_strings_v1.json."""
    return dict(_ops_bridge.call('desktop.load_strings', {'path': _strings_contract_path()})['strings'])


def t(key: str, lang: str = None) -> str:
    """Look up a string in the current (or given) language."""
    res = _ops_bridge.call('desktop.translate_key', {
        'key': key,
        'lang': lang or detect_lang(),
        'strings_path': _strings_contract_path(),
    })
    return str(res['text'])


def reason_text(token, lang=None) -> str:
    """Map a probe/pair machine token to a localized short phrase."""
    res = _ops_bridge.call('desktop.reason_text', {
        'token': str(token or ''),
        'lang': lang or detect_lang(),
        'strings_path': _strings_contract_path(),
    })
    return str(res['text'])


def join_error_text(err, lang=None) -> str:
    """Map a coded join refusal (``PairingInputError`` / ``JoinError``) to text."""
    res = _ops_bridge.call('desktop.join_error_text', {
        'code': str(getattr(err, 'code', '') or ''),
        'fallback_text': str(err),
        'lang': lang or detect_lang(),
        'strings_path': _strings_contract_path(),
    })
    return str(res['text'])


def component_msg(msg, lang=None) -> str:
    """Map a component-worker message to localized text."""
    res = _ops_bridge.call('desktop.component_msg', {
        'msg': str(msg or ''),
        'lang': lang or detect_lang(),
        'strings_path': _strings_contract_path(),
    })
    return str(res['text'])


def _windows_api():
    """The Windows DLL surface used by the DPI helpers, or None."""
    if not sys.platform.startswith('win'):
        return None
    try:
        import ctypes
        return ctypes.windll
    except Exception:
        return None


def ensure_dpi_awareness(log=lambda msg: None) -> None:
    """Mark the process per-monitor DPI-aware (PMv2 -> Per-Monitor -> System)."""
    if not sys.platform.startswith('win'):
        return
    api = _windows_api()
    if api is None:
        log('DPI awareness unavailable: no Windows API')
        return
    try:
        import ctypes
        context = ctypes.c_void_p(_DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
        if api.user32.SetProcessDpiAwarenessContext(context):
            return
    except Exception:
        pass
    try:
        if api.shcore.SetProcessDpiAwareness(_PROCESS_PER_MONITOR_DPI_AWARE) == 0:
            return
    except Exception:
        pass
    try:
        api.user32.SetProcessDPIAware()
    except Exception as e:
        log('Could not set DPI awareness: %s' % e)


def process_dpi_awareness() -> str:
    """Effective DPI awareness of this process, for the ``dpi:`` log record."""
    api = _windows_api()
    if api is None:
        return str(_ops_bridge.call('desktop.classify_dpi_awareness', {'has_windows_api': False})['awareness'])
    probe: dict = {'has_windows_api': True}
    try:
        import ctypes
        user32 = api.user32
        try:
            user32.GetThreadDpiAwarenessContext.restype = ctypes.c_void_p
            context = user32.GetThreadDpiAwarenessContext()
            if context:
                try:
                    user32.AreDpiAwarenessContextsEqual.argtypes = [ctypes.c_void_p, ctypes.c_void_p]
                    user32.AreDpiAwarenessContextsEqual.restype = ctypes.c_bool
                    for value, name in (
                        (_DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, 'per-monitor-v2'),
                        (_DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE, 'per-monitor'),
                        (_DPI_AWARENESS_CONTEXT_SYSTEM_AWARE, 'system'),
                        (_DPI_AWARENESS_CONTEXT_UNAWARE, 'unaware'),
                    ):
                        if user32.AreDpiAwarenessContextsEqual(context, ctypes.c_void_p(value)):
                            probe['equal_match'] = name
                            break
                except Exception:
                    pass
                if 'equal_match' not in probe:
                    raw = (context if isinstance(context, int)
                           else ctypes.cast(context, ctypes.c_void_p).value)
                    if raw is not None:
                        probe['raw_context'] = int(raw)
                        probe['pointer_bits'] = ctypes.sizeof(ctypes.c_void_p) * 8
        except Exception:
            pass
        if 'equal_match' not in probe and 'raw_context' not in probe:
            try:
                level = ctypes.c_int()
                if api.shcore.GetProcessDpiAwareness(None, ctypes.byref(level)) == 0:
                    probe['process_level'] = int(level.value)
            except Exception:
                pass
        if not any(k in probe for k in ('equal_match', 'raw_context', 'process_level')):
            try:
                probe['legacy_aware'] = bool(user32.GetProcessDPIAware())
            except Exception:
                pass
    except Exception:
        pass
    return str(_ops_bridge.call('desktop.classify_dpi_awareness', probe)['awareness'])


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
                    dpi = int(api.gdi32.GetDeviceCaps(ctypes.c_void_p(hdc), _LOGPIXELSX))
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
    """Make tk's point->pixel scale follow the window's real monitor DPI."""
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
        line = _ops_bridge.call('desktop.format_dpi_log', {
            'awareness': process_dpi_awareness(),
            'monitor_dpi': dpi,
            'tk_dpi_before': before,
            'tk_dpi': round(float(root.winfo_fpixels('1i'))),
            'scale': ui_scale(root),
        })['line']
        log(line)
    except Exception as e:
        log('dpi: could not read window scale: %s' % e)
    return ui_scale(root)


def apply_theme(root, palette=None) -> dict:
    """Theme a tk root: background + clam-based ``Tofu.*`` ttk styles."""
    import tkinter as tk  # noqa: PLC0415 — lazy, headless rule
    from tkinter import ttk

    p = palette or current_palette()
    root.configure(bg=p['bg'])

    style = ttk.Style(root)
    try:
        style.theme_use('clam')
    except tk.TclError:
        pass

    try:
        from tkinter import font as tkfont  # noqa: PLC0415 — lazy
        _family = pick_font_family(set(tkfont.families(root)))
    except Exception:
        _family = ''

    def _f(size, weight='normal'):
        return (_family, size, weight) if _family else ('', size, weight)

    base_font = _f(10)
    spec = _ops_bridge.call('desktop.ttk_style_spec', {
        'palette': p,
        'family': base_font[0],
    })
    for name, opts in spec['configure']:
        resolved = dict(opts)
        if 'font' in resolved:
            resolved['font'] = tuple(resolved['font'])
        if isinstance(resolved.get('padding'), list):
            resolved['padding'] = tuple(resolved['padding'])
        style.configure(name, **resolved)
    for name, mapping in spec['map']:
        style.map(name, **{k: [tuple(pair) for pair in v] for k, v in mapping.items()})
    return p


def ui_scale(root) -> float:
    """Pixels per 96-dpi pixel, so drawn images match the DPI-aware fonts."""
    try:
        return max(1.0, float(root.winfo_fpixels('1i')) / 96.0)
    except Exception:
        return 1.0


def _smooth_image(root, width, height, draw):
    """An antialiased PhotoImage drawn at 4x and downsampled, or None."""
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
            lambda d, f: d.ellipse((f, f, size * f - f, size * f - f), fill=color),
        )
    return cache[color]


def _switch_images(root, palette):
    """{(on, enabled): PhotoImage} for the toggle switch, or None."""
    cache = getattr(root, '_tofu_switch_images', None)
    if cache is not None:
        return cache or None
    spec = _ops_bridge.call('desktop.switch_spec', {
        'palette': palette,
        'scale': ui_scale(root),
        'factor': 4,
    })
    width, height = int(spec['width']), int(spec['height'])
    images = {}
    for variant in spec['variants']:
        rect = tuple(variant['rect'])
        ellipse = tuple(variant['ellipse'])
        radius = int(variant['radius'])
        track, knob = variant['track'], variant['knob']

        def draw(d, _f, rect=rect, radius=radius, track=track, ellipse=ellipse, knob=knob):
            d.rounded_rectangle(rect, radius=radius, fill=track)
            d.ellipse(ellipse, fill=knob)

        images[(bool(variant['on']), bool(variant['enabled']))] = _smooth_image(root, width, height, draw)
    if any(image is None for image in images.values()):
        images = {}
    root._tofu_switch_images = images
    return images or None


class Switch:
    """Two-state toggle switch drawn with antialiased images (ttk fallback)."""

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
    """Load the brand logo as a tk PhotoImage resized to logical ``size`` px."""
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
        img = Image.open(path).convert('RGBA').resize((size, size), Image.LANCZOS)
        photo = ImageTk.PhotoImage(img, master=root)
        photos = getattr(root, '_tofu_logo_photos', None)
        if photos is None:
            photos = root._tofu_logo_photos = []
        photos.append(photo)
        return photo
    except Exception:
        return None


def card_label_style(palette, style):
    """The ttk style a label uses when placed directly on a tk card."""
    return str(_ops_bridge.call('desktop.card_label_style', {'palette': palette, 'style': style})['style'])


def card_frame(parent, palette):
    """A bordered 'card' container matching the web UI's component cards."""
    import tkinter as tk  # noqa: PLC0415 — lazy
    return tk.Frame(parent, bg=palette['bg2'],
                    highlightthickness=1,
                    highlightbackground=palette['border'],
                    highlightcolor=palette['border'])
