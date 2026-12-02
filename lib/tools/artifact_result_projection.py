"""Model-only native artifact pages: declared omission, never domain filtering (pure-Rust backed)."""
from __future__ import annotations

from lib.tools import _rust_bridge as _bridge


def project_artifact_result(tool_name: str, text: str) -> str | None:
    """Recognize a native page/indexed batch; retain unsupported/error-only text."""
    if not isinstance(tool_name, str) or not isinstance(text, str):
        return None
    res = _bridge.call('project_artifact_result', {'tool_name': tool_name, 'text': text})
    return str(res) if res is not None else None
