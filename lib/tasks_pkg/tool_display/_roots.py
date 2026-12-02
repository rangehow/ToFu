"""Workspace-root name resolution for filesystem tool-call display pills (Rust-backed)."""

import os

from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)

_FS_TOOLS_FOR_ROOT_PILL = frozenset({
    'read_files', 'inspect_image', 'inspect_video', 'list_dir', 'search_files',
    'grep_search', 'find_files',
    'write_file', 'edit_file', 'apply_diff', 'apply_diffs',
    'insert_content', 'insert_contents',
    'run_command',
})


def _split_rootname_prefix(path_str):
    if not path_str or not isinstance(path_str, str):
        return '', path_str or ''
    head, rest = _rust_bridge.call(
        'tool_display.split_rootname_prefix', {'path_str': path_str}, sanitize=True
    )
    return head, rest


def _extract_first_path_arg(fn_name, fn_args):
    if not isinstance(fn_args, dict):
        return ''
    return str(
        _rust_bridge.call(
            'tool_display.extract_first_path_arg',
            {'fn_name': fn_name, 'fn_args': fn_args},
            sanitize=True,
        )
    )


def _safe_abspath(path: str) -> str:
    if not path:
        return ''
    try:
        return os.path.abspath(os.path.expanduser(path))
    except (OSError, ValueError) as e:
        logger.debug('[ToolDisplay] abspath(%r) failed: %s', path, e)
        return path


def _resolve_tool_root_name(fn_name, fn_args, conv_id=None):
    """Determine the workspace-root name a filesystem tool call targets."""
    if fn_name not in _FS_TOOLS_FOR_ROOT_PILL:
        return ''
    try:
        from lib.project_mod.config import (
            _conv_primary,
            _conv_roots,
            _lock,
            _roots,
            _state,
        )
    except Exception as e:
        logger.debug('[ToolDisplay] root-name lookup unavailable: %s', e)
        return ''

    with _lock:
        conv_map = _conv_roots.get(conv_id) if conv_id else None
        global_count = len(_roots)
        conv_count = len(conv_map) if conv_map else 0
        if max(global_count, conv_count) <= 1:
            return ''
        registry = conv_map if (conv_map and conv_count > 1) else _roots
        registry_items = [
            [rn, _safe_abspath(rs.get('path', '')) if rs.get('path') else '']
            for rn, rs in registry.items()
        ]
        primary_path = (_conv_primary.get(conv_id, '') or '') if conv_id else ''
        if not primary_path:
            primary_path = _state.get('path') or ''

    raw_path = _extract_first_path_arg(fn_name, fn_args)
    abs_raw_path = ''
    if raw_path and (raw_path.startswith('/') or raw_path.startswith('~') or os.path.isabs(raw_path)):
        try:
            abs_raw_path = os.path.abspath(os.path.expanduser(raw_path))
        except (OSError, ValueError) as e:
            logger.debug('[ToolDisplay] abspath(%r) failed: %s', raw_path, e)
    abs_primary = _safe_abspath(primary_path) if primary_path else ''
    return str(
        _rust_bridge.call(
            'tool_display.resolve_tool_root_name',
            {
                'fn_name': fn_name,
                'fn_args': fn_args if isinstance(fn_args, dict) else {},
                'registry_items': registry_items,
                'abs_raw_path': abs_raw_path,
                'abs_primary': abs_primary,
            },
            sanitize=True,
        )
    )
