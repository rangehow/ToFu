"""Per-round file facts from local journals and validated device/Overleaf commits (Rust-backed)."""

from __future__ import annotations

import os

from lib.log import get_logger, task_log_tag
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


def derive_round_modified_files(
    task: dict,
    project_path: str | None,
    project_paths: list[str] | None,
    *,
    recover_conversation_journal: bool = False,
) -> tuple[list[dict], int, bool]:
    """Build this round's authoritative file-change list from the journal."""
    from lib.project_mod import get_modifications

    conv_id = task.get('convId')
    live_files = list(task.get('modifiedFileList') or [])
    external = [
        dict(row)
        for row in live_files
        if isinstance(row, dict)
        and row.get('changeId')
        and (
            str(row.get('rootPath') or '').startswith('remote:')
            or row.get('source') == 'overleaf'
        )
    ]

    runtime_roots: list[str] = []
    if conv_id and task.get('id'):
        from lib.project_mod.config import get_conv_roots
        root_policy = get_conv_roots(str(task['id'])) or get_conv_roots(conv_id)
        runtime_roots = [row['path'] for row in root_policy.values()]

    roots_res = _rust_bridge.call(
        'commit_round.collect_scan_roots',
        {
            'project_path': project_path,
            'project_paths': list(project_paths or []),
            'runtime_roots': runtime_roots,
            'live_modified_files': live_files if (conv_id and task.get('id')) else [],
        },
        sanitize=True,
    )
    scan_roots = list(roots_res.get('scan_roots') or [])
    configured_roots = set(roots_res.get('configured_roots') or [])

    turn_mods: list[dict] = []
    used_ts_fallback = False
    task_id = task.get('id')
    task_start = float(task.get('created_at') or 0) if isinstance(task.get('created_at'), (int, float)) else 0.0
    for root in scan_roots:
        root_mods = get_modifications(root, conv_id=conv_id, include_content=False) or []
        if not root_mods:
            continue
        filtered = _rust_bridge.call(
            'commit_round.filter_own_mods',
            {
                'root_mods': root_mods,
                'task_id': task_id if isinstance(task_id, str) else None,
                'task_start': task_start,
                'is_configured_root': root in configured_roots,
                'recover_conversation_journal': recover_conversation_journal,
                'has_conv_id': bool(conv_id),
            },
            sanitize=True,
        )
        turn_mods.extend(filtered.get('mods') or [])
        if filtered.get('recovered_from_journal'):
            used_ts_fallback = True

    if not turn_mods:
        return external, len(external), used_ts_fallback

    existing_paths: dict[str, bool] = {}
    for m in turn_mods:
        if isinstance(m, dict) and m.get('type') == 'run_command' and 'originalContent' in m:
            p = str(m.get('path') or '')
            base = str(m.get('basePath') or project_path or '')
            abs_p = p if os.path.isabs(p) or not base else os.path.join(base, p)
            if abs_p not in existing_paths:
                existing_paths[abs_p] = os.path.exists(abs_p)

    file_list = list(
        _rust_bridge.call(
            'commit_round.classify_turn_mods_to_file_list',
            {
                'turn_mods': turn_mods,
                'external': external,
                'project_path': project_path or '',
                'existing_paths': existing_paths,
            },
            sanitize=True,
        )
    )
    return file_list, len(file_list), used_ts_fallback


def merge_live_file_entry(files: list[dict], entry: dict) -> list[dict]:
    """Fold ``entry`` into ``files`` by its explicit source/project/path identity."""
    return list(
        _rust_bridge.call(
            'commit_round.merge_live_file_entry',
            {'files': list(files or []), 'entry': entry},
            sanitize=True,
        )
    )


