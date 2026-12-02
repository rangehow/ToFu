"""Project tool implementations — dispatch façade.

Individual tool groups have been extracted into sibling modules:
  read_tools.py   — list_dir, read_file, read_files, grep, find_files
  write_tools.py  — write_file, apply_diff, apply_diffs, _find_closest_match
  run_command.py  — run_command + its command-execution machinery
                    (_clean_command_output, destructive-guards, snapshots, …)

This file retains:
  - browse_directory
  - Tool dispatch (execute_tool, project_tool_display)
  - Re-exports of all symbols from read_tools / write_tools / run_command
    plus _resolve_base from path_resolution, for backward compat
"""
import os
import shutil
import time

from lib.log import audit_log, get_logger
from lib.project_mod.command_log import command_log_fields
from lib.project_mod.config import (
    CODE_EXTENSIONS,
)
from lib.project_mod.scanner import (
    _fmt_size,
)
from lib.tools.execution_timing import timing_phase

logger = get_logger(__name__)

# Folder-picker metadata is cosmetic (code badge + approximate child count),
# but the repository can live on FUSE.  Never turn one shallow browse into
# ``number_of_children × 100`` network metadata reads.  The current directory,
# nested details, and response size each have an explicit hard ceiling.
_PROJECT_BROWSE_MAX_ENTRIES = 1024
_PROJECT_BROWSE_MAX_DIRS = 512
_PROJECT_BROWSE_RESPONSE_BYTES = 96 * 1024
# Initial navigation performs exactly one ``scandir``. Child counts/code badges
# are cosmetic and a single nested FUSE lookup can otherwise hold the whole
# modal open. The implementation remains available behind these internal
# budgets for targeted tests/future progressive enrichment, but zero is the
# latency-safe product default.
_PROJECT_BROWSE_DETAIL_DIRS = 0
_PROJECT_BROWSE_DETAIL_ENTRIES = 0

# ── Re-export from run_command (backward compat) ──
from lib.project_mod.run_command import (  # noqa: E402,F401
    _clean_command_output,
    _collect_descendants,
    _diff_snapshots,
    _extract_device_ids,
    _extract_progress_label,
    _extract_progress_pct,
    _extract_write_targets,
    _filter_changes_by_targets,
    _format_cuda_device_range,
    _format_run_output,
    _get_cmd_env,
    _has_unquoted_shell_metachars,
    _is_any_child_reading_stdin,
    _is_catastrophic_delete,
    _is_destructive_command,
    _kill_process_tree,
    _line_fingerprint,
    _maybe_harden_grep_command,
    _maybe_wrap_rm_with_trash,
    parse_safe_directory_listing_command,
    parse_safe_file_find_command,
    _record_run_command_changes,
    _run_command_interactive,
    _run_command_simple,
    _safe_on_chunk,
    _snapshot_project_files,
    _snapshot_scope_rel_targets,
    _snapshot_targets,
    _split_pipeline,
    _with_command_execution_source,
    tool_run_command,
)

# ── Re-export from read_tools (backward compat) ──
from lib.project_mod.read_tools import (  # noqa: E402,F401
    _extract_symbols,
    _normalize_line_range,
    _python_grep,
    tool_find_files,
    tool_find_files_batch,
    tool_grep,
    tool_grep_batch,
    tool_inspect_image,
    tool_inspect_video,
    tool_list_dir,
    tool_read_files,
)

# ── Re-export from write_tools (backward compat) ──
from lib.project_mod.write_tools import (  # noqa: E402,F401
    _apply_one_diff,
    _fail_tag,
    _find_closest_match,
    _resolve_write_path,
    tool_apply_diff,
    tool_apply_diffs,
    tool_edit_file,
    tool_write_file,
)

# ── Re-export from path_resolution (backward compat) ──
from lib.project_mod.path_resolution import _resolve_base  # noqa: E402,F401


# ═══════════════════════════════════════════════════════
#  Directory Browser — NEW
# ═══════════════════════════════════════════════════════

def browse_directory(path_str=None, show_hidden=False):
    """List one directory with bounded, best-effort child metadata (Rust)."""
    from lib.project_mod import _rust_bridge
    if not path_str or path_str == '~':
        path_str = os.path.expanduser('~')
    abs_path = os.path.abspath(os.path.expanduser(path_str))
    if not os.path.isdir(abs_path):
        return {'error': f'Not a directory: {abs_path}', 'path': abs_path}
    raw_entries, hit_limit = [], False
    try:
        with os.scandir(abs_path) as entries:
            for entry in entries:
                if len(raw_entries) >= _PROJECT_BROWSE_MAX_ENTRIES:
                    hit_limit = True
                    break
                try:
                    is_dir = entry.is_dir(follow_symlinks=False)
                    is_file = False if is_dir else entry.is_file(follow_symlinks=False)
                    raw_entries.append({
                        'name': entry.name, 'path': entry.path,
                        'is_dir': is_dir, 'is_file': is_file,
                    })
                except (PermissionError, OSError):
                    continue
    except (PermissionError, OSError):
        return {'error': f'Unable to browse: {abs_path}', 'path': abs_path}
    plan = _rust_bridge.call('tl_browse_filter_entries', {
        'abs_path': abs_path, 'entries': raw_entries, 'initial_truncated': hit_limit,
        'show_hidden': bool(show_hidden), 'max_entries': _PROJECT_BROWSE_MAX_ENTRIES,
        'max_dirs': _PROJECT_BROWSE_MAX_DIRS,
        'response_bytes_limit': _PROJECT_BROWSE_RESPONSE_BYTES,
        'detail_dirs': _PROJECT_BROWSE_DETAIL_DIRS,
    })
    child_scans, detail_left = {}, _PROJECT_BROWSE_DETAIL_ENTRIES
    for child_path in plan['detail_targets']:
        if detail_left <= 0:
            break
        names, deferred, per_limit = [], False, min(101, detail_left)
        try:
            with os.scandir(child_path) as children:
                for child in children:
                    if len(names) >= per_limit:
                        deferred = True
                        break
                    names.append(child.name)
        except (PermissionError, OSError):
            deferred = True
        detail_left -= len(names)
        child_scans[child_path] = {'names': names, 'deferred': deferred}
    return _rust_bridge.call('tl_browse_finalize', {
        'abs_path': abs_path, 'dirs': plan['dirs'], 'child_scans': child_scans,
        'files_count': plan['filesCount'], 'show_hidden': bool(show_hidden),
        'truncated': plan['truncated'], 'scanned_entries': plan['scannedEntries'],
        'code_exts': sorted(CODE_EXTENSIONS),
    })


def create_directory(parent_str, name):
    """Create a new sub-directory under *parent_str* for the folder browser UI (Rust)."""
    from lib.project_mod import _rust_bridge
    from lib.project_mod.write_tools import _is_forbidden_create_path

    if not parent_str:
        return {'error': 'No parent directory provided'}
    abs_parent = os.path.abspath(os.path.expanduser(parent_str))
    clean = (name or '').strip()
    is_forbidden = bool(clean and _is_forbidden_create_path(os.path.join(abs_parent, clean)))
    res = _rust_bridge.call('tl_create_directory', {
        'abs_parent': abs_parent, 'name': clean, 'is_forbidden': is_forbidden,
    })
    if res.get('ok'):
        audit_log('project_folder_create', path=res['path'])
        logger.info('[Tools] create_directory: %s', res['path'])
        return res
    res.pop('perm', None)
    return res


