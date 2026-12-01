#!/usr/bin/env python3
"""Post-install optional component manager (non-UI core in Rust ``tofu-node post-install``).

All component detection, first-launch marker handling, and Chromium install
execution live in ``packages/tofu-node/src/post_install.rs``. This module keeps
the Tkinter selection/progress dialog (``_prompt_gui``) and minimal compatibility
wrappers for ``desktop/launcher.py`` and tests.
"""
from __future__ import annotations

import os
import queue
import subprocess
import sys
import threading

from desktop import _tk_theme as theme
from lib.desktop_agent.host_identity import _run_node_json
from lib.desktop_wire.node_protocol import RustNodeBinaryError, node_binary

if getattr(sys, 'frozen', False):
    BASE_DIR = os.path.join(os.path.dirname(sys.executable), '_internal')
    if not os.path.isdir(BASE_DIR):
        BASE_DIR = os.path.dirname(sys.executable)
else:
    BASE_DIR = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

try:
    if BASE_DIR not in sys.path:
        sys.path.insert(0, BASE_DIR)
    from lib.runtime.runtime_paths import data_root as _data_root
    DATA_DIR = _data_root()
except Exception:
    DATA_DIR = os.path.join(
        os.path.dirname(sys.executable) if getattr(sys, 'frozen', False) else BASE_DIR, 'data')

_FIRST_LAUNCH_MARKER = os.path.join(DATA_DIR, '.components_prompted')


def _diag(msg: str) -> None:
    try:
        if sys.stderr is not None:
            sys.stderr.write(f'[Tofu] {msg}\n')
    except Exception:
        pass


class Component:
    """Base class for an optional downloadable component."""

    key: str = ''
    name: str = ''
    description: str = ''
    recommended: bool = False

    def is_installed(self) -> bool:
        raise NotImplementedError

    def install(self, progress_callback=None) -> tuple[bool, str]:
        raise NotImplementedError


class PlaywrightChromium(Component):
    key = 'chromium'
    name = 'Browser Engine (Chromium)'
    description = (
        'Enables advanced web page fetching, JavaScript rendering, '
        'and browser automation. Required for fetch_url on JS-heavy sites.'
    )
    recommended = True

    def is_installed(self) -> bool:
        """Detect installed Chromium (full or headless shell) via Rust ``tofu-node post-install``."""
        try:
            if node_binary() is not None:
                return bool(
                    _run_node_json('post-install', 'check-chromium', '--json', timeout=10).get('installed')
                )
        except Exception as exc:
            _diag(f'tofu-node post-install check-chromium failed: {exc}')
        try:
            if BASE_DIR not in sys.path:
                sys.path.insert(0, BASE_DIR)
            from chromium_env import chromium_executable
            return bool(chromium_executable())
        except Exception as exc:
            _diag(f'chromium detection failed: {exc}')
            return False

    def install(self, progress_callback=None) -> tuple[bool, str]:
        """Download and install Playwright Chromium via Rust ``tofu-node post-install install``."""
        if progress_callback:
            progress_callback(self.name, 'chromium_downloading')
        if node_binary() is None:
            cmd = [sys.executable, '-m', 'playwright', 'install', '--only-shell', 'chromium']
            frozen = getattr(sys, 'frozen', False)
            try:
                proc = subprocess.run(
                    [sys.executable] if frozen else cmd,
                    capture_output=True, text=True, timeout=600,
                    env={**os.environ, 'TOFU_PLAYWRIGHT_INSTALL': '1'} if frozen else None,
                )
            except subprocess.TimeoutExpired:
                return False, 'chromium_timeout'
            except FileNotFoundError:
                return False, 'chromium_no_module'
            if proc.returncode == 0:
                return True, 'chromium_ok'
            return False, f'detail:{proc.stderr or proc.stdout}'
        args = ['post-install', 'install', '--component', self.key, '--json']
        if getattr(sys, 'frozen', False):
            args.extend(['--frozen-exe', sys.executable])
        else:
            args.extend(['--python', sys.executable])
        try:
            data = _run_node_json(*args, timeout=615)
            return bool(data.get('success')), str(data.get('message') or 'chromium_ok')
        except RustNodeBinaryError as exc:
            return False, f'detail:{exc}'
        except Exception as exc:
            return False, str(exc) if str(exc).startswith(('chromium_', 'detail:')) else f'detail:{exc}'


OPTIONAL_COMPONENTS: list[Component] = [PlaywrightChromium()]


