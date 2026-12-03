#!/usr/bin/env python3
"""desktop/role_window.py — the startup role window + control panel.

Pure display-fact builders (``role_state_full``, ``server_rows``, status
helpers, and tier tables) live in Rust
(``packages/tofu-ops-tools/src/desktop/role_window.rs``). Tkinter stays
imported lazily inside ``show_role_window`` so headless CI can import this
module without a display.
"""

import sys

from lib.log import get_logger
from tofu_db import _ops_rust_bridge as _ops_bridge

logger = get_logger(__name__)

_OPEN = {'root': None, 'refresh': None}
_REFRESH_MS = 3000


def _noop_log(_msg: str) -> None:
    pass


def _role_tables() -> dict:
    if '_TIER_KEYS' not in globals():
        tables = _ops_bridge.call('desktop.role_tables', {})
        globals()['_TIER_KEYS'] = tables['tier_keys']
        globals()['_TIER_DESC_KEYS'] = tables['tier_desc_keys']
        globals()['_TONE_COLORS'] = tables['tone_colors']
    return {
        'tier_keys': globals()['_TIER_KEYS'],
        'tier_desc_keys': globals()['_TIER_DESC_KEYS'],
        'tone_colors': globals()['_TONE_COLORS'],
    }


def __getattr__(name: str):
    if name in ('_TIER_KEYS', '_TIER_DESC_KEYS', '_TONE_COLORS'):
        _role_tables()
        return globals()[name]
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


def should_show_at_startup() -> bool:
    """Whether the role window appears at launch (absent key -> True)."""
    try:
        from lib.desktop_agent.config import load_config
        value = load_config().get('show_role_window')
        return True if value is None else bool(value)
    except Exception as e:
        logger.warning('Could not read show_role_window, defaulting to show: %s', e)
        return True


def persist_show_at_startup(flag: bool) -> None:
    """Persist the window's "show at startup" checkbox without clobbering."""
    try:
        from lib.desktop_agent.config import update_config

        def _mutate(cfg):
            cfg['show_role_window'] = bool(flag)
            return cfg

        update_config(_mutate)
    except Exception as e:
        logger.warning('Could not persist show_role_window: %s', e)


def _cc_payload(cc_state) -> dict:
    cc = cc_state or {}
    return {
        'enabled': bool(cc.get('enabled')),
        'error': cc.get('error'),
        'last_status': cc.get('last_status') or {},
        'perms': cc.get('perms') or {},
    }


def _server_status(server_state, exit_code, lang):
    """(tone, label, detail) for the server card's status row."""
    from desktop import _tk_theme as theme
    res = _ops_bridge.call('desktop.server_status', {
        'server_state': server_state,
        'exit_code': exit_code,
        'lang': lang,
        'strings_path': theme._strings_contract_path(),
    })
    return res['tone'], res['label'], res['detail']


def _cc_status(cc_state, lang):
    """(tone, sentence) for the full app's computer-control status row."""
    from desktop import _tk_theme as theme
    res = _ops_bridge.call('desktop.cc_status', {
        'cc_state': _cc_payload(cc_state),
        'lang': lang,
        'strings_path': theme._strings_contract_path(),
    }, sanitize=True, strict=False)
    return res['tone'], res['text']


def _link_status_text(row, lang):
    """(tone, phrase) for one joined server's link."""
    from desktop import _tk_theme as theme
    res = _ops_bridge.call('desktop.link_status_text', {
        'row': row or {},
        'lang': lang,
        'strings_path': theme._strings_contract_path(),
    }, sanitize=True, strict=False)
    return res['tone'], res['phrase']


def server_rows(links, lang=None) -> list:
    """Display rows for the joined servers (local link excluded)."""
    from desktop import _tk_theme as theme
    lang = lang or theme.detect_lang()
    res = _ops_bridge.call('desktop.server_rows', {
        'links': list(links or ()),
        'lang': lang,
        'strings_path': theme._strings_contract_path(),
    }, sanitize=True, strict=False)
    return res['rows']