def delete_directory(path_str):
    """Move a directory to the recoverable trash bin for the folder browser UI (Rust)."""
    from lib.agent_loop.agent_artifacts import TRASH_DIR
    from lib.project_mod import _rust_bridge
    from lib.project_mod.config import get_roots
    from lib.project_mod.write_tools import _is_forbidden_create_path

    if not path_str:
        return {'error': 'No path provided'}
    abs_path = os.path.abspath(os.path.expanduser(path_str))
    try:
        root_paths = sorted({os.path.realpath(rs['path']) for rs in get_roots().values()})
    except Exception as e:
        logger.debug('[Tools] delete_directory root snapshot failed: %s', e)
        root_paths = []
    res = _rust_bridge.call('tl_delete_directory', {
        'abs_path': abs_path,
        'is_forbidden': bool(_is_forbidden_create_path(abs_path)),
        'active_roots': root_paths,
        'trash_dir': TRASH_DIR,
        'now_ms': int(time.time() * 1000),
    })
    if res.get('needs_move'):
        try:
            shutil.move(abs_path, res['dest'])
            res = {'ok': True, 'path': abs_path, 'trashed': res['dest'], 'parent': res['parent']}
        except PermissionError:
            return {'error': f'Permission denied: {abs_path}'}
        except OSError as e:
            return {'error': f'Cannot delete folder: {e}'}
    if res.get('ok'):
        audit_log('project_folder_delete', path=abs_path, trashed=res['trashed'])
        logger.info('[Tools] delete_directory: %s → %s', abs_path, res['trashed'])
        return res
    res.pop('perm', None)
    return res


# ═══════════════════════════════════════════════════════
#  Tool Dispatch
# ═══════════════════════════════════════════════════════

def _edits_not_array_msg(tool_name, edits, shape):
    """Actionable error when a batch tool's ``edits`` isn't a JSON array (Rust)."""
    from lib.project_mod import _rust_bridge
    return _rust_bridge.call('tl_edits_not_array_msg', {
        'tool_name': tool_name, 'is_str': isinstance(edits, str), 'shape': shape,
    })


# ══════════════════════════════════════════════════════════
#  execute_tool — per-tool handlers + dispatch registry
# ══════════════════════════════════════════════════════════
# Each handler: _exec_<tool>(fn_args, base_path, conv_id, task_id, kwargs).
# Wired into _EXEC_HANDLERS; execute_tool is a thin dispatcher.


def _exec_list_dir(fn_args, base_path, conv_id, task_id, kwargs):
    bp, rp = _resolve_base(base_path, fn_args.get('path', '.'), conv_id=conv_id)
    return tool_list_dir(bp, rp)


def _exec_read_files(fn_args, base_path, conv_id, task_id, kwargs):
    from lib.project_mod.config import UnknownWorkspaceRootError
    result_projection_items = kwargs.get('result_projection_items')

    def _rb(bp_arg, rp_arg):
        with timing_phase('path_resolution'):
            return _resolve_base(bp_arg, rp_arg, conv_id=conv_id)

    from lib.project_mod import _rust_bridge
    prepared = _rust_bridge.call('tl_prepare_read_files_args', {'fn_args': fn_args}, sanitize=True)
    if prepared['kind'] == 'not_list':
        return prepared['error']
    if prepared.get('wrapped_flat'):
        logger.info('[Tools] read_files: auto-wrapped flat args into reads array '
                    '(path=%s) — model likely missing "reads" wrapper',
                    prepared.get('flat_path_preview', ''))
    for n in prepared.get('recovered_counts') or ():
        logger.warning('[Tools] read_files: recovered stringified reads '
                       'array from scalar path (%d spec(s)) — model '
                       'serialized the array into "path"', n)
    reads = prepared['reads']
    # Resolve multi-root 'rootname:path' and normalise bare-string specs.
    # Each spec gets a '_base' key so tool_read_files can use the correct
    # base per file (important for multi-root workspaces).
    resolved, invalid_specs = [], []
    for item in _rust_bridge.call('tl_classify_read_specs', {'reads': reads}, sanitize=True):
        i, kind = item['index'], item['kind']
        if kind in ('dict', 'str'):
            try:
                bp2, rp2 = _rb(base_path, item['path'])
            except UnknownWorkspaceRootError as error:
                entry = {'path': item['path'], '_path_error': str(error)}
                if kind == 'dict':
                    entry.update(start_line=item['start_line'], end_line=item['end_line'])
                resolved.append(entry)
                continue
            entry = {'path': rp2, '_base': bp2, '_display_path': str(item['path'])}
            if kind == 'dict':
                entry.update(start_line=item['start_line'], end_line=item['end_line'])
            else:
                logger.debug('[Tools] read_files: normalised bare string spec %r → dict', item['preview'])
            resolved.append(entry)
        else:
            spec = reads[i]
            invalid_specs.append((i, type(spec).__name__, str(spec)[:120]))
            logger.warning('[Tools] read_files: invalid spec at index %d type=%s val=%r',
                           i, type(spec).__name__, str(spec)[:120])
            resolved.append({'path': f'<invalid read item {i + 1}>',
                             '_path_error': f'Invalid read_files item: {type(spec).__name__} {str(spec)[:120]!r}.'})
    # If ALL specs were invalid, retain their receipts and return a clear error.
    if invalid_specs and len(invalid_specs) == len(resolved):
        tool_read_files(base_path, resolved, result_items=result_projection_items)
        return _rust_bridge.call('tl_format_read_files_invalid', {
            'invalid_specs': [{'index': i, 'type': t, 'repr': repr(v)} for i, t, v in invalid_specs],
            'all_invalid': True,
        })
    capture = kwargs.get('file_source_capture')
    from lib.project_mod.config import get_conv_roots
    source_roots = tuple(os.path.abspath(state['path']) for state in
                         get_conv_roots(conv_id).values()) if conv_id else ()
    result = tool_read_files(
        base_path, resolved, result_items=result_projection_items,
        task=kwargs.get('task'), source_capture=capture, source_roots=source_roots,
        read_observations=kwargs.get('read_observations'))
    if fn_args.get('bind_sources') is True and isinstance(result, str):
        result += ('\n[Source binding coverage: only reads carrying a File source descriptor '
                   'are bound. Attachments, converters, binary files, unverified roots and '
                   'reads without a durable task cannot issue file sources.]')
    if invalid_specs:
        warn = _rust_bridge.call('tl_format_read_files_invalid', {
            'invalid_specs': [{'index': i, 'type': t, 'repr': repr(v)} for i, t, v in invalid_specs],
            'all_invalid': False,
        })
        if isinstance(result, str):
            return warn + result
        if isinstance(result, dict):
            return {**result, '_text_content': warn + result.get('_text_content', '')}
    return result


def _exec_inspect_image(fn_args, base_path, conv_id, task_id, kwargs):
    def _rb(bp_arg, rp_arg):
        return _resolve_base(bp_arg, rp_arg, conv_id=conv_id)

    raw_path = fn_args.get('path')
    if not raw_path or not isinstance(raw_path, str):
        return ('Error: inspect_image requires a "path" string pointing to '
                'an image file, or an attachment reference (e.g. /api/images/<file>).')

    # ── Uploaded-attachment reference: resolve via the centralized resolver ──
    # A chat-uploaded image has no filesystem path — it is referenced by
    # /api/images/<f> (or a data:/http(s) ref). Pass the raw ref straight
    # through (do NOT run it through project-root resolution, which would
    # mangle it into a bogus path) plus the task's messages so text refs can
    # be located.
    from lib.attachments import is_attachment_ref
    if is_attachment_ref(raw_path):
        task = kwargs.get('task') or {}
        messages = task.get('messages') if isinstance(task, dict) else None
        return tool_inspect_image(
            base_path, raw_path,
            crop=fn_args.get('crop'),
            rotate=fn_args.get('rotate', 0),
            zoom=fn_args.get('zoom'),
            grid=bool(fn_args.get('grid', False)),
            messages=messages,
            user_id=task.get('_userId') if isinstance(task, dict) else None,
        )

    bp, rp = _rb(base_path, raw_path)
    return tool_inspect_image(
        bp, rp,
        crop=fn_args.get('crop'),
        rotate=fn_args.get('rotate', 0),
        zoom=fn_args.get('zoom'),
        grid=bool(fn_args.get('grid', False)),
    )