def note_live_file_change(task_id: str | None, entry: dict) -> bool:
    """Fold one journaled file change into the live task's file list."""
    if not task_id or not isinstance(entry, dict) or not entry.get('path'):
        return False

    def _apply(task: dict) -> None:
        from lib.project_mod.receipts import bound_file_changes
        existing = task.get('modifiedFileList')
        if not isinstance(existing, list):
            existing = task.get('_checkpointModifiedFileList') or []
        merged, truncated = bound_file_changes(merge_live_file_entry(existing, entry))
        task['modifiedFileList'] = merged
        task['modifiedFiles'] = len(merged)
        if truncated:
            task['modifiedFilesTruncated'] = True

    try:
        from lib.tasks_pkg.manager.runtime import chat_task_runtime
        stamped = chat_task_runtime.update_matching(
            predicate=lambda task: (
                task.get('id') == task_id
                and task.get('status') in ('pending', 'running')
                and not task.get('aborted')
            ),
            updater=_apply,
        )
        if not stamped:
            try:
                probe = chat_task_runtime.get(task_id)
            except Exception as diagnostic_error:
                logger.debug(
                    'note_live_file_change failure handled: %s',
                    type(diagnostic_error).__name__,
                )
                probe = None
            status = (probe or {}).get('status')
            aborted = bool((probe or {}).get('aborted'))
            from lib.task_replay.task_replay import TASK_REPLAY_TERMINAL_STATUSES
            expected_late = aborted or status in TASK_REPLAY_TERMINAL_STATUSES
            if status not in ('pending', 'running') + TASK_REPLAY_TERMINAL_STATUSES:
                status = 'unknown'
            log = logger.debug if expected_late else logger.warning
            log(
                '[Derive] live file-change stamp matched no running task '
                '(task=%s registered=%s status=%s aborted=%s)',
                task_log_tag(task_id),
                probe is not None,
                status,
                aborted,
            )
        return bool(stamped)
    except Exception as e:
        logger.warning(
            '[Derive] live file-change stamp skipped (task=%s error_type=%s)',
            task_log_tag(task_id),
            type(e).__name__[:64],
        )
        return False


def note_remote_file_changes(task_id, owner_user_id, remote, entries):
    """Project validated device commits into the addressed running task only."""
    return _note_external_file_changes(
        task_id,
        owner_user_id,
        entries,
        {
            'source': 'local',
            'root': remote['root'],
            'rootPath': f'remote:{remote["agent_id"]}:{remote["root"]}',
        },
    )


def note_overleaf_file_changes(task_id, owner_user_id, server, project_id, entries):
    """Project request-bound Overleaf commits without borrowing host paths."""
    return _note_external_file_changes(
        task_id,
        owner_user_id,
        entries,
        {'source': 'overleaf', 'mcpServer': server, 'projectId': project_id},
    )


def _note_external_file_changes(task_id, owner_user_id, entries, binding):
    if not task_id or not owner_user_id or not entries:
        return False
    from lib.project_mod.receipts import bound_file_changes
    from lib.tasks_pkg.manager.runtime import chat_task_runtime

    def apply(task):
        existing = task.get('modifiedFileList') or task.get('_checkpointModifiedFileList') or []
        merged, truncated = bound_file_changes(existing)
        for entry in entries:
            merged = merge_live_file_entry(merged, {**entry, **binding})
            merged, pressure = bound_file_changes(merged)
            truncated = truncated or pressure
        task['modifiedFileList'], task['modifiedFiles'] = merged, len(merged)
        if truncated:
            task['modifiedFilesTruncated'] = True

    try:
        return bool(
            chat_task_runtime.update_matching(
                predicate=lambda task: (
                    task.get('id') == task_id
                    and str(task.get('_userId') or '') == str(owner_user_id)
                    and task.get('status') in ('pending', 'running')
                    and not task.get('aborted')
                    and not (task.get('abort_event') and task['abort_event'].is_set())
                ),
                updater=apply,
            )
        )
    except Exception:
        logger.warning(
            '[Derive] remote file-change projection failed for task %s',
            task_log_tag(task_id),
        )
        return False
