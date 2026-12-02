"""Thin delegator reusing `lib.project_mod._rust_bridge` and its single
persistent pure-Rust `tofu-project-cli` daemon process (zero duplicate daemon,
zero new environment variables, fail-closed `RuntimeError`)."""

from __future__ import annotations

from lib.project_mod import _rust_bridge as _project_bridge

bridge = _project_bridge
daemon_generation = _project_bridge.daemon_generation
resolve_cli_bin = _project_bridge.resolve_cli_bin
sanitize_json = _project_bridge.sanitize_json
set_cli_bin = _project_bridge.set_cli_bin


def call(op, payload=None, *, sanitize: bool = False, strict: bool = False):
    """Route dispatch operations through `lib.project_mod._rust_bridge.call`."""
    if not sanitize and not strict:
        return _project_bridge.call(op, payload)
    return _project_bridge.call(op, payload, sanitize=sanitize, strict=strict)


__all__ = [
    'bridge',
    'call',
    'daemon_generation',
    'resolve_cli_bin',
    'sanitize_json',
    'set_cli_bin',
]