def _exec_inspect_video(fn_args, base_path, conv_id, task_id, kwargs):
    task = kwargs.get('task') if isinstance(kwargs.get('task'), dict) else {}
    raw_path = fn_args.get('path')
    # Chat video refs (att_media_<id>) bypass project-root resolution like
    # inspect_image's /api/images/ refs; the owner scope resolves them.
    from lib.attachments import is_attachment_ref
    if isinstance(raw_path, str) and raw_path and not is_attachment_ref(raw_path):
        base_path, raw_path = _resolve_base(base_path, raw_path, conv_id=conv_id)
    return tool_inspect_video(
        base_path, raw_path,
        start=fn_args.get('start'),
        end=fn_args.get('end'),
        messages=task.get('messages'),
        user_id=task.get('_userId'),
        model=str(task.get('model') or ''),
    )


def _resolve_batch_groups(searches, base_path, conv_id):
    from lib.project_mod import _rust_bridge
    resolved = []
    for spec in searches:
        if not isinstance(spec, dict):
            continue
        sp = spec.get('path')
        if sp:
            with timing_phase('path_resolution'):
                bp2, rp2 = _resolve_base(base_path, sp, conv_id=conv_id)
            resolved.append(dict(spec, path=rp2, _base=bp2))
        else:
            resolved.append(dict(spec, _base=base_path))
    return _rust_bridge.call('tl_group_batch_specs', {
        'specs': resolved, 'default_base': base_path,
    }, sanitize=True)


def _exec_search_files(fn_args, base_path, conv_id, task_id, kwargs):
    task = kwargs.get('task') or {}
    owner_user_id = task.get('_userId') if isinstance(task, dict) else None
    searches = fn_args.get('searches')
    if searches and isinstance(searches, list):
        return '\n\n'.join(
            tool_grep_batch(g['base'], g['specs'], owner_user_id=owner_user_id)
            for g in _resolve_batch_groups(searches, base_path, conv_id)
        )
    search_path, bp = fn_args.get('path'), base_path
    if search_path:
        with timing_phase('path_resolution'):
            bp, search_path = _resolve_base(base_path, search_path, conv_id=conv_id)
    return tool_grep(bp, fn_args.get('pattern', ''), search_path, fn_args.get('include'),
                     fn_args.get('context_lines'), max_results=fn_args.get('max_results'),
                     count_only=bool(fn_args.get('count_only', False)),
                     owner_user_id=owner_user_id, from_line=fn_args.get('from_line'))


def _exec_find_files(fn_args, base_path, conv_id, task_id, kwargs):
    searches = fn_args.get('searches')
    if searches and isinstance(searches, list):
        return '\n\n'.join(
            tool_find_files_batch(g['base'], g['specs'])
            for g in _resolve_batch_groups(searches, base_path, conv_id)
        )
    search_path, bp = fn_args.get('path'), base_path
    if search_path:
        with timing_phase('path_resolution'):
            bp, search_path = _resolve_base(base_path, search_path, conv_id=conv_id)
    return tool_find_files(bp, fn_args.get('pattern', ''), search_path,
                           max_results=fn_args.get('max_results'))
# Write tools — pass conv_id + task_id for per-round undo


def _exec_write_file(fn_args, base_path, conv_id, task_id, kwargs):
    def _rb(bp_arg, rp_arg):
        return _resolve_base(bp_arg, rp_arg, conv_id=conv_id)

    try:
        bp, rp = _rb(base_path, fn_args.get('path', ''))
    except ValueError as _rve:
        logger.debug('[tools] execute_tool caught %s: %s', type(_rve).__name__, _rve)
        # Keep the 'Write failed' prefix — _read_gate._result_indicates_success
        # and tools/meta.py pattern-match it to tell failure from success.
        return f"Write failed: {_rve}"
    content = fn_args.get('content')
    if not isinstance(content, str):
        # Writing '' for a missing body would silently empty the file.
        return ('Write failed: content is required (the complete file text, '
                'or the bytes to append; an empty string creates an empty file).')
    result = tool_write_file(bp, rp,
                             content,
                             fn_args.get('description', ''),
                             conv_id=conv_id, task_id=task_id,
                             append=bool(fn_args.get('append')))
    from lib.project_mod import _rust_bridge
    from lib.project_mod.config import get_conv_roots
    roots = get_conv_roots(conv_id) if (conv_id and result.get('ok') and result.get('absolutePath')) else {}
    return _rust_bridge.call('tl_format_write_file_result', {
        'result': result,
        'conv_roots': {k: {'path': str(v.get('path', ''))} for k, v in roots.items() if isinstance(v, dict)},
    }, sanitize=True)


def _exec_apply_diff(fn_args, base_path, conv_id, task_id, kwargs):
    def _rb(bp_arg, rp_arg):
        return _resolve_base(bp_arg, rp_arg, conv_id=conv_id)

    try:
        bp, rp = _rb(base_path, fn_args.get('path', ''))
    except ValueError as _rve:
        logger.debug('[tools] execute_tool caught %s: %s', type(_rve).__name__, _rve)
        return f"Diff failed [path-invalid]: {_rve}"
    result = tool_apply_diff(bp, rp,
                             fn_args.get('search', ''),
                             fn_args.get('replace', ''),
                             fn_args.get('description', ''),
                             conv_id=conv_id, task_id=task_id,
                             replace_all=bool(fn_args.get('replace_all', False)))
    from lib.project_mod import _rust_bridge
    return _rust_bridge.call('tl_format_apply_diff_result', {'result': result}, sanitize=True)


def _exec_apply_diffs(fn_args, base_path, conv_id, task_id, kwargs):
    edits = fn_args.get('edits')
    if not edits or not isinstance(edits, list):
        return _edits_not_array_msg('apply_diffs', edits, '{path, search, replace}')
    return tool_apply_diffs(base_path, edits, conv_id=conv_id, task_id=task_id,
                            atomic=bool(fn_args.get('atomic')))


def _exec_edit_file(fn_args, base_path, conv_id, task_id, kwargs):
    edits = fn_args.get('edits')
    if not edits or not isinstance(edits, list):
        return _edits_not_array_msg(
            'edit_file', edits, '{path, anchor, content}')
    batch_path = fn_args.get('path')
    return tool_edit_file(
        base_path, edits, conv_id=conv_id, task_id=task_id,
        atomic=fn_args.get('atomic', True),
        batch_path=batch_path if isinstance(batch_path, str) else None)