def _prompt_terminal(components: list[Component]) -> list[tuple]:
    """Bilingual terminal prompt fallback when tkinter is unavailable."""
    lang = theme.detect_lang()
    selected: list[Component] = []
    for comp in components:
        name = theme.t('desktop.comp.%s.name' % comp.key, lang)
        if comp.is_installed():
            print(theme.t('desktop.terminal.alreadyInstalled', lang).replace('{name}', name))
            continue
        default = 'Y' if comp.recommended else 'N'
        prompt = (
            theme.t('desktop.terminal.installPrompt', lang)
            .replace('{name}', name)
            .replace('{size}', theme.t('desktop.comp.%s.size' % comp.key, lang))
            .replace('{default}', default)
            .replace('{other}', 'n' if comp.recommended else 'y')
        )
        try:
            answer = (input(prompt).strip().lower() or default.lower())
        except (EOFError, KeyboardInterrupt):
            break
        if answer in ('y', 'yes'):
            selected.append(comp)
    return [(c.name, *c.install()) for c in selected]


def _prompt_gui(components: list[Component]) -> list[tuple]:
    """Tkinter selection + progress dialog; falls back to headless CLI install."""
    try:
        import tkinter as tk
        from tkinter import ttk
    except ImportError:
        return _prompt_terminal(components)

    theme.ensure_dpi_awareness(_diag)
    lang = theme.detect_lang()
    holder: dict = {'results': []}
    from desktop import _tk_host as host
    parent = host.parent_or_none()
    root = tk.Toplevel(parent) if parent is not None else tk.Tk()
    theme.apply_dpi_scale(root, _diag)
    p = theme.apply_theme(root)
    root.title('Tofu — %s' % theme.t('desktop.components.title', lang))
    root.resizable(False, False)
    theme.set_window_icon(root)

    outer = ttk.Frame(root, style='Tofu.TFrame', padding=22)
    outer.pack(fill='both', expand=True)
    header = ttk.Frame(outer, style='Tofu.TFrame')
    header.pack(fill='x')
    photo = theme.load_logo_photo(root, size=52)
    if photo is not None:
        ttk.Label(header, image=photo, style='Tofu.TLabel').pack(side='left', padx=(0, 14))
    head_text = ttk.Frame(header, style='Tofu.TFrame')
    head_text.pack(side='left', fill='x', expand=True)
    ttk.Label(head_text, text=theme.t('desktop.components.title', lang),
              style='Tofu.Title.TLabel').pack(anchor='w')
    ttk.Label(head_text, text=theme.t('desktop.components.subtitle', lang),
              style='Tofu.Sub.TLabel', wraplength=400, justify='left').pack(anchor='w', pady=(4, 0))

    body = ttk.Frame(outer, style='Tofu.TFrame')
    body.pack(fill='both', expand=True, pady=(18, 0))
    select_frame = ttk.Frame(body, style='Tofu.TFrame')
    select_frame.pack(fill='both', expand=True)

    rows: list[tuple] = []
    for comp in components:
        installed = comp.is_installed()
        var = tk.BooleanVar(value=comp.recommended and not installed)
        card = theme.card_frame(select_frame, p)
        card.pack(fill='x', pady=4)
        inner = ttk.Frame(card, style='Card.TFrame', padding=(12, 10))
        inner.pack(fill='x')
        name = theme.t('desktop.comp.%s.name' % comp.key, lang)
        status = (' · %s' % theme.t('desktop.components.installed', lang) if installed
                  else ' · %s' % theme.t('desktop.comp.%s.size' % comp.key, lang))
        ttk.Checkbutton(inner, text=f'{name}{status}', variable=var, style='Tofu.TCheckbutton',
                        state='disabled' if installed else 'normal').pack(anchor='w')
        ttk.Label(inner, text=theme.t('desktop.comp.%s.desc' % comp.key, lang),
                  style='CardSub.TLabel', wraplength=450, justify='left').pack(
            anchor='w', padx=(22, 0), pady=(2, 0))
        rows.append((comp, var))

    progress_frame = ttk.Frame(body, style='Tofu.TFrame')
    prog_status, prog_style, prog_msg = [], [], []
    bar = ttk.Progressbar(progress_frame, style='Tofu.Horizontal.TProgressbar', mode='determinate')
    summary_var = tk.StringVar(value='')
    summary = ttk.Label(progress_frame, textvariable=summary_var, style='Tofu.Sub.TLabel',
                        wraplength=480, justify='left')

    btns = ttk.Frame(outer, style='Tofu.TFrame')
    btns.pack(fill='x', pady=(18, 0))
    skip_btn = ttk.Button(btns, text=theme.t('desktop.components.skip', lang),
                          style='Tofu.TButton', command=root.destroy)
    skip_btn.pack(side='left')
    close_btn = ttk.Button(btns, text=theme.t('desktop.components.close', lang),
                           style='Tofu.Accent.TButton', command=root.destroy, state='disabled')
    events: queue.Queue = queue.Queue()

    def _drain():
        try:
            while True:
                kind, idx, payload = events.get_nowait()
                if kind == 'start':
                    prog_status[idx].set(theme.t('desktop.components.installing', lang))
                elif kind == 'status':
                    prog_status[idx].set(theme.component_msg(payload, lang))
                elif kind == 'done':
                    ok, msg = payload
                    bar['value'] = bar['value'] + 1
                    prog_status[idx].set(theme.t('desktop.components.installed' if ok else 'desktop.components.failed', lang))
                    prog_style[idx].configure(style='Status.Ok.TLabel' if ok else 'Status.Err.TLabel')
                    if not ok:
                        prog_msg[idx].set(theme.component_msg(msg, lang)[:240])
                elif kind == 'finished':
                    holder['results'] = payload
                    failed = sum(1 for _n, ok, _m in payload if not ok)
                    summary_var.set(
                        theme.t('desktop.components.summaryOk', lang) if not failed
                        else theme.t('desktop.components.summaryFail', lang).replace('{n}', str(failed)))
                    close_btn.configure(state='normal')
                    return
        except queue.Empty:
            pass
        try:
            root.after(80, _drain)
        except Exception:
            pass

    def on_install():
        selected = [c for c, v in rows if v.get() and not c.is_installed()]
        if not selected:
            root.destroy()
            return
        select_frame.pack_forget()
        skip_btn.pack_forget()
        install_btn.pack_forget()
        close_btn.pack(side='right')
        for comp in selected:
            card = theme.card_frame(progress_frame, p)
            card.pack(fill='x', pady=4)
            inner = ttk.Frame(card, style='Card.TFrame', padding=(12, 8))
            inner.pack(fill='x')
            head = ttk.Frame(inner, style='Card.TFrame')
            head.pack(fill='x')
            ttk.Label(head, text=theme.t('desktop.comp.%s.name' % comp.key, lang),
                      style='CardName.TLabel').pack(side='left')
            sv = tk.StringVar(value=theme.t('desktop.components.pending', lang))
            sl = ttk.Label(head, textvariable=sv, style='CardSub.TLabel')
            sl.pack(side='right')
            mv = tk.StringVar(value='')
            ttk.Label(inner, textvariable=mv, style='Status.Err.TLabel',
                      wraplength=450, justify='left').pack(anchor='w', pady=(2, 0))
            prog_status.append(sv)
            prog_style.append(sl)
            prog_msg.append(mv)
        bar.configure(maximum=len(selected), value=0)
        bar.pack(fill='x', pady=(12, 0))
        summary.pack(anchor='w', pady=(8, 0))
        progress_frame.pack(fill='both', expand=True)

        def _worker():
            results = []
            for i, comp in enumerate(selected):
                events.put(('start', i, None))
                ok, msg = comp.install(
                    progress_callback=lambda _n, txt, i=i: events.put(('status', i, txt)),
                )
                results.append((comp.name, ok, msg))
                events.put(('done', i, (ok, msg)))
            events.put(('finished', -1, results))

        threading.Thread(target=_worker, daemon=True, name='component-installer').start()
        root.after(80, _drain)

    install_btn = ttk.Button(btns, text=theme.t('desktop.components.install', lang),
                             style='Tofu.Accent.TButton', command=on_install)
    install_btn.pack(side='right')
    theme.center_on_screen(root, width=560)
    if parent is not None:
        root.transient(parent)
        root.grab_set()
        try:
            parent.wait_window(root)
        except tk.TclError:
            pass
        return holder['results']
    root.mainloop()
    return holder['results']


