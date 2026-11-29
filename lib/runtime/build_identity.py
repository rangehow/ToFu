"""Identity of the source revision a frozen desktop bundle was built from.

VERSION alone cannot distinguish two installers carrying the same release
number: the 0.19.3 Windows package that crashed at startup and a rebuilt 0.19.3
package containing the fix both report ``version: 0.19.3``. The copyable
diagnostics bundle therefore also prints the commit recorded when PyInstaller
ran.

The revision is baked into the bundle as ``BUILD_REVISION`` (tofu.spec adds it
to the data files). A source checkout has no bundled marker, so it falls back to
``git rev-parse HEAD``. ``TOFU_BUILD_REVISION`` lets a builder state the commit
explicitly for a snapshot that no longer carries ``.git``.
"""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path

_MAX_REVISION_CHARS = 64


def _clean(value: object) -> str:
    text = str(value or '').strip()
    if not text or len(text) > _MAX_REVISION_CHARS:
        return ''
    return text


def _bundled_revision() -> str:
    base = getattr(sys, '_MEIPASS', '') or ''
    if not isinstance(base, str) or not base:
        return ''
    try:
        return _clean((Path(base) / 'BUILD_REVISION').read_text(
            encoding='utf-8'))
    except OSError:
        return ''


def _checkout_revision() -> str:
    root = Path(__file__).resolve().parent.parent
    try:
        completed = subprocess.run(
            ['git', '-C', str(root), 'rev-parse', 'HEAD'],
            capture_output=True, text=True, timeout=10)
    except (OSError, subprocess.SubprocessError):
        return ''
    if completed.returncode != 0:
        return ''
    return _clean(completed.stdout)


def write_build_revision(root: str, revision: str) -> str:
    """Write the marker a frozen bundle carries for :func:`build_revision`."""
    path = os.path.join(root, 'BUILD_REVISION')
    with open(path, 'w', encoding='utf-8') as target:
        target.write(_clean(revision) + '\n')
    return path


def build_revision() -> str:
    """The commit the running code was built from, or '' when unknown.

    Precedence is deliberate: a bundled marker is what the user actually
    installed and must win over any process environment a launcher happened to
    inherit. The environment is the builder's input for a ``.git``-less
    snapshot, and the checkout probe covers running from source.
    """
    bundled = _bundled_revision()
    if bundled:
        return bundled
    declared = _clean(os.environ.get('TOFU_BUILD_REVISION'))
    if declared:
        return declared
    return _checkout_revision()


__all__ = ['build_revision', 'write_build_revision']