def _bounded_directory_fast_path_available(base, rel_path):
    """Return whether a reader can safely replace a directory shell command.

    ``ls file`` and ``find file`` have valid semantics that the bounded
    directory readers do not emulate. Symlink escapes likewise stay with the
    ordinary runner and its existing sandbox/authority policy.
    """
    if not base:
        return False
    try:
        base_real = os.path.realpath(base)
        target_real = os.path.realpath(os.path.join(base_real, rel_path))
        return (
            os.path.commonpath([base_real, target_real]) == base_real
            and os.path.isdir(target_real)
            # isdir() alone passes on permission-denied directories; the
            # bounded reader would then return its plain-text failure where
            # the real shell reports a truthful non-zero exit + stderr.
            # Decline and keep the shell for unreadable targets.
            and os.access(target_real, os.R_OK | os.X_OK)
        )
    except (OSError, TypeError, ValueError):
        return False


# Failure texts the bounded directory readers RETURN instead of raising
# (read_tools.py tool_list_dir / tool_find_files). Anchored on prefixes — the
# same structural signal meta.py::_EXEC_ERROR_PREFIXES relies on. The
# availability gate pre-validates containment, type and readability, so these
# only surface on a post-gate race or a partial-walk notice (e.g. a
# permission-denied SUBdirectory during find) — real ls/find also exit
# non-zero for both.
_FAST_PATH_READER_FAILURE_PREFIXES = (
    'Not a directory:', 'Unable to list directory:', 'find: ')


def _fast_path_command_result(command, output):
    """Wrap a bounded-reader fast-path result in the run_command result contract (Rust)."""
    from lib.project_mod import _rust_bridge
    return _rust_bridge.call('tl_fast_path_command_result', {
        'command': command, 'output': output or '',
    })


def _execute_find_fast_path(cwd, file_find):
    """Run a parsed safe-find via the bounded GNU-order walker (tail ops in Rust)."""
    from lib.project_mod import _rust_bridge
    from lib.project_mod.shell_find import shell_find

    tail = file_find['tail'] or []
    cap = file_find['max_results']
    walk_limit = (max(0, tail[0][1]) if tail[0][0] == 'head' else None) if tail else cap + 1
    outcome = shell_find(
        cwd, file_find['path'], file_find['patterns'],
        case_sensitive=file_find['case_sensitive'],
        entry_type=file_find['entry_type'],
        max_depth=file_find['max_depth'],
        min_depth=file_find['min_depth'],
        limit=walk_limit)
    if outcome is None:
        return None
    return _rust_bridge.call('tl_apply_find_tail', {
        'entries': outcome['entries'], 'exhausted': bool(outcome['exhausted']),
        'tail': [list(op) for op in tail], 'cap': int(cap),
    })


def _plan_in_process_cp(command_str):
    """Parse a LONE cp invocation for in-process parallel execution.

    The whole command must be one static cp segment — no pipes, chains,
    redirections, or substitutions (those keep the shell, which splices the
    helper per segment). Returns a CopyPlan or None.
    """
    from lib.project_mod.run_command import _has_dynamic_shell_syntax
    from lib.project_mod.command_analysis import (
        _shell_words, _split_pipeline_spans)
    spans = _split_pipeline_spans(command_str)
    if len(spans) != 1:
        return None
    segment = command_str[spans[0][0]:spans[0][1]]
    from lib.project_mod import copy_engine
    if _has_dynamic_shell_syntax(segment) or not copy_engine.literal_cp_segment(segment):
        return None
    words = _shell_words(segment)
    if not words or words[0].text not in ('cp', '/bin/cp', '/usr/bin/cp'):
        return None
    return copy_engine.parse_cp_argv([w.text for w in words[1:]])


def _run_cp_in_process(command_str, cp_plan, cwd, timeout_arg, task,
                       on_chunk, *, log_fields=''):
    """Execute a lone cp via the parallel engine with run_command's seams.

    The engine polls the same abort flag and explicit-timeout deadline the
    subprocess runner would, so a FUSE-hung copy stays interruptible; -v
    lines stream to stdout chunks exactly like native cp output would.
    ``log_fields`` names the command in log lines (``command_log_fields``).
    """
    import time as _time
    from lib.project_mod import _rust_bridge, copy_engine

    max_to, mult = None, 1.0
    try:
        from lib.project_mod.config import MAX_COMMAND_TIMEOUT
        max_to = MAX_COMMAND_TIMEOUT
    except Exception as e:
        logger.debug('[cp] timeout clamp skipped: %s', e)
    try:
        from lib.cross_dc import get_timeout_multiplier
        mult = float(get_timeout_multiplier(cwd))
    except Exception as e:
        logger.debug('[cp] cross-DC timeout probe skipped: %s', e)
    timeout = _rust_bridge.call('tl_cp_timeout', {
        'timeout_arg': timeout_arg, 'max_command_timeout': max_to, 'multiplier': mult,
    }, sanitize=True)
    deadline = (_time.monotonic() + timeout) if timeout else None

    verbose_lines = []
    error_lines = []

    def _stream(stream, line):
        if stream == 'stdout':
            verbose_lines.append(line)
        else:
            error_lines.append(line)
        if on_chunk is not None:
            try:
                on_chunk(stream, line + '\n')
            except Exception as e:
                logger.debug('[cp] on_chunk raised: %s', e)

    logger.info('[run_command] executing lone cp in-process via the '
                'parallel copy engine %s', log_fields)
    result = copy_engine.run_copy_plan(
        cp_plan, cwd,
        on_verbose=lambda line: _stream('stdout', line),
        on_error=lambda line: _stream('stderr', line),
        stop_check=(lambda: bool(task.get('aborted'))) if task else None,
        deadline=deadline)
    return _format_run_output(
        command_str,
        '\n'.join(verbose_lines),
        '\n'.join(error_lines),
        result.exit_code,
        timed_out=result.timed_out,
        aborted=result.stopped)


def _command_environment_root(cwd, base_path, conv_id):
    """Select the most specific authorized root containing the final cwd (Rust)."""
    from lib.project_mod import _rust_bridge
    from lib.project_mod.config import get_conv_roots
    candidates = [state['path'] for state in get_conv_roots(conv_id).values()]
    if base_path:
        candidates.append(base_path)
    return _rust_bridge.call('tl_command_env_root', {'cwd': cwd, 'candidates': candidates})


