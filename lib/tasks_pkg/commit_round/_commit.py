"""Per-round file-history snapshot, owned by a worker or durable observer (Rust-backed)."""

from __future__ import annotations

import os
import threading
import time

from lib.agent_core.events import EventType, build_event
from lib.log import get_logger, task_log_tag
from lib.tasks_pkg.manager import append_event
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


def _task_round_has_opaque_writer(task: dict) -> bool:
    """Snapshot whether this round may contain an unattributed file write."""
    try:
        return bool(
            _rust_bridge.call(
                'commit_round.task_round_has_opaque_writer',
                {'tool_rounds': list(task.get('toolRounds') or ())},
                sanitize=True,
            )
        )
    except Exception as error:
        logger.debug(
            '[Task:%s] fh opaque-writer probe failed: %s',
            str(task.get('id') or ''),
            error,
        )
        return True


def _spawn_async_commit_round(task: dict, project_enabled: bool,
                              project_path: str | None,
                              project_paths: list[str] | None = None) -> None:
    """Run history inline for transient tasks, deferred for durable tasks."""
    if not (project_enabled and project_path and task.get('id')):
        return
    try:
        round_has_opaque_writer = _task_round_has_opaque_writer(task)
        from lib.tasks_pkg.workspace_delivery import (
            capture_workspace_evidence, persist_terminal_workspace_intent,
        )
        workspace_evidence = capture_workspace_evidence(task, project_path, project_paths)
        if not persist_terminal_workspace_intent(task):
            return
        if task.get('_transientRuntime'):
            _run_commit_round_async(task, project_path, project_paths,
                                    round_has_opaque_writer, workspace_evidence)
            return
        threading.Thread(
            target=_run_commit_round_async,
            args=(task, project_path, project_paths, round_has_opaque_writer, workspace_evidence),
            name=f'commit-round-{task_log_tag(task["id"])}',
            daemon=True,
        ).start()
    except Exception as e:
        logger.warning('[Task:%s] failed to spawn async commit thread: %s',
                       task_log_tag(task['id']), e, exc_info=True)


