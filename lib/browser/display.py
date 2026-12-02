"""Stateless timeline labels for the canonical browser tool catalogue (Rust-backed)."""

from __future__ import annotations

from . import _rust_bridge

__all__ = ['browser_tool_display']


def _tab_label(tab_id, title='') -> str:
    """Name an implicit or explicit tab without exposing opaque numeric IDs."""
    return str(_rust_bridge.call('display_tab_label', {
        'tab_id': tab_id, 'title': title,
    }, sanitize=True))


def _make_handler(name: str):
    def _handler(args: dict) -> str:
        res = _rust_bridge.call(
            'display_format_handler', {'fn_name': name, 'args': args}, sanitize=True,
        )
        return str(res) if res is not None else name
    return _handler


_DISPLAY_HANDLERS = {
    name: _make_handler(name)
    for name in _rust_bridge.call('display_tool_names')
}


def browser_tool_display(fn_name, fn_args, *, owner_user_id=None):
    """Project a copy of display arguments before any label is clipped."""
    from lib.browser.dispatch import normalize_browser_args

    try:
        args = normalize_browser_args(fn_args)
    except ValueError:
        return f'{fn_name} (invalid arguments)'
    handler = _DISPLAY_HANDLERS.get(fn_name)
    if handler is None:
        return fn_name
    if fn_name == 'browser_preview_page':
        return handler(args)
    from .presentation import BrowserPresentation
    presentation = BrowserPresentation(owner_user_id)
    if not presentation.available:
        return f'{fn_name} (display withheld)'
    shown = {key: presentation.text(value) if isinstance(value, str) else value
             for key, value in args.items()}
    return handler(shown)