def _exec_run_command(fn_args, base_path, conv_id, task_id, kwargs):
    # Project admission (freeze_project_command_cwd) passes the task's bound
    # primary root as ``working_dir``. Models cannot set it (ingest refuses the
    # key), so a command leaves that directory only through its own ``cd``.
    cwd = base_path
    working_dir = fn_args.get('working_dir', '')
    if working_dir:
        cwd_bp, relative = _resolve_base(base_path, working_dir, conv_id=conv_id)
        cwd = os.path.join(cwd_bp, relative) if relative and relative != '.' else cwd_bp

    # Validate before fast-path readers, snapshots, and subprocess setup.
    from lib.project_mod.run_command import validate_command_cwd
    from lib.project_mod.config import get_conv_roots
    cwd_error = validate_command_cwd(cwd, fn_args.get('command', ''),
                                     roots=get_conv_roots(conv_id) if conv_id else None)
    if cwd_error:
        return cwd_error

    command_str = fn_args.get('command', '')

    from lib.tasks_pkg.workspace_delivery import command_workspace_refusal
    from lib.project_mod.tool_admission import recorded_command_source
    # Only the exact server-generated durable wrapper can borrow its original
    # admission source. Its stream/sentinel writes are runtime bookkeeping,
    # not model write targets; unbound or modified wrappers get no exemption.
    original = recorded_command_source(command_str)
    admission_str = command_str if original is None else original
    refusal = command_workspace_refusal(kwargs.get('task') or {}, admission_str, cwd)
    if refusal:
        return refusal
    directory_listing = (
        parse_safe_directory_listing_command(command_str)
        if os.environ.get('TOFU_RUN_LS_FASTPATH', '1') != '0' else None)
    if directory_listing is not None \
            and _bounded_directory_fast_path_available(
                cwd, directory_listing['path']):
        logger.info(
            '[run_command] routed plain ls through bounded directory reader: %s',
            directory_listing['path'],
        )
        return _fast_path_command_result(
            command_str,
            tool_list_dir(
                cwd,
                directory_listing['path'],
                show_hidden=directory_listing['show_hidden'],
                shell_compatible=True,
            ))
    file_find = (
        parse_safe_file_find_command(command_str)
        if os.environ.get('TOFU_RUN_FIND_FASTPATH', '1') != '0' else None)
    if file_find is not None \
            and not os.path.islink(os.path.join(cwd, file_find['path'])) \
            and _bounded_directory_fast_path_available(cwd, file_find['path']):
        _find_outcome = _execute_find_fast_path(cwd, file_find)
        if _find_outcome is not None:
            logger.info(
                '[run_command] routed find through bounded shell walker: '
                '%s %s tail=%s', file_find['path'], file_find['patterns'],
                file_find['tail'])
            return _fast_path_command_result(command_str, _find_outcome)
        # Exact-total modes (wc -l / sort) exhausted the walk budget: fall
        # through to the native find segment with its own timeout budget.
    # Read-only root guard: admit a command whose directory (the start
    #   directory, or where a leading literal `cd` chain leads) is read-only
    #   only when every segment is a known read-only command, a shell move, or
    #   a cache-suppressed pytest verification run. Other commands could write
    #   there, so they are refused; this mirrors the write-tool guard.
    from lib.project_mod.config import is_readonly_path
    from lib.project_mod.git_command_scope import leading_cd_directory
    from lib.project_mod.command_analysis import readonly_command_verdict
    env_overrides = None
    directory = leading_cd_directory(admission_str, cwd)
    if is_readonly_path(directory, conv_id=conv_id):
        verdict = readonly_command_verdict(admission_str)
        if verdict == 'pytest':
            env_overrides = {'PYTHONDONTWRITEBYTECODE': '1'}
        else:
            from lib.project_mod import _rust_bridge
            writable_start = (
                not is_readonly_path(cwd, conv_id=conv_id)
                and os.path.realpath(cwd) != os.path.realpath(directory))
            refusal_msg = _rust_bridge.call('tl_readonly_refusal', {
                'verdict': verdict, 'cwd': cwd, 'directory': directory,
                'writable_start': bool(writable_start),
            })
            if refusal_msg:
                return refusal_msg

    return _exec_run_command_with_writer(
        cwd, command_str, fn_args=fn_args, base_path=base_path,
        conv_id=conv_id, task_id=task_id, kwargs=kwargs,
        env_overrides=env_overrides)


@_with_command_execution_source
def _exec_run_command_with_writer(cwd, command_str, *, fn_args, base_path,
                                  conv_id, task_id, kwargs,
                                  env_overrides=None):
    """Run one command and record its literal write targets for undo history.

    No workspace lease is taken: the command starts at once whatever other
    tasks run in the checkout. Tree-destroying Git commands are gated earlier
    by ``git_guard`` in the tool pipeline.
    """
    from lib.project_mod.tool_admission import recorded_command_source
    original = recorded_command_source(command_str)
    admission_str = command_str if original is None else original
    log_fields = command_log_fields(admission_str, cwd=cwd, task=kwargs.get('task'),
                                    runtime_context=kwargs.get('runtime_context'))
    destructive = _is_destructive_command(admission_str)

    # Pre-compute write targets to decide if snapshotting is useful.
    # If we can't determine specific targets (opaque commands like
    # python3, make, npm …), DON'T snapshot — the diff would include
    # every file that changed autonomously (log files, DB WAL, etc.)
    # and we'd report false positives.  Only snapshot when we know
    # exactly which files the command WRITES to.
    write_targets = _extract_write_targets(admission_str, cwd) if destructive else set()
    # write_targets: set = specific files;  None = opaque;  empty set = read-only
    can_track = destructive and write_targets is not None and len(write_targets) > 0

    snap_before = None
    snapshot_targets = _snapshot_scope_rel_targets(write_targets) if can_track else None
    _saved_contents = {}
    if can_track:
        # Take filesystem snapshot before command to detect changes
        snap_before = (_snapshot_targets(cwd, snapshot_targets) if snapshot_targets is not None
                       else _snapshot_project_files(cwd))
        # Save content of existing files so we can undo deletions/modifications
        # Cap per-file at 100KB, total at 20MB to avoid memory explosion
        _total_saved = 0
        _MAX_FILE_SAVE = 100 * 1024
        from lib.project_mod.snapshot_content import UNDO_BATCH_CONTENT_BYTES
        _MAX_TOTAL_SAVE = UNDO_BATCH_CONTENT_BYTES
        from lib.project_mod.snapshot_content import read_snapshot_content
        for rel, (mtime, fsize) in snap_before.items():
            if _total_saved >= _MAX_TOTAL_SAVE:
                break
            if fsize > _MAX_FILE_SAVE:
                continue
            raw = read_snapshot_content(
                cwd, rel, snap_before, min(_MAX_FILE_SAVE, _MAX_TOTAL_SAVE - _total_saved))
            if raw is not None:
                _saved_contents[rel] = raw
                _total_saved += len(raw)
        logger.debug('[run_command] Snapshot taken (%d files) for %d write target(s) %s',
                     len(snap_before), len(write_targets), log_fields)
    elif destructive:
        logger.debug('[run_command] Opaque command, skipping snapshot (no deterministic '
                     'write targets) %s', log_fields)
    else:
        logger.debug('[run_command] Read-only command, skipping snapshot %s', log_fields)

    result = None
    # Lone cp → in-process parallel copy engine (zero spawn; measured 2.9x
    #   on FUSE tree copies). Sits AFTER the destructive-command snapshot so
    #   undo evidence and index invalidation below behave exactly as for a
    #   subprocess cp. Compound commands keep the shell + per-segment helper
    #   splice inside tool_run_command. Disable with TOFU_RUN_CP_FASTPATH=0.
    if not kwargs.get('stdin_callback') \
            and os.environ.get('TOFU_RUN_CP_FASTPATH', '1') != '0':
        try:
            _cp_plan = _plan_in_process_cp(command_str)
        except Exception as _cp_plan_e:
            logger.debug('[run_command] in-process cp planning failed: %s',
                         _cp_plan_e)
            _cp_plan = None
        if _cp_plan is not None:
            result = _run_cp_in_process(
                command_str, _cp_plan, cwd,
                # Model-facing timeout removed: commands run to completion;
                # stopping is the model's job via background + `kill`.
                None,
                kwargs.get('task'), kwargs.get('on_chunk'), log_fields=log_fields)

    if result is None:
        result = tool_run_command(cwd,
                                  command_str,
                                  # No model-facing timeout by default (commands
                                  # run to completion; stop via background+kill),
                                  # but an explicit timeout IS honored — it
                                  # drives the deadlineTs countdown the spawn
                                  # lifecycle stamps (the owner's caught bug:
                                  # dropping it here killed the countdown).
                                  fn_args.get('timeout'),
                                  stdin_callback=kwargs.get('stdin_callback'),
                                  task=kwargs.get('task'),
                                  on_chunk=kwargs.get('on_chunk'),
                                  on_spawn=kwargs.get('on_spawn'),
                                  on_grep_intercept=kwargs.get('on_grep_intercept'),

                                  runtime_context=kwargs.get('runtime_context'),
                                  credentials=fn_args.get('credentials'),
                                  environment_root=_command_environment_root(cwd, base_path, conv_id),
                                  env_overrides=env_overrides)

    if destructive:
        from lib.project_mod import _rust_bridge, tree_index
        from lib.project_mod.config import get_conv_roots
        candidates = ([base_path] if base_path else []) + [
            state['path'] for state in get_conv_roots(conv_id).values()
            if isinstance(state, dict) and state.get('path')
        ]
        for root in _rust_bridge.call('tl_matching_invalidate_roots', {'cwd': cwd, 'candidates': candidates}):
            try:
                tree_index.invalidate(root)
            except Exception as exc:
                logger.debug('[run_command] index invalidation failed for %s: %s', root, exc)

    # Diff snapshot after command (only if we took one)
    if snap_before is not None:
        snap_after = (_snapshot_targets(cwd, snapshot_targets) if snapshot_targets is not None
                      else _snapshot_project_files(cwd))
        changes = _diff_snapshots(cwd, snap_before, snap_after)
        if not all(getattr(snap, 'complete', True) for snap in (snap_before, snap_after)):
            from lib.project_mod import _rust_bridge
            result = _rust_bridge.call('tl_insert_tracking_warning', {
                'result': result,
                'warn': '\n[File tracking incomplete: scan budget or filesystem access limited coverage.]',
            })
        if changes:
            # Filter changes to only include files the command
            # could plausibly write to.  write_targets was already
            # computed above and is guaranteed to be a non-empty set
            # (not None) since we only snapshot when can_track=True.
            changes = _filter_changes_by_targets(changes, write_targets, cwd)
            if changes:
                logger.debug('[run_command] Write targets=%s, filtered to %d change(s)',
                             write_targets, len(changes))
            # Enrich deleted/modified entries with original content for undo
            for ch in changes:
                rel = ch['rel_path']
                if ch['change_type'] in ('deleted', 'modified'):
                    raw = _saved_contents.get(rel)
                    if raw is not None:
                        # Try to decode as text; keep as bytes if binary
                        try:
                            ch['original_content'] = raw.decode('utf-8')
                        except (UnicodeDecodeError, ValueError) as _e_audit:
                            logger.debug('[tools] execute_tool caught %s: %s', type(_e_audit).__name__, _e_audit)
                            ch['original_content'] = raw
            missing_orig = any(ch['change_type'] in ('deleted', 'modified')
                               and 'original_content' not in ch for ch in changes)
            recorded = _record_run_command_changes(
                cwd, changes, conv_id=conv_id, task_id=task_id)
            sink = kwargs.get('recorded_file_changes')
            if sink is not None:
                journal_root = os.path.abspath(cwd)
                sink.extend({'basePath': journal_root, **change} for change in recorded)
            from lib.project_mod import _rust_bridge
            post = _rust_bridge.call('tl_run_cmd_post_warnings', {
                'result': result, 'missing_original': missing_orig,
                'recorded_len': len(recorded), 'changes_len': len(changes),
                'recorded': [{'path': r.get('path'), 'action': r.get('action')} for r in recorded[:10]],
            })
            result = post['result']
            if recorded:
                logger.info('[run_command] Detected %d file change(s): %s',
                            len(recorded), post['summary'])
    return result


