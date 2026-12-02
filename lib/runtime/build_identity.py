"""Identity of the source revision a frozen desktop bundle was built from."""
from __future__ import annotations

import os
from pathlib import Path
import sys

from lib.runtime._rust_bridge import call as _rust_call


def _checkout_revision() -> str:
    root = str(Path(__file__).resolve().parent.parent)
    return str(_rust_call('runtime.build_identity.checkout_revision', {'root': root}))


def write_build_revision(root: str, revision: str) -> str:
    """Write the marker a frozen bundle carries for :func:`build_revision`."""
    return str(_rust_call('runtime.build_identity.write_revision', {
        'root': os.fspath(root), 'revision': str(revision or ''),
    }))


def build_revision() -> str:
    """The commit the running code was built from, or '' when unknown."""
    base = getattr(sys, '_MEIPASS', '') or ''
    res = _rust_call('runtime.build_identity.resolve_precedence', {
        'meipass': base if isinstance(base, str) else '',
        'env_revision': os.environ.get('TOFU_BUILD_REVISION') or '',
    })
    if res['needs_checkout']:
        return _checkout_revision()
    return str(res['revision'])


__all__ = ['build_revision', 'write_build_revision']