def _run_commit_round_async(task: dict, project_path: str,
                            project_paths: list[str] | None = None,
                            round_has_opaque_writer: bool | None = None,
                            workspace_evidence: dict | None = None) -> None:
    """Daemon-thread body for deferred snapshot + modified-file-list work."""
    tid = task_log_tag(task['id'])
    if round_has_opaque_writer is None:
        round_has_opaque_writer = _task_round_has_opaque_writer(task)
    round_has_opaque_writer = bool(round_has_opaque_writer)
    workspace_delivery = None
    checkpoint_paths = [project_path, *(project_paths or [])]
    try:
        from lib.tasks_pkg.workspace_delivery import (
            settle_task_workspaces, checkpoint_roots_without_workspaces,
        )
        workspace_delivery = settle_task_workspaces(
            task, project_path, project_paths, evidence=workspace_evidence)
        checkpoint_paths = checkpoint_roots_without_workspaces(
            checkpoint_paths, workspace_delivery)
    except Exception as error:
        logger.warning('[Task:%s] workspace settlement failed: %s', tid, error)
        workspace_delivery = {'status': 'error', 'detail': str(error)[:500]}
        checkpoint_paths = []

    linear_checkpoint: dict | None = None
    try:
        from lib.linear_git_checkpoint import settle_task_checkpoint
        from lib.tasks_pkg.manager import task_user_id
        from lib.tasks_pkg.workspace_delivery import task_outcome
        if (checkpoint_paths and task_outcome(task) == 'completed'
                and not task.get('_workspaceDeliveryOwnershipRejected')):
            linear_checkpoint = settle_task_checkpoint(
                task, user_id=task_user_id(task),
                project_path=checkpoint_paths[0] if workspace_delivery else project_path,
                project_paths=checkpoint_paths if workspace_delivery else project_paths)
        if linear_checkpoint:
            logger.info(
                '[Task:%s] linear Git checkpoint settled status=%s repos=%d',
                tid, linear_checkpoint.get('status'),
                len(linear_checkpoint.get('repositories') or []),
            )
    except Exception as error:
        linear_checkpoint = {'status': 'error', 'detail': str(error)[:3000]}
        logger.warning('[Task:%s] linear Git checkpoint settlement failed: %s',
                       tid, error, exc_info=True)

    capture = _settlement_capture()
    _save_written_lanes(task, tid, capture=capture)
    _save_worker_workspaces(task, tid, capture=capture)

    linear_event_fields = {'linearGitCheckpoint': linear_checkpoint} if linear_checkpoint else {}
    if workspace_delivery is not None:
        linear_event_fields['workspaceDelivery'] = workspace_delivery
    try:
        from lib import file_history as fh
        from lib.file_history.store import _project_lock as _fh_project_lock
        from lib.file_history.store import load_tracked as _fh_load_tracked
        from lib.project_mod import get_modifications
        from lib.project_mod.receipts import (
            bound_file_changes, is_host_file_change, merge_file_changes,
        )

        _own_files: list[dict] = []
        _used_ts_fallback = False
        try:
            from lib.tasks_pkg.commit_round._derive import derive_round_modified_files
            _own_files, _n_mods, _used_ts_fallback = derive_round_modified_files(
                task, project_path, project_paths)
        except Exception as _e:
            logger.debug('[Task:%s] derive_round_modified_files failed: %s', tid, _e)
        if _used_ts_fallback:
            logger.info('[Task:%s] modifiedFileList derived via timestamp fallback '
                        '(%d file(s))', tid, len(_own_files))
        _cp_mod_list = task.get('_checkpointModifiedFileList')
        if _cp_mod_list:
            _own_files = merge_file_changes(_cp_mod_list, _own_files)
        _own_files, truncated = bound_file_changes(_own_files)
        if truncated:
            task['modifiedFilesTruncated'] = True
        if _own_files:
            task['modifiedFileList'] = _own_files
            task['modifiedFiles'] = len(_own_files)

        _host_files = [entry for entry in _own_files if is_host_file_change(entry)]
        if _host_files and task.get('convId'):
            try:
                from lib.presence import record_files as _presence_record
                from lib.tasks_pkg.manager import task_user_id
                _presence_record(
                    project_path, task['convId'], _host_files,
                    user_id=int(task_user_id(task)),
                )
            except Exception as _pe:
                logger.debug('[Task:%s] presence record_files failed: %s', tid, _pe)

        if not fh.is_enabled():
            if _own_files:
                _files_evt = build_event(
                    EventType.ROUND_COMMITTED,
                    taskId=task['id'],
                    modifiedFileList=_own_files,
                    modifiedFiles=task.get('modifiedFiles'),
                    modifiedFilesTruncated=bool(task.get('modifiedFilesTruncated')),
                    **linear_event_fields,
                )
                try:
                    append_event(task, _files_evt)
                except Exception as _e:
                    logger.debug('[Task:%s] append_event for file-list '
                                 'round_committed failed: %s', tid, _e)
                _patch_turn_projection_with_file_list(task, _files_evt)
            elif linear_event_fields:
                try:
                    append_event(task, build_event(
                        EventType.ROUND_COMMITTED, taskId=task['id'], **linear_event_fields,
                    ))
                except Exception as _e:
                    logger.debug('[Task:%s] append_event for linear Git '
                                 'checkpoint failed: %s', tid, _e)
            return

        _tool_names: list[str] = []
        _rel_paths: list[str] | None = None
        try:
            _mods = get_modifications(project_path, conv_id=task.get('convId'), include_content=False) or []
            _summary = _rust_bridge.call(
                'commit_round.extract_turn_mod_summary',
                {'mods': _mods, 'task_id': task['id']},
                sanitize=True,
            )
            _tool_names = list(_summary.get('tool_names') or [])
            _rel_paths = list(_summary.get('rel_paths') or [])
        except Exception as _e:
            logger.debug('[Task:%s] async tool_names/rel_paths extraction failed: %s', tid, _e)

        fh_changes: list[dict] = []
        tracked_index: dict = {}
        with _fh_project_lock(project_path):
            prev_snap = fh.get_last_snapshot_id(project_path)
            _t0 = time.time()
            _snap_id = fh.make_snapshot(
                project_path,
                task_id=task['id'],
                conv_id=task.get('convId'),
                tool_names=_tool_names or None,
                summary=task.get('toolSummary'),
                rel_paths=_rel_paths or None,
            )
            _elapsed = time.time() - _t0
            if not _snap_id:
                logger.debug('[Task:%s] async make_snapshot returned no id (no-op or disabled) elapsed=%.2fs',
                             tid, _elapsed)
                if _own_files or linear_event_fields:
                    _no_snapshot_evt = build_event(
                        EventType.ROUND_COMMITTED,
                        taskId=task['id'],
                        modifiedFileList=_own_files or None,
                        modifiedFiles=(task.get('modifiedFiles') if _own_files else None),
                        modifiedFilesTruncated=bool(task.get('modifiedFilesTruncated')),
                        **linear_event_fields,
                    )
                    try:
                        append_event(task, _no_snapshot_evt)
                    except Exception as _e:
                        logger.debug('[Task:%s] append_event for no-snapshot '
                                     'round commit failed: %s', tid, _e)
                    _patch_turn_projection_with_file_list(task, _no_snapshot_evt)
                return

            try:
                fh_changes = fh.diff_name_status(project_path, prev_snap, _snap_id) or []
            except Exception as _e:
                logger.debug('[Task:%s] async diff_name_status fallback: %s', tid, _e)
                fh_changes = []
            try:
                tracked_index = _fh_load_tracked(project_path) or {}
            except Exception as _e:
                logger.debug('[Task:%s] async load_tracked fallback: %s', tid, _e)
                tracked_index = {}

        task['snapshotId'] = _snap_id
        task['gitSha'] = _snap_id
        if _elapsed > 1.0:
            logger.info('[Task:%s] async make_snapshot completed in %.2fs id=%s',
                        tid, _elapsed, _snap_id[:8])

        amend_evt = build_event(EventType.ROUND_COMMITTED, snapshotId=_snap_id, gitSha=_snap_id,
                                taskId=task['id'], **linear_event_fields)
        if task.get('modifiedFileList'):
            amend_evt['modifiedFileList'] = task['modifiedFileList']
            amend_evt['modifiedFiles'] = task.get('modifiedFiles')
            amend_evt['modifiedFilesTruncated'] = bool(task.get('modifiedFilesTruncated'))

        try:
            if fh_changes:
                _flt = _rust_bridge.call(
                    'commit_round.filter_fh_changes',
                    {
                        'fh_changes': fh_changes,
                        'tracked_index': tracked_index,
                        'own_task_id': task.get('id') or '',
                        'round_has_opaque_writer': round_has_opaque_writer,
                    },
                    sanitize=True,
                )
                if _flt.get('dropped'):
                    logger.info('[Task:%s] fh side-channel dropped %d path(s) '
                                'attributable to other concurrent task(s)',
                                tid, _flt['dropped'])
                if _flt.get('dropped_drift'):
                    logger.info('[Task:%s] fh side-channel dropped %d unattributed '
                                'path(s) on a round with no opaque writer',
                                tid, _flt['dropped_drift'])
                fh_changes = list(_flt.get('filtered') or [])
        except Exception as _e:
            logger.debug('[Task:%s] fh attribution filter failed: %s', tid, _e)

        try:
            if fh_changes:
                fh_root = ''
                try:
                    from lib.project_mod.config import _lock as _proj_lock
                    from lib.project_mod.config import _roots as _proj_roots
                    _abs_proj = os.path.abspath(project_path)
                    with _proj_lock:
                        for _rn, _rs in _proj_roots.items():
                            if os.path.abspath(_rs.get('path') or '') == _abs_proj:
                                fh_root = _rn
                                break
                except Exception as _re:
                    logger.debug('[Task:%s] fh_root lookup failed for %s: %s',
                                 tid, project_path, _re)

                _merged = _rust_bridge.call(
                    'commit_round.merge_fh_additions',
                    {
                        'existing': list(task.get('modifiedFileList') or []),
                        'fh_changes': fh_changes,
                        'fh_root': fh_root,
                    },
                    sanitize=True,
                )
                added = list(_merged.get('added') or [])
                if added:
                    existing, truncated = bound_file_changes(list(_merged.get('merged') or []))
                    if truncated:
                        task['modifiedFilesTruncated'] = True
                    task['modifiedFileList'] = existing
                    task['modifiedFiles'] = len(existing)
                    amend_evt['modifiedFileList'] = existing
                    amend_evt['modifiedFiles'] = len(existing)
                    amend_evt['modifiedFilesTruncated'] = bool(task.get('modifiedFilesTruncated'))
                    amend_evt['addedByGit'] = bound_file_changes(added)[0]
                    logger.info('[Task:%s] async file-history modifiedFileList '
                                'added %d file(s) missed by modifications.py '
                                '(root=%s)', tid, len(added), fh_root or '-')
        except Exception as _e:
            logger.debug('[Task:%s] async diff_name_status fallback: %s', tid, _e)

        try:
            append_event(task, amend_evt)
        except Exception as _e:
            logger.debug('[Task:%s] append_event for round_committed failed: %s', tid, _e)

        _patch_turn_projection_with_file_list(task, amend_evt)
    except Exception as e:
        logger.warning('[Task:%s] async make_snapshot failed: %s', tid, e, exc_info=True)