_EXEC_HANDLERS = {
    'list_dir': _exec_list_dir,
    'read_files': _exec_read_files,
    'inspect_image': _exec_inspect_image,
    'inspect_video': _exec_inspect_video,
    'search_files': _exec_search_files,
    'grep_search': _exec_search_files,  # retired name, latched schemas
    'find_files': _exec_find_files,
    'write_file': _exec_write_file,
    'edit_file': _exec_edit_file,
    'apply_diff': _exec_apply_diff,
    'apply_diffs': _exec_apply_diffs,
    'run_command': _exec_run_command,
}


def _scoped_publish(scope, path, data, original, fingerprint, conv_id, task_id):
    """Retain prepare/journal ordering without running ungranted recovery I/O.

    Pending intents require the trusted recovery owner, not a file-only worker.
    The new intent is derived from the pinned stage descriptor; no path-based
    preimage, realpath target rewrite or generic post-edit subprocess is used.
    """
    import base64
    import uuid
    from lib.project_mod import journal_locks, modifications as mods
    from lib.project_mod.write_intents import intent_store, _validate, _digest, IntentError
    from lib.project_mod.write_recovery import crashed_intents, post_image
    from lib.project_mod.write_tools._ops import (
        _record_modification_checked, _AppliedWriteFailure, _UndoRecordingFailed, _publishing)
    from lib.project_mod.tool_admission import journal_conv_id
    session = mods._get_session_dir(scope.root)
    with journal_locks.path_locks(session, [path]), _publishing(session, path), \
            intent_store(session) as store:
        if crashed_intents(session, store, held={path}):
            raise IntentError('Pending write recovery requires the trusted recovery owner; no scoped write ran')
        mods._assert_journal_ready(session)
        record = None
        published = False

        def prepare(parent, stage):
            nonlocal record
            metadata = os.stat(stage, dir_fd=parent, follow_symlinks=False)
            os.fsync(parent)
            record = _validate({
                'version': 1, 'state': 'prepared', 'changeId': uuid.uuid4().hex,
                'basePath': scope.root, 'rootPath': scope.root,
                'path': path, 'stageName': stage, 'rootIdentity': list(scope.root_identity),
                'stagedIdentity': [metadata.st_dev, metadata.st_ino],
                'original': None if original is None else base64.b64encode(original).decode('ascii'),
                'postBytes': len(data), 'postDigest': _digest(data),
                'convId': journal_conv_id(conv_id), 'taskId': task_id,
            })
            mods._atomic_json_write(os.path.join(store.directory, record['changeId'] + '.json'), record)

        def applied():
            nonlocal published
            published = True

        try:
            scope.publish(path, data, fingerprint, preimage=original, before_replace=prepare, after_replace=applied)
            _record_modification_checked(scope.root, 'write_file', path,
                original_content=original, conv_id=journal_conv_id(conv_id), task_id=task_id,
                change_id=record['changeId'], post_image=post_image(record))
            try:
                store.acknowledge(record)
            except OSError:
                logger.warning('Scoped write committed; prepared intent cleanup remains pending', exc_info=True)
        except Exception as error:
            if not published and record is not None:
                # Stage cleanup is already anchored in publish(). Do not call
                # generic recovery, which could open a newly substituted root.
                try:
                    store.acknowledge(record)
                except OSError:
                    logger.warning('Unpublished scoped intent retained for trusted recovery', exc_info=True)
            if published and not isinstance(error, _AppliedWriteFailure):
                raise _UndoRecordingFailed() from error
            raise


def _scoped_freshness(scope, path, data, conv_id, *, require_read=False, record=False):
    """Use bytes already read through the fence, never a path-based re-read."""
    from lib import write_freshness as freshness
    if not conv_id or not freshness._gate_enabled():
        return
    target = os.path.join(scope.root, path)
    if record:
        freshness.record_written(conv_id, target, data)
        return
    with freshness._lock:
        previous = freshness._tokens.get((conv_id, target))
    if require_read and previous is None:
        raise ValueError('Read this scoped file before editing it')
    if data is not None and previous is not None:
        current = freshness.fingerprint_for_written_bytes(target, data, previous[0])
        if (current != previous[0]
                or (previous[0][0] == 's' and previous[0][3:6] != (scope.root, *scope.root_identity))):
            raise ValueError('Scoped file changed since your read; re-read and recompute the edit')