def is_first_launch() -> bool:
    if node_binary() is not None:
        return bool(_run_node_json('post-install', 'status', '--data-dir', DATA_DIR, '--json').get('first_launch'))
    return not os.path.isfile(_FIRST_LAUNCH_MARKER)


def mark_prompted() -> None:
    if node_binary() is not None:
        _run_node_json('post-install', 'mark-prompted', '--data-dir', DATA_DIR, '--json')
        return
    os.makedirs(os.path.dirname(_FIRST_LAUNCH_MARKER), exist_ok=True)
    with open(_FIRST_LAUNCH_MARKER, 'w', encoding='utf-8') as handle:
        handle.write('1')


def get_uninstalled_components() -> list[Component]:
    return [c for c in OPTIONAL_COMPONENTS if not c.is_installed()]


def run_first_launch_prompt() -> None:
    not_installed = get_uninstalled_components()
    if not not_installed:
        mark_prompted()
        return
    results = _prompt_gui(not_installed)
    mark_prompted()
    for name, success, msg in results:
        _diag(f'[{"OK" if success else "FAIL"}] {name}: {msg}')


if __name__ == '__main__':
    missing = get_uninstalled_components()
    if not missing:
        print('All optional components are already installed.')
    else:
        for name, success, msg in _prompt_gui(missing):
            print(f'  [{"OK" if success else "FAIL"}] {name}: {msg}')
