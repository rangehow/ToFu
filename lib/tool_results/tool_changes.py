"""lib/tool_results/tool_changes.py — Extract file-change list from a tool-rounds blob (pure-Rust backed)."""

from __future__ import annotations

from dataclasses import dataclass
from typing import Iterable, List

from lib.tool_results import _rust_bridge as _bridge


@dataclass
class FileChange:
    path: str
    action: str
    ok: bool = True
    count: int = 1
    pending: bool = False
    root: str = ''

    def to_dict(self) -> dict:
        return {
            'path': self.path,
            'action': self.action,
            'ok': self.ok,
            'count': self.count,
            'pending': self.pending,
            'root': self.root,
        }


def _split_root(raw_path: object) -> tuple[str, str]:
    if not raw_path or not isinstance(raw_path, str):
        return '', ''
    pair = _bridge.call('tr_split_root', {'raw_path': raw_path})
    return str(pair[0]), str(pair[1])


def extract_file_changes_dicts(tool_rounds: Iterable[dict]) -> List[dict]:
    """Walk a list of tool rounds and return the deduplicated file-change dicts."""
    if not tool_rounds:
        return []
    return list(
        _bridge.call(
            'tr_extract_file_changes',
            {'tool_rounds': list(tool_rounds)},
            sanitize=True,
            strict=False,
        )
    )


def extract_file_changes(tool_rounds: Iterable[dict]) -> List[FileChange]:
    """Walk a list of tool rounds and return the deduplicated file-change list."""
    return [FileChange(**row) for row in extract_file_changes_dicts(tool_rounds)]


__all__ = ['FileChange', 'extract_file_changes', 'extract_file_changes_dicts']