def _execute_scoped_files(scope, fn_name, fn_args, conv_id, task_id, source_capture=None):
    """Actual first-party file-only handler; no generic path/converter fallbacks."""
    from contextlib import ExitStack
    from lib.project_mod.file_edit_mutex import file_edit_mutex
    from lib.project_mod.post_commit import defer_publication
    from lib.project_mod.write_tools._ops import _fail_tag, _AppliedWriteFailure
    if fn_name == 'read_files':
        import hashlib
        import json
        from lib import write_freshness as freshness
        outputs = []
        observations = []
        for read in fn_args.get('reads', [fn_args]):
            path = read['path']
            data, _ = scope.read(path)
            text = data.decode('utf-8')
            from lib.project_mod import _rust_bridge
            rendered = _rust_bridge.call('tl_scoped_read_render', {
                'path': path, 'text': text,
                'start_line': read.get('start_line'), 'end_line': read.get('end_line'),
                'has_range': ('start_line' in read or 'end_line' in read),
            })
            observation = freshness.ReadObservation(os.path.join(scope.root, path), (
                's', len(data), hashlib.sha256(data).hexdigest(), scope.root, *scope.root_identity))
            if source_capture is not None:
                from lib.artifacts.file_snapshot import read_project_snapshot
                def check_source():
                    source_capture.check()
                    scope.check(path)
                snapshot = read_project_snapshot(path, [scope.root], check=check_source,
                    expected_root_identity=scope.root_identity)
                import hashlib
                if snapshot.sha256 != hashlib.sha256(data).hexdigest():
                    raise ValueError('Scoped file changed before source binding')
                source = source_capture.bind(snapshot, roots=[scope.root])
                rendered += '\n[File source: ' + json.dumps(source, ensure_ascii=False) + ']'
            outputs.append(rendered)
            observations.append(observation)
        # A later item/source-binding failure returns no batch content. Do not
        # certify earlier, undisplayed items before the whole scoped read succeeds.
        for observation in observations:
            freshness.record_observation(conv_id, observation)
        return '\n\n'.join(outputs)
    paths = list(dict.fromkeys(scope.paths))
    with defer_publication(), ExitStack() as stack:
        scope.check(paths[0], write=True)
        # The same resolved-path key as the write tools, so both routes
        # serialize one file. Only a key: descriptor-confined I/O below still
        # validates every component.
        stack.enter_context(file_edit_mutex(
            os.path.realpath(os.path.join(scope.root, path)) for path in paths))
        if fn_name == 'write_file':
            path = paths[0]
            original, fingerprint = scope.read(path, missing=True, write=True)
            _scoped_freshness(scope, path, original, conv_id)
            data = fn_args['content'].encode('utf-8')
            if fn_args.get('append') and original is not None:
                data = original + data
            _scoped_publish(scope, path, data, original, fingerprint, conv_id, task_id)

            _scoped_freshness(scope, path, data, conv_id, record=True)
            return (f"File {'created' if original is None else 'updated'}: {path} "
                    f"({len(data.splitlines())} lines, {_fmt_size(len(data))})")
        # File grants share one root/journal. Hold the granted files' journal
        # locks over the complete plan and publication, not once per file.
        # Scoped workers never replay pending intents on ungranted paths.
        from lib.project_mod import journal_locks, modifications as mods
        from lib.project_mod.write_intents import intent_store, IntentError
        from lib.project_mod.write_recovery import crashed_intents
        session = mods._get_session_dir(scope.root)
        stack.enter_context(journal_locks.path_locks(session, paths))
        store = stack.enter_context(intent_store(session))
        if crashed_intents(session, store, held=set(paths)):
            raise IntentError('Pending write recovery requires the trusted recovery owner; no scoped write ran')
        # Fail closed on an unreadable journal before planning, by identity:
        # re-reading the whole history here would hold every writer back.
        mods._assert_journal_ready(session)
        strings = {}
        plans = []
        # Every edit was already resolved to an explicit file when the profile
        # fence ran (batch path or its own); group by that resolution. `paths`
        # above is deduped for the mutex, `scope.paths` keeps the per-edit order.
        edit_paths = list(scope.paths)
        for path in dict.fromkeys(edit_paths):
            ops = [(index, edit)
                   for (index, edit), edit_path
                   in zip(enumerate(fn_args['edits'], 1), edit_paths)
                   if edit_path == path]
            try:
                original, fingerprint = scope.read(path, write=True)
                _scoped_freshness(scope, path, original, conv_id, require_read=True)
                from lib.project_mod import _rust_bridge
                batch = _rust_bridge.call('ops_compute_diff_batch', {
                    'content': original.decode('utf-8'),
                    'ops': [{'rel_path': path, 'search': edit['anchor'], 'replace': edit['content'],
                             'replace_all': edit.get('replace_all', False)} for _, edit in ops],
                }, strict=True)
                current, successes = batch['final_content'], []
                for (i, _), comp in zip(ops, batch['results']):
                    if comp['ok']:
                        successes.append(i)
                    else:
                        strings[i] = f"[{i}] FAIL {path} [replace]{_fail_tag(comp)}: {comp['error']}"
                if successes:
                    plans.append((path, original, fingerprint, current.encode('utf-8'), successes))
            except (OSError, ValueError) as error:
                for i, _ in ops:
                    strings[i] = f'[{i}] FAIL {path}: {error}'

        rejected = fn_args.get('atomic', True) and bool(strings)
        ok = skipped = 0
        for path, original, fingerprint, data, successes in plans:
            if rejected:
                for i in successes:
                    strings[i] = (f'[{i}] SKIP {path}: '
                                  'Not applied because atomic preflight failed.')
                    skipped += 1
                continue
            try:
                _scoped_publish(scope, path, data, original, fingerprint, conv_id, task_id)
                _scoped_freshness(scope, path, data, conv_id, record=True)
                for i in successes:
                    strings[i] = f'[{i}] OK {path}'
                    ok += 1
            except _AppliedWriteFailure:
                # A mutation with uncertain durability must never masquerade
                # as a preflight refusal that is safe to retry.
                raise
            except (OSError, ValueError) as error:
                for i in successes:
                    strings[i] = f'[{i}] FAIL {path}: {error}'
        from lib.project_mod import _rust_bridge
        return _rust_bridge.call('tl_scoped_edit_report', {
            'total': len(fn_args['edits']), 'ok': ok, 'skipped': skipped,
            'rejected': bool(rejected), 'strings': {str(k): v for k, v in strings.items()},
        })


def execute_tool(fn_name, fn_args, base_path, conv_id=None, task_id=None, **kwargs):
    """Dispatch a project tool call to its handler (see _EXEC_HANDLERS)."""

    # Scope admission precedes root rebinding and every generic I/O adapter.
    from lib.project_dispatch.scope import tool_scope
    with tool_scope(kwargs.get('task'), fn_name, fn_args, base_path) as scope:
        if scope is not None:
            from lib.project_mod.tool_admission import tool_admission_scope, cancellation
            control = cancellation()
            runtime = kwargs.get('runtime_context') or (control.runtime_context if control is not None else None)
            with tool_admission_scope(scope.task, runtime, tool_name=fn_name):
                return _execute_scoped_files(scope, fn_name, fn_args, conv_id, task_id,
                                             kwargs.get('file_source_capture'))
    handler = _EXEC_HANDLERS.get(fn_name)
    if handler is None:
        return f'Unknown project tool: {fn_name}'
    task = kwargs.get('task')
    from contextlib import nullcontext
    from lib.tasks_pkg.workspace_delivery import ensure_execution_roots, execution_root_key
    from lib.project_mod.config import execution_root_scope
    policy = ensure_execution_roots(task) if task else None
    if policy is not None:
        conv_id = execution_root_key(task)
    root_scope = execution_root_scope(conv_id, policy) if policy is not None else nullcontext()
    from lib.project_mod.abs_path_guard import registered_root_scope
    from lib.project_mod.tool_admission import tool_admission_scope
    with root_scope, registered_root_scope(conv_id), tool_admission_scope(
            task, kwargs.get('runtime_context'), tool_name=fn_name,
            command_source=kwargs.get('recorded_command_source')):
        result = handler(fn_args, base_path, conv_id, task_id, kwargs)
    return result