def _settlement_capture():
    """Share each checkout's successful capture within this settlement only."""
    captured = {}

    def capture(checkout):
        key = os.path.realpath(os.fspath(checkout))
        if key not in captured:
            from lib.project_mod.lanes import capture_working_tree
            captured[key] = capture_working_tree(checkout)
        return captured[key]

    return capture


def _save_written_lanes(task: dict, tid: str, *, capture=None) -> None:
    """Save uncommitted work of every lane this task wrote in."""
    try:
        from lib.project_mod.lanes import save_task_lanes
        saved = save_task_lanes(task, capture=capture)
    except Exception as error:
        logger.warning('[Task:%s] lane work save failed: %s', tid, error)
        return
    if saved:
        logger.info('[Task:%s] lane work saved: %s', tid, saved)
        _queue_lane_sync_advice(task, saved)


def _queue_lane_sync_advice(task: dict, saved: list[dict]) -> None:
    """Tell the next round about a trunk merge that needs its owner's resolution."""
    from lib.project_mod.integration_radar import queue_transient_advisory
    advisories = _rust_bridge.call(
        'commit_round.build_lane_sync_advisories', {'saved': list(saved or [])}, sanitize=True,
    )
    for item in advisories:
        queue_transient_advisory(task, item['key'], item['message'])


