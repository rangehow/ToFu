# HOT_PATH
"""Tool execution — unified dispatch for all tool types + tool summary generation.

──────────────────────────────────────────────────────────────────────────
This module is a **facade-preserving package** (split from the original
~729-line ``executor.py``). Every public and private symbol is re-exported
here so all existing ``from lib.tasks_pkg.executor import X`` call sites keep
working byte-identically — the import path is UNCHANGED.

Implementations live in:

  * ``._registry``    — ``ToolRegistry`` (kept WHOLE) + the ``tool_registry``
    module-level singleton
  * ``._finalize``    — ``_finalize_tool_round`` / ``_build_simple_meta``
    (MONKEYPATCH TARGETS: patched via the handlers.misc facade + tests)
  * ``._summary``     — ``_generate_tool_summary`` / ``_prefetch_user_urls``
  * ``._execute``     — ``_execute_tool_one`` (the single-tool dispatch entry)
  * ``._admission_wait`` — workspace-lease admission-wait observer (task events)

MODULE-LEVEL SIDE EFFECTS (preserved from the original, at the END of this
file, AFTER all symbols are bound so handler registration can import them):
  1. ``import lib.tasks_pkg.handlers`` — triggers @tool_registry registration.
  2. ``sync_spec_handlers(tool_registry)`` — binds ToolSpec-attached handlers.
  3. ``install_admission_wait_observer()`` — binds the workspace-lease wait
     port to task events before any tool can execute.
"""

from __future__ import annotations

from lib.log import get_logger

logger = get_logger(__name__)

# ── Re-export for tool_dispatch / tool_display (kept as a facade symbol) ──
from lib.swarm.tools import SWARM_TOOL_NAMES  # noqa: E402,F401

# ── ToolRegistry class + module-level singleton (._registry) ──────────
from lib.tasks_pkg.executor._registry import (  # noqa: E402,F401
    ToolRegistry,
    tool_registry,
)

# ── Shared finalization / meta helpers (._finalize) — MONKEYPATCH TARGETS ──
from lib.tasks_pkg.executor._finalize import (  # noqa: E402,F401
    _build_simple_meta,
    _finalize_tool_round,
)

# ── Tool summary + user-URL prefetch (._summary) ──────────────────────
from lib.tasks_pkg.executor._summary import (  # noqa: E402,F401
    _generate_tool_summary,
    _prefetch_user_urls,
)

import lib.tasks_pkg.handlers  # noqa: F401, E402 — triggers all handler registrations

try:
    from lib.tools.registry import sync_spec_handlers as _sync_spec_handlers
    _n_synced = _sync_spec_handlers(tool_registry)
    if _n_synced:
        logger.info('[Executor] synced %d ToolSpec-attached handler(s) into '
                    'tool_registry', _n_synced)
except Exception as _sync_err:
    logger.error('[Executor] ToolSpec handler sync failed: %s', _sync_err,
                 exc_info=True)

from lib.tasks_pkg.executor._admission_wait import (  # noqa: E402
    install_admission_wait_observer as _install_admission_wait_observer,
)
_install_admission_wait_observer()

from lib.tasks_pkg.executor._execute import (  # noqa: E402,F401
    _execute_tool_one,
)

__all__ = [
    # registry
    'ToolRegistry',
    'tool_registry',
    # finalization / meta helpers (monkeypatch targets)
    '_finalize_tool_round',
    '_build_simple_meta',
    # summary + prefetch
    '_generate_tool_summary',
    '_prefetch_user_urls',
    # single-tool dispatch entry
    '_execute_tool_one',
    # re-exported for tool_dispatch / tool_display
    'SWARM_TOOL_NAMES',
]
