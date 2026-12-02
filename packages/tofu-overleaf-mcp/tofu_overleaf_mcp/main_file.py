"""Recover the compiler's root input from its own complete immutable TeX log."""
from __future__ import annotations

import io

from .contract import _export_rpc


def compiled_main_file(log) -> str:
    stream = io.BytesIO(log) if isinstance(log, bytes) else log
    candidate = None
    for raw_line in iter(stream.readline, b''):
        if raw_line.startswith(b'**') and raw_line.rstrip(b'\r\n') != b'**':
            candidate = raw_line.decode('utf-8', 'replace')
            break
    return _export_rpc('overleaf_mcp.compiled_main_file', {'line': candidate})
