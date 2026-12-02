"""Keep shell diagnostics usable while a selected project Python is unavailable.

Entry point block_unavailable_python modifies only the explicit child mapping.
Failing launchers live in the reconstructible tool cache, never the project venv.
"""
from __future__ import annotations

import os

from lib.project_mod import _rust_bridge


def block_unavailable_python(environment: dict[str, str], *, cache_root: str) -> None:
    """Shadow Python/pip PATH names so an incomplete venv cannot fall through (Rust)."""
    environment['PATH'] = _rust_bridge.call('pu_block_unavailable_python', {
        'path_env': environment.get('PATH', os.defpath),
        'cache_root': str(cache_root),
        'is_nt': os.name == 'nt',
    })