def _save_worker_workspaces(task: dict, tid: str, *, capture=None) -> None:
    """Save work in progress of every local checkout this task is bound to."""
    try:
        from lib.tasks_pkg.workspace_delivery import save_worker_workspaces
        saved = save_worker_workspaces(task, capture=capture)
    except Exception as error:
        logger.warning('[Task:%s] worker checkout save failed: %s', tid, error)
        return
    if saved:
        logger.info('[Task:%s] worker checkout work saved: %s', tid, saved)


def _patch_turn_projection_with_file_list(task: dict, amend_evt: dict) -> None:
    """Fold the derived file list into the settled turn-native projection."""
    file_list = amend_evt.get('modifiedFileList')
    conv_id = task.get('convId') or ''
    turn_id = task.get('_turnId') or ''
    if not (file_list and conv_id and turn_id):
        return
    try:
        from lib.turn_lifecycle import apply_commit_round_file_changes
        from lib.tasks_pkg.manager import task_user_id
        apply_commit_round_file_changes(
            conv_id, turn_id,
            files=file_list,
            modified_count=amend_evt.get('modifiedFiles'),
            truncated=bool(amend_evt.get('modifiedFilesTruncated')),
            task_id=str(task.get('id') or ''),
            user_id=task_user_id(task),
        )
    except Exception as error:
        logger.debug('[Task:%s] turn-projection file-changes fold failed: %s',
                     str(task.get('id') or ''), error)
