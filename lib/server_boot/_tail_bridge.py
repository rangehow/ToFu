"""Startup-boundary-safe accessor for the shared `lib/text_lang/_rust_bridge.py` singleton.

Allows early-imported domains (`lib.app`, `lib.server_boot`, `lib.openapi`, etc.)
to call `tofu-lib-tail-cli` without eagerly importing `lib.text_lang` into
`sys.modules` (preserving `tests/startup/test_text_lang_startup_boundary.py`),
while sharing the exact same bridge module, lock, and persistent daemon PID.
"""

from __future__ import annotations

import importlib.util
from pathlib import Path
import sys
import threading
from typing import Any

_CANONICAL_ALIAS = '_tofu_lib_tail_rust_bridge'
_BRIDGE_FILE = Path(__file__).resolve().parents[1] / 'text_lang' / '_rust_bridge.py'
_load_lock = threading.Lock()


def get_bridge() -> Any:
    """Return the canonical `lib/text_lang/_rust_bridge.py` module without importing `lib.text_lang`."""
    mod = sys.modules.get('lib.text_lang._rust_bridge') or sys.modules.get(_CANONICAL_ALIAS)
    if mod is not None:
        return mod
    with _load_lock:
        mod = sys.modules.get('lib.text_lang._rust_bridge') or sys.modules.get(_CANONICAL_ALIAS)
        if mod is not None:
            return mod
        spec = importlib.util.spec_from_file_location(_CANONICAL_ALIAS, str(_BRIDGE_FILE))
        if spec is None or spec.loader is None:
            raise RuntimeError(f'Unable to locate Rust bridge module: {_BRIDGE_FILE}')
        loaded = importlib.util.module_from_spec(spec)
        sys.modules[_CANONICAL_ALIAS] = loaded
        try:
            spec.loader.exec_module(loaded)
        except Exception:
            sys.modules.pop(_CANONICAL_ALIAS, None)
            raise
        return loaded


def call(
    op: str,
    payload: dict[str, Any] | None = None,
    *,
    sanitize: bool = False,
    strict: bool = True,
) -> Any:
    """Forward one RPC operation to the shared `tofu-lib-tail-cli` daemon."""
    return get_bridge().call(op, payload, sanitize=sanitize, strict=strict)


def queue_drop(
    op: str,
    payload: dict[str, Any],
    generation: int | None = None,
) -> None:
    """Enqueue a lock-free handle drop on the shared `tofu-lib-tail-cli` daemon."""
    get_bridge().queue_drop(op, payload, generation)


def daemon_generation() -> int:
    """Return the monotonic daemon generation of the shared bridge."""
    return get_bridge().daemon_generation()