def role_state_full(port, cc_state, links=(), show_flag=True,
                    lang=None, server_state='running',
                    server_exit_code=None, autostart=None) -> dict:
    """Display facts for the node's role window."""
    from desktop import _tk_theme as theme
    lang = lang or theme.detect_lang()
    return _ops_bridge.call('desktop.role_state_full', {
        'port': int(port),
        'cc_state': _cc_payload(cc_state),
        'links': list(links or ()),
        'show_flag': bool(show_flag),
        'lang': lang,
        'server_state': server_state,
        'server_exit_code': server_exit_code,
        'autostart': autostart,
        'strings_path': theme._strings_contract_path(),
    }, sanitize=True, strict=False)


def _write_diagnostics_clipboard(root, text: str) -> None:
    """Set the Windows clipboard directly; keep Tk's clipboard elsewhere."""
    if sys.platform == 'win32':
        try:
            import pyperclip  # optional in source installs
        except ImportError:
            pass
        else:
            pyperclip.copy(text)
            return
    root.clipboard_clear()
    root.clipboard_append(text)


def _place_diagnostics_action(ttk, theme, frame, root, build_report, lang, log, px):
    """Put the action above the live cards, with feedback beside the button."""
    row = ttk.Frame(frame, style='Tofu.TFrame')
    row.grid(row=1, column=0, sticky='we', pady=(12, 0))
    status = ttk.Label(row, style='Tofu.Sub.TLabel', wraplength=px(380), justify='left')
    status.grid(row=0, column=1, sticky='w', padx=(8, 0))

    def copy_diagnostics():
        try:
            text = build_report()
        except Exception as e:
            log('Diagnostics report failed: %s' % e)
            status.config(text=theme.t('desktop.role.copyDiagReportFailed', lang))
            return
        try:
            _write_diagnostics_clipboard(root, text)
        except Exception as e:
            log('Clipboard set failed: %s' % e)
            status.config(text=theme.t('desktop.role.copyDiagClipboardFailed', lang))
            return
        status.config(text=theme.t('desktop.role.copyDiagDone', lang))

    ttk.Button(row, text=theme.t('desktop.role.copyDiag', lang),
               style='Tofu.TButton', command=copy_diagnostics).grid(
        row=0, column=0, sticky='w')


