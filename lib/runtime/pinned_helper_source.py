"""Spawn helper scripts from the source their caller loaded, never the live checkout."""
from __future__ import annotations

import os
import tempfile

from lib.runtime._rust_bridge import call as _rust_call


class PinnedHelperSource:
    """One self-contained helper script, as read when its caller was imported."""

    def __init__(self, path: str | os.PathLike[str]) -> None:
        loaded = _rust_call('runtime.pinned_helper.load', {'path': os.fspath(path)})
        self.name: str = loaded['name']
        self._digest: str = loaded.get('digest', '') if loaded['ok'] else ''
        self._source_b64: str = loaded.get('source_b64', '') if loaded['ok'] else ''
        self._unavailable: str = '' if loaded['ok'] else loaded['error']

    def path(self) -> str:
        if not self._digest:
            raise OSError(f'Helper source {self.name} was unavailable when its '
                          f'caller was imported ({self._unavailable})')
        payload = {'temp_dir': tempfile.gettempdir(), 'name': self.name, 'digest': self._digest,
                   'uid': os.getuid() if hasattr(os, 'getuid') else None}
        res = _rust_call('runtime.pinned_helper.materialize', payload)
        if res.get('missing_cache'):
            res = _rust_call('runtime.pinned_helper.materialize', {**payload, 'source_b64': self._source_b64})
        return str(res['path'])
