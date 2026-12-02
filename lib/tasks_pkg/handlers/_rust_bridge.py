"""Shared fork-safe & GC-safe persistent bridge to `tofu-tasks-handlers-cli`.

The canonical implementation lives in leaf module
`lib.tasks_pkg.segments._rust_bridge` so importing lower layers (`segments`,
`manager`, `stream_handler`, `executor`, etc.) never triggers eager handler
registration in `lib.tasks_pkg.handlers.__init__`.

Binding `sys.modules[__name__]` to that exact module object guarantees a single
persistent daemon, single `_lock`, single `daemon_generation()`, and unified
monkeypatch surface whether imported via `lib.tasks_pkg.handlers._rust_bridge`
or `lib.tasks_pkg.segments._rust_bridge`.
"""

from __future__ import annotations

import sys

from lib.tasks_pkg.segments import _rust_bridge as _impl

sys.modules[__name__] = _impl
