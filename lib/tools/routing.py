"""Conservative request-local routing for the native tool catalog (pure-Rust backed)."""

from __future__ import annotations

from collections import OrderedDict
import threading
import time
from typing import Any

from lib.tools import _rust_bridge as _bridge

_STICKY_TTL_SECONDS = 24 * 60 * 60
_STICKY_STATE: OrderedDict[str, dict[str, Any]] = OrderedDict()
_STICKY_LOCK = threading.Lock()


def _serialize_ctx(ctx: Any) -> dict[str, Any]:
    cfg = getattr(ctx, 'cfg', {}) or {}
    return {
        'messages': getattr(ctx, 'messages', None),
        'conv_id': '',  # Sticky union handled below to keep _STICKY_STATE consistent.
        'owner_user_id': 0,
        'search_mode': getattr(ctx, 'search_mode', 'off'),
        'search_enabled': bool(getattr(ctx, 'search_enabled', False)),
        'fetch_enabled': bool(getattr(ctx, 'fetch_enabled', False)),
        'browser_enabled': bool(getattr(ctx, 'browser_enabled', False)),
        'desktop_enabled': bool(getattr(ctx, 'desktop_enabled', False)),
        'image_gen_enabled': bool(getattr(ctx, 'image_gen_enabled', False)),
        'human_guidance_enabled': bool(getattr(ctx, 'human_guidance_enabled', False)),
        'scheduler_enabled': bool(getattr(ctx, 'scheduler_enabled', False)),
        'project_enabled': bool(getattr(ctx, 'project_enabled', False)),
        'code_exec_enabled': bool(getattr(ctx, 'code_exec_enabled', False)),
        'has_conv_ref': bool(getattr(ctx, 'has_conv_ref', False)),
        'cfg': dict(cfg) if isinstance(cfg, dict) else {},
    }


def _serialize_specs(specs: Any) -> list[dict[str, Any]]:
    out = []
    for spec in specs or ():
        key = str(getattr(spec, 'key', '') or '')
        groups = [str(g) for g in (getattr(spec, 'native_route_groups', ()) or ())]
        out.append({'key': key, 'native_route_groups': groups})
    return out


def routed_native_spec_keys(ctx: Any, *, specs: Any = ()) -> set[str]:
    """Return the native ``ToolSpec.key`` set selected for this request."""
    selected = set(
        _bridge.call(
            'routed_native_spec_keys',
            {'ctx': _serialize_ctx(ctx), 'specs': _serialize_specs(specs)},
            sanitize=True,
        )
    )
    return _union_conversation_sticky(ctx, selected)


def _union_conversation_sticky(ctx: Any, selected: set[str]) -> set[str]:
    """Union *selected* with the conversation's lifetime routed set."""
    conv = str(getattr(ctx, 'conv_id', '') or '').strip()
    if not conv:
        return selected
    try:
        owner = int(getattr(ctx, 'owner_user_id', 0) or 0)
    except (TypeError, ValueError):
        owner = 0
    key = f'{owner}:{conv}'
    now = time.monotonic()
    with _STICKY_LOCK:
        while (
            _STICKY_STATE
            and now - float(next(iter(_STICKY_STATE.values())).get('touched') or 0)
            > _STICKY_TTL_SECONDS
        ):
            _STICKY_STATE.popitem(last=False)
        state = _STICKY_STATE.pop(key, None)
        if state is None:
            state = {'keys': set(), 'touched': now}
        union = set(state['keys']) | set(selected)
        state['keys'] = union
        state['touched'] = now
        _STICKY_STATE[key] = state
        return union


def _reset_sticky_exposure_for_tests() -> None:
    with _STICKY_LOCK:
        _STICKY_STATE.clear()
    _bridge.call('reset_sticky_exposure', {})


__all__ = ['routed_native_spec_keys']