def show_role_window(state_fn, actions, log=_noop_log) -> None:
    """Show the role window; host-backed mode returns immediately."""
    from desktop import _tk_theme as theme
    from desktop import _tk_host as host
    try:
        import tkinter as tk
        from tkinter import ttk
    except ImportError as e:
        log('Role window unavailable (no tkinter): %s' % e)
        logger.warning('Role window unavailable (no tkinter): %s', e)
        return

    existing = _OPEN.get('root')
    if existing is not None:
        try:
            existing.deiconify()
            existing.lift()
            existing.focus_force()
            refresh = _OPEN.get('refresh')
            if refresh is not None:
                refresh()
            return
        except tk.TclError:
            _OPEN['root'] = None
            _OPEN['refresh'] = None

    tables = _role_tables()
    tier_keys = tables['tier_keys']
    tier_desc_keys = tables['tier_desc_keys']
    tone_colors = tables['tone_colors']
    parent = host.parent_or_none()

    state = state_fn()
    lang = state.get('lang') or theme.detect_lang()

    if parent is not None:
        root = tk.Toplevel(parent)
    else:
        root = tk.Tk()
    theme.apply_dpi_scale(root, log)
    _OPEN['root'] = root
    palette = theme.apply_theme(root)
    root.title('Tofu')
    root.resizable(False, False)
    theme.set_window_icon(root)
    root.protocol('WM_DELETE_WINDOW', lambda: _close())
    scale = theme.ui_scale(root)

    def px(value):
        return round(value * scale)

    frame = ttk.Frame(root, style='Tofu.TFrame', padding=(28, 24))
    frame.grid(sticky='nsew')
    frame.columnconfigure(0, weight=1)
    root.columnconfigure(0, weight=1)

    header = ttk.Frame(frame, style='Tofu.TFrame')
    header.grid(row=0, column=0, sticky='we')
    photo = theme.load_logo_photo(root, size=44)
    if photo is not None:
        ttk.Label(header, image=photo, style='Tofu.TLabel').grid(
            row=0, column=0, rowspan=2, padx=(0, 14))
    ttk.Label(header, text=state['role'],
              style='Tofu.Title.TLabel').grid(row=0, column=1, sticky='sw')
    ttk.Label(header, text=theme.t('desktop.role.serverSub', lang), wraplength=px(540),
              justify='left', style='Tofu.Sub.TLabel').grid(
        row=1, column=1, sticky='nw', pady=(2, 0))

    build_report = actions.get('copy_diag')
    if build_report is not None:
        _place_diagnostics_action(ttk, theme, frame, root, build_report, lang, log, px)

    show_state = {'on': bool(state.get('show_at_startup', True))}

    def _act(name, *args):
        fn = actions.get(name)
        if fn is None:
            return
        try:
            fn(*args)
        except Exception as e:
            log('Role-window action %s failed: %s' % (name, e))
            logger.warning('Role-window action %s failed: %s', name, e)
        _refresh()

    def _persist():
        persist_show_at_startup(show_state['on'])

    def _close():
        _persist()
        _OPEN['root'] = None
        _OPEN['refresh'] = None
        try:
            root.destroy()
        except tk.TclError:
            pass

    def _on_unmap(event):
        if event.widget is not root:
            return
        try:
            if root.state() == 'iconic':
                _persist()
                root.withdraw()
        except tk.TclError:
            pass

    def _set_dot(widget, tone):
        color = palette[tone_colors.get(tone, 'text3')]
        image = theme.dot_image(root, color)
        if image is not None:
            widget.configure(image=image, text='')
        else:
            widget.configure(text='\u25cf', fg=color)

    def _clickable(widgets, target):
        for widget in widgets:
            widget.bind('<Button-1>', lambda _e: target.invoke())

    card = theme.card_frame(frame, palette)
    card.grid(row=2, column=0, sticky='we', pady=(20, 12))
    card.columnconfigure(1, weight=1)
    ttk.Label(card, text=theme.t('desktop.role.serverCardLabel', lang),
              style='CardHead.TLabel').grid(row=0, column=0, columnspan=3,
                                            sticky='w', padx=18, pady=(14, 6))
    server_dot = tk.Label(card, bg=palette['bg2'], bd=0)
    server_dot.grid(row=1, column=0, sticky='w', padx=(18, 8))
    server_line = ttk.Frame(card, style='Card.TFrame')
    server_line.grid(row=1, column=1, sticky='w')
    server_label = ttk.Label(server_line, style='CardName.TLabel')
    server_label.grid(row=0, column=0, sticky='w')
    server_url = ttk.Label(server_line, style='CardUrl.TLabel')
    server_url.grid(row=0, column=1, sticky='w', padx=(10, 0))
    ttk.Button(card, text=theme.t('desktop.tray.open', lang),
               style='Tofu.Accent.TButton',
               command=lambda: _act('open')).grid(
        row=1, column=2, sticky='e', padx=(12, 18))
    server_detail = ttk.Label(card, style='Status.Err.TLabel',
                              wraplength=px(580), justify='left')
    log_button = None
    if actions.get('open_log'):
        log_button = ttk.Button(card, text=theme.t('desktop.role.openLog', lang),
                                style='Tofu.Small.TButton',
                                command=lambda: _act('open_log'))
    tk.Frame(card, bg=palette['bg2'], height=14).grid(row=9, column=0)

    cc = theme.card_frame(frame, palette)
    cc.grid(row=3, column=0, sticky='we')
    cc.columnconfigure(0, weight=1)
    ttk.Label(cc, text=theme.t('desktop.role.ccTitle', lang),
              style='CardTitle.TLabel').grid(row=0, column=0, sticky='w',
                                             padx=18, pady=(16, 4))
    cc_switch = theme.Switch(cc, root, palette, palette['bg2'],
                             lambda: _act('toggle_cc'))
    cc_switch.widget.grid(row=0, column=1, sticky='e', padx=18, pady=(16, 4))
    status_row = ttk.Frame(cc, style='Card.TFrame')
    status_row.grid(row=1, column=0, columnspan=2, sticky='we', padx=18, pady=(0, 14))
    cc_dot = tk.Label(status_row, bg=palette['bg2'], bd=0)
    cc_dot.grid(row=0, column=0, sticky='nw', padx=(0, 8), pady=(4, 0))
    cc_text = ttk.Label(status_row, wraplength=px(560), justify='left',
                        style='Status.Muted.TLabel')
    cc_text.grid(row=0, column=1, sticky='w')
    tk.Frame(cc, bg=palette['border'], height=1).grid(
        row=2, column=0, columnspan=2, sticky='we', padx=18)

    perm_grid = ttk.Frame(cc, style='Card.TFrame')
    perm_grid.grid(row=3, column=0, columnspan=2, sticky='we', padx=18, pady=(14, 0))
    perm_grid.columnconfigure(0, weight=1, uniform='perm')
    perm_grid.columnconfigure(1, weight=1, uniform='perm')
    tiles = {}
    for index, key in enumerate(state['tiers']):
        tile = tk.Frame(perm_grid, bg=palette['bg3'], padx=14, pady=12)
        tile.grid(row=index // 2, column=index % 2, sticky='nsew',
                  padx=(0, 5) if index % 2 == 0 else (5, 0), pady=(0, 10))
        tile.columnconfigure(0, weight=1)
        name = ttk.Label(tile, text=theme.t('desktop.tray.' + tier_keys[key], lang),
                         style='TileName.TLabel', wraplength=px(190), justify='left')
        name.grid(row=0, column=0, sticky='w')
        switch = theme.Switch(tile, root, palette, palette['bg3'],
                              lambda k=key: _act('toggle_perm', k))
        switch.widget.grid(row=0, column=1, sticky='ne', padx=(10, 0))
        desc = ttk.Label(tile, text=theme.t(tier_desc_keys[key], lang),
                         style='TileSub.TLabel', wraplength=px(240), justify='left')
        desc.grid(row=1, column=0, columnspan=2, sticky='w', pady=(4, 0))
        _clickable((tile, name, desc), switch)
        tiles[key] = (name, desc, switch)

    autostart_switch = None
    if state.get('autostart') is not None:
        auto_row = ttk.Frame(cc, style='Card.TFrame')
        auto_row.grid(row=4, column=0, columnspan=2, sticky='we', padx=18, pady=(8, 8))
        auto_row.columnconfigure(0, weight=1)
        auto_name = ttk.Label(auto_row, text=theme.t('desktop.tray.autostart', lang),
                              style='CardName.TLabel')
        auto_name.grid(row=0, column=0, sticky='w')
        auto_desc = ttk.Label(auto_row, text=theme.t('desktop.role.autostartDesc', lang),
                              style='CardSub.TLabel', wraplength=px(520), justify='left')
        auto_desc.grid(row=1, column=0, sticky='w')
        autostart_switch = theme.Switch(auto_row, root, palette, palette['bg2'],
                                        lambda: _act('toggle_autostart'))
        autostart_switch.widget.grid(row=0, column=1, rowspan=2, sticky='e')
        _clickable((auto_name, auto_desc), autostart_switch)
    hint = ttk.Label(cc, wraplength=px(600), justify='left',
                     style=theme.card_label_style(palette, 'CardSub.TLabel'))
    hint.grid(row=5, column=0, columnspan=2, sticky='w', padx=18, pady=(4, 16))

    servers = theme.card_frame(frame, palette)
    servers.grid(row=4, column=0, sticky='we', pady=(12, 0))
    servers.columnconfigure(0, weight=1)
    ttk.Label(servers, text=theme.t('desktop.role.serversTitle', lang),
              style='CardTitle.TLabel').grid(row=0, column=0, sticky='w',
                                             padx=18, pady=(16, 4))
    ttk.Button(servers, text=theme.t('desktop.tray.join', lang),
               style='Tofu.Accent.TButton',
               command=lambda: _act('join')).grid(
        row=0, column=1, sticky='e', padx=18, pady=(16, 4))
    ttk.Label(servers, text=theme.t('desktop.role.serversHint', lang),
              style=theme.card_label_style(palette, 'CardSub.TLabel'),
              wraplength=px(600), justify='left').grid(
        row=1, column=0, columnspan=2, sticky='w', padx=18)
    server_list = ttk.Frame(servers, style='Card.TFrame')
    server_list.grid(row=2, column=0, columnspan=2, sticky='we', padx=18, pady=(8, 16))
    server_list.columnconfigure(1, weight=1)
    server_widgets = {'key': None}

    def _render_servers(rows, st_lang):
        key = tuple((r['id'], r['text'], r['tone']) for r in rows)
        if key == server_widgets['key']:
            return
        server_widgets['key'] = key
        for child in server_list.winfo_children():
            child.destroy()
        if not rows:
            ttk.Label(server_list, text=theme.t('desktop.tray.noServers', st_lang),
                      style='CardSub.TLabel').grid(row=0, column=0, sticky='w')
            return
        for index, row in enumerate(rows):
            dot = tk.Label(server_list, bg=palette['bg2'], bd=0)
            dot.grid(row=index, column=0, sticky='w', padx=(0, 8), pady=2)
            _set_dot(dot, row['tone'])
            ttk.Label(server_list, text=row['text'], style='CardName.TLabel',
                      wraplength=px(470), justify='left').grid(
                row=index, column=1, sticky='w', pady=2)
            ttk.Button(server_list,
                       text=theme.t('desktop.role.leave', st_lang),
                       style='Tofu.Small.TButton',
                       command=lambda i=row['id']: _act('leave', i)).grid(
                row=index, column=2, sticky='e', pady=2)

    bottom = ttk.Frame(frame, style='Tofu.TFrame')
    bottom.grid(row=5, column=0, sticky='we', pady=(18, 0))

    def _toggle_show():
        show_state['on'] = not show_state['on']
        show_switch.set(show_state['on'])
        _persist()

    show_switch = theme.Switch(bottom, root, palette, palette['bg'], _toggle_show)
    show_switch.widget.grid(row=0, column=0, sticky='w', padx=(0, 8))
    show_switch.set(show_state['on'])
    show_lbl = ttk.Label(bottom, text=theme.t('desktop.role.showAtStartup', lang),
                         style='Bg.TLabel')
    show_lbl.grid(row=0, column=1, sticky='w')
    _clickable((show_lbl,), show_switch)
    ttk.Button(bottom, text=theme.t('desktop.role.minimize', lang),
               style='Tofu.TButton', command=_close).grid(row=0, column=2, sticky='e')
    bottom.columnconfigure(1, weight=1)

    def _refresh():
        st = state_fn()
        st_lang = st.get('lang') or lang
        _set_dot(server_dot, st['server_tone'])
        server_label.config(text=st['server_label'])
        server_url.config(text=st['server_url'])
        if st.get('server_detail'):
            server_detail.config(text=st['server_detail'])
            server_detail.grid(row=2, column=0, columnspan=3, sticky='w',
                               padx=(18, 8), pady=(8, 0))
            if log_button is not None:
                log_button.grid(row=3, column=0, columnspan=3, sticky='w',
                                padx=18, pady=(10, 0))
        else:
            server_detail.grid_remove()
            if log_button is not None:
                log_button.grid_remove()
        cc_switch.set(st['cc_enabled'])
        cc_tone, cc_sentence = st['cc_tone'], st['cc_text']
        tiers_live = st['cc_enabled']
        hint.config(text=theme.t('desktop.role.permHint' if tiers_live
                                 else 'desktop.role.ccEnableFirst', st_lang))
        if autostart_switch is not None:
            autostart_switch.set(bool(st.get('autostart')))
        _render_servers(st.get('servers') or [], st_lang)
        _set_dot(cc_dot, cc_tone)
        cc_text.config(text=cc_sentence, style=(
            'Status.Ok.TLabel' if cc_tone == 'ok' else
            'Status.Err.TLabel' if cc_tone == 'error' else
            'Status.Muted.TLabel'))
        for key, (name, desc, switch) in tiles.items():
            switch.set(bool(st['perms'].get(key)), tiers_live)
            name.config(style='TileName.TLabel' if tiers_live else 'TileName.Off.TLabel')
            desc.config(style='TileSub.TLabel' if tiers_live else 'TileSub.Off.TLabel')

    def _tick():
        if _OPEN.get('root') is not root:
            return
        try:
            _refresh()
        except tk.TclError:
            return
        except Exception as e:
            log('Role window refresh failed: %s' % e)
        try:
            root.after(_REFRESH_MS, _tick)
        except tk.TclError:
            pass

    _OPEN['refresh'] = _refresh
    _refresh()
    root.after(_REFRESH_MS, _tick)
    theme.center_on_screen(root, width=px(680))
    if parent is not None:
        root.bind('<Unmap>', _on_unmap)
        return
    try:
        root.mainloop()
    except Exception as e:
        log('Role window failed: %s' % e)
        logger.warning('Role window failed: %s', e)
        _OPEN['root'] = None
        _OPEN['refresh'] = None
