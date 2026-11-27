"""Which tofu-search tree the serving process should import from.

The server keeps a dev fallback that prefers the monorepo member at
``packages/tofu-search``. That directory exists in every checkout, including a
production install, so an unconditional preference shadows the installed
distribution: the member carries no ``_native.abi3.so`` (it is build output),
and ``_native_kernels`` then keeps Python without any signal. The fallback is
therefore used only when ``tofu_search`` is not importable at all, or when the
operator names a tree explicitly through ``TOFU_SEARCH_PATH``.

Entry points: ``search_source_path``.
Dependencies: standard library only.
"""
from __future__ import annotations

import importlib.util
import os


def _installed() -> bool:
    try:
        return importlib.util.find_spec('tofu_search') is not None
    except (ImportError, ValueError, AttributeError):
        return False


def search_source_path(
    project_dir: str, *, explicit: str = '', installed: bool | None = None,
) -> str:
    """The member source root to prepend, or ``''`` to use the installation.

    ``explicit`` is ``TOFU_SEARCH_PATH``: an operator-named tree always wins.
    ``installed`` exists for tests; production probes the import system without
    importing ``tofu_search``.
    """
    selected = (explicit or '').strip()
    if selected:
        return selected
    candidate = os.path.join(project_dir, 'packages', 'tofu-search')
    if not os.path.isdir(candidate):
        return ''
    if (installed if installed is not None else _installed()):
        return ''
    return candidate