# Note: tool_project_history / tool_project_diff / tool_project_blame were
# retired in the Tier-3 file-history redesign (2026-05-08).  See
# lib/file_history/__init__.py for the rationale.


def execute_standalone_command(fn_name, fn_args, working_dir=None, stdin_callback=None,
                               on_chunk=None, on_spawn=None, task=None,
                               on_grep_intercept=None, runtime_context=None):
    """Execute run_command without requiring a project path.

    ``task`` is the SAME cooperative-control seam the project path already
    had (): when provided, the runner registers
    ``_subprocess_pid`` on it (so the stuck-task reaper can INTERRUPT the
    command instead of force-failing the whole turn, and the interrupt
    endpoint can target it) and polls ``task['aborted']`` (so Stop kills
    the process tree). Callers without a live task (headless sandbox)
    simply omit it — behaviour is then identical to before.
    """
    if fn_name == 'run_command':
        command = fn_args.get('command', '')
        directory_listing = (
            parse_safe_directory_listing_command(command)
            if os.environ.get('TOFU_RUN_LS_FASTPATH', '1') != '0' else None)
        from lib.project_mod.run_command import validate_command_cwd
        cwd_error = validate_command_cwd(working_dir, command)
        if cwd_error:
            return cwd_error
        if directory_listing is not None \
                and _bounded_directory_fast_path_available(
                    working_dir, directory_listing['path']):
            return _fast_path_command_result(
                command,
                tool_list_dir(
                    working_dir,
                    directory_listing['path'],
                    show_hidden=directory_listing['show_hidden'],
                    shell_compatible=True,
                ))
        file_find = (
            parse_safe_file_find_command(command)
            if os.environ.get('TOFU_RUN_FIND_FASTPATH', '1') != '0' else None)
        if file_find is not None \
                and _bounded_directory_fast_path_available(
                    working_dir, file_find['path']):
            return _fast_path_command_result(
                command,
                tool_find_files(
                    working_dir,
                    file_find['pattern'],
                    rel_path=file_find['path'],
                    max_results=file_find['max_results'],
                    case_sensitive=file_find['case_sensitive'],
                    shell_output=True,
                    respect_project_ignores=False,
                ))
        result = tool_run_command(working_dir,
                                  command,
                                  # Model-facing timeout removed (see above).
                                  None,
                                  stdin_callback=stdin_callback,
                                  on_chunk=on_chunk,
                                  on_spawn=on_spawn,
                                  on_grep_intercept=on_grep_intercept,
                                  task=task,

                                  runtime_context=runtime_context,
                                  credentials=fn_args.get('credentials'))
        if working_dir and _is_destructive_command(command):
            from lib.project_mod import tree_index
            try:
                tree_index.invalidate(working_dir)
            except Exception as exc:
                logger.debug(
                    '[run_command] standalone index invalidation failed: %s',
                    exc)
        return result
    return f'Unknown tool: {fn_name}'


#: Tool names ``project_tool_display`` has a dedicated branch for. Kept adjacent
#: to that if/elif chain so a new branch added there is added here in the same
#: edit — ``format_tool_args_brief`` relies on this membership set.
#: ``create_project`` and ``insert_content(s)`` are display-only legacy: the
#: tools were retired, but old tool rounds still need a readable label.
_PROJECT_DISPLAY_TOOLS = frozenset({
    'list_dir', 'read_files', 'search_files', 'grep_search', 'find_files',
    'create_project',
    'write_file', 'edit_file', 'apply_diff', 'apply_diffs',
    'insert_content', 'insert_contents', 'run_command',
})


def _search_scope_label(spec):
    """Where one search_files request looks: ` in <include> (<path>)` (Rust)."""
    from lib.project_mod import _rust_bridge
    return _rust_bridge.call('tl_search_scope_label', {'spec': spec}, sanitize=True)


def _find_label(spec):
    search_path = spec.get('path', '')
    return f'{spec.get("pattern", "?")}' + (f' in {search_path}' if search_path else '')


def _collect_attachment_names(fn_args):
    if not isinstance(fn_args, dict):
        return {}
    reads = fn_args.get('reads')
    if isinstance(reads, str):
        import json
        try:
            reads = json.loads(reads)
        except (ValueError, TypeError):
            reads = None
    if reads is None and 'path' in fn_args:
        reads = [fn_args]
    if not isinstance(reads, list):
        return {}
    names = {}
    from lib.attachments import attachment_display_name
    for r in reads:
        p = r if isinstance(r, str) else (r.get('path') if isinstance(r, dict) else None)
        if isinstance(p, str) and p.startswith(('att_media_', 'att_txt_')) and p not in names:
            exact = attachment_display_name(p)
            if exact:
                names[p] = exact
    return names


def project_tool_display(fn_name, fn_args):
    """Return a concise display string for a project tool call (Rust engine)."""
    if not isinstance(fn_args, dict):
        return f'{fn_name}({fn_args})'
    from lib.project_mod import _rust_bridge
    attachments = _collect_attachment_names(fn_args) if fn_name == 'read_files' else {}
    return _rust_bridge.call('tools_project_display', {
        'fn_name': fn_name,
        'fn_args': fn_args,
        'attachment_names': attachments,
    }, sanitize=True)


def _clip_brief(text, max_len):
    if len(text) > max_len:
        return text[:max_len - 1] + '…'
    return text


def format_tool_args_brief(fn_name, fn_args, max_len=200):
    """Return a one-line human brief of a tool call's salient args (Rust engine)."""
    from lib.project_mod import _rust_bridge
    parsed_dict = fn_args
    if isinstance(fn_args, str):
        import json
        try:
            parsed = json.loads(fn_args)
            if isinstance(parsed, dict):
                parsed_dict = parsed
        except (ValueError, TypeError):
            pass
    attachments = (
        _collect_attachment_names(parsed_dict)
        if fn_name == 'read_files' and isinstance(parsed_dict, dict)
        else {}
    )
    if isinstance(fn_args, (dict, str)):
        rendered = _rust_bridge.call('tools_format_args_brief', {
            'fn_name': fn_name,
            'fn_args': fn_args,
            'max_len': int(max_len),
            'attachment_names': attachments,
        }, sanitize=True)
        if rendered is not None:
            return rendered
    else:
        return _clip_brief(str(fn_args), max_len)
    if not isinstance(parsed_dict, dict):
        return _clip_brief(str(fn_args), max_len)
    try:
        from lib.tasks_pkg.tool_display import tool_round_label
        label = tool_round_label(fn_name, parsed_dict)
    except Exception as e:
        logger.debug('[ToolBrief] round-label delegation failed for %s: %s', fn_name, e)
        label = ''
    if label and label != fn_name:
        return _clip_brief(' · '.join(label.splitlines()), max_len)
    return _clip_brief(str(parsed_dict), max_len)
