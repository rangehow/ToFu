"""Value-driven tool repair for ``fetch_url`` calls naming local files (pure-Rust backed)."""

from __future__ import annotations

import os
from typing import Any, Mapping

from lib.tool_results import _rust_bridge as _bridge

LOCAL_FILE_TOOL_REDIRECT = 'local_file_tool_redirect'


def local_file_fetch_paths(fn_args: Mapping[str, Any]) -> list[str] | None:
    if not isinstance(fn_args, Mapping):
        return None
    res = _bridge.call(
        'tir_local_file_fetch_paths',
        {'fn_args': dict(fn_args), 'home_dir': os.path.expanduser('~')},
        sanitize=True,
        strict=False,
    )
    return list(res) if isinstance(res, list) else None


def redirect_local_file_fetch(
    fn_name: str,
    fn_args: Mapping[str, Any],
    *,
    read_files_admitted: bool,
) -> tuple[str, dict[str, Any], str] | None:
    if fn_name != 'fetch_url' or not read_files_admitted or not isinstance(fn_args, Mapping):
        return None
    res = _bridge.call(
        'tir_redirect_local_file_fetch',
        {
            'fn_name': fn_name,
            'fn_args': dict(fn_args),
            'read_files_admitted': bool(read_files_admitted),
            'home_dir': os.path.expanduser('~'),
        },
        sanitize=True,
        strict=False,
    )
    if not isinstance(res, list) or len(res) != 3:
        return None
    return str(res[0]), dict(res[1]), str(res[2])
