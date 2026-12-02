"""Single source of truth for the install-tree runtime-state boundary (Rust-backed)."""
from __future__ import annotations

from collections import namedtuple
from pathlib import Path

from lib.agent_loop.agent_artifacts import GITIGNORE_PATTERN as _ARTIFACT_GITIGNORE
from lib.runtime._rust_bridge import call as _rust_call

_INSTALL_ROOT = str(Path(__file__).resolve().parent.parent.parent)


def install_root() -> str:
    """Return the source/bundle root containing ``lib/`` and ``server.py``."""
    return _INSTALL_ROOT


__all__ = [
    'INSTALL_STATE',
    'install_root',
    'RUNTIME_STATE_PREFIXES',
    'OVERLAY_SKIP_PREFIXES',
    'is_runtime_state',
    'is_overlay_skipped',
    'gitignore_lines',
]

RuntimeEntry = namedtuple('RuntimeEntry', 'prefix category tracked comment')

_REG = _rust_call('runtime.layout.registry')
INSTALL_STATE = tuple(RuntimeEntry(*entry) for entry in _REG['install_state'])
RUNTIME_STATE_PREFIXES = tuple(_REG['runtime_state_prefixes'])
_VCS_BUILD_PREFIXES = tuple(_REG['vcs_build_prefixes'])
OVERLAY_SKIP_PREFIXES = tuple(_REG['overlay_skip_prefixes'])


def is_runtime_state(rel: str) -> bool:
    """True if ``rel`` (install-root-relative) is mutable runtime/user state."""
    return bool(_rust_call('runtime.layout.is_runtime_state', {
        'rel': rel, 'prefixes': list(RUNTIME_STATE_PREFIXES),
    }))


def is_overlay_skipped(rel: str) -> bool:
    """True if ``rel`` must NOT be overwritten by a whole-tree overlay."""
    return bool(_rust_call('runtime.layout.is_overlay_skipped', {
        'rel': rel, 'prefixes': list(OVERLAY_SKIP_PREFIXES),
    }))


def gitignore_lines() -> list[str]:
    """Render the runtime-state block for a generated ``.gitignore``."""
    return list(_rust_call('runtime.layout.gitignore_lines', {
        'install_state': [[e.prefix, e.comment] for e in INSTALL_STATE],
        'artifact_gitignore': _ARTIFACT_GITIGNORE,
    }))
