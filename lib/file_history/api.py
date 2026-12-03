"""Public API for the file-history package (Rust-backed).

Mutation entry points are serialised with the per-project ``RLock`` from
:mod:`lib.file_history.store`. All path normalization, snapshot planning,
history/diff queries, and external-edit scanning run in pure-Rust
``tofu-core-utils`` while anchored target writes continue through
:mod:`lib.project_mod.undo_filesystem`.
"""
from __future__ import annotations

import os

from lib.error_envelope import _rust_bridge, from_exception
from lib.file_history import store as _store
from lib.file_history.store import (
    append_snapshot_record,
    backup_blob_path,
    ensure_store,
    find_latest_snapshot_id_by_metadata,
    find_snapshot_with_previous,
    highest_version,
    latest_snapshot_id,
    load_tracked,
    maybe_compact_store,
    read_blob,
    save_tracked,
    stage_backup,
    tracked_index_lock,
    with_project_lock,
)
from lib.log import get_logger
from lib.project_mod import undo_filesystem
from lib.project_mod.modifications import FileHistoryFault

logger = get_logger(__name__)
_DISABLED_WARNED = False


def is_enabled() -> bool:
    """Honour ``TOFU_FILE_HISTORY``. Default ``1`` (enabled)."""
    flag = (os.environ.get('TOFU_FILE_HISTORY') or '1').strip().lower()
    if flag in ('0', 'false', 'no', 'off'):
        global _DISABLED_WARNED
        if not _DISABLED_WARNED:
            logger.info('[FileHistory] disabled via TOFU_FILE_HISTORY=%s', flag)
            _DISABLED_WARNED = True
        return False
    return True


def probe_enabled() -> bool:
    """External-edit probe gate. ``TOFU_FILE_HISTORY_PROBE`` (default 1)."""
    return (os.environ.get('TOFU_FILE_HISTORY_PROBE') or '1').strip().lower() not in (
        '0', 'false', 'no', 'off',
    )


def _log_call(op: str, base_path: str, **extra):
    return _rust_bridge.call(op, {
        'base_path': os.path.abspath(base_path),
        'max_record_bytes': _store.MAX_SNAPSHOT_RECORD_BYTES,
        'max_tail_bytes': _store.MAX_SNAPSHOT_TAIL_BYTES,
        **extra,
    })


def _normalize_rel(base_path: str, rel_path: str) -> str | None:
    norm = _rust_bridge.call('fh_normalize_rel', {
        'base_path': os.path.abspath(base_path), 'rel_path': rel_path,
    })
    if norm is None:
        logger.debug('[FileHistory] refusing path outside project root: %s', rel_path)
    return norm


@with_project_lock
def track_edit(base_path: str, rel_path: str, *, message_id: str | None = None,
               pre_content: bytes | str | None = None, task_id: str | None = None) -> int | None:
    if not is_enabled() or not rel_path:
        return None
    rel = _normalize_rel(base_path, rel_path)
    if rel is None:
        return None
    try:
        ensure_store(base_path)
        v = stage_backup(base_path, rel, explicit_content=pre_content, task_id=task_id or message_id)
        if v is not None:
            logger.debug('[FileHistory] track_edit %s → v%d (msg=%s task=%s explicit=%s)',
                         rel, v, (message_id or '-')[:8], task_id or '-', pre_content is not None)
        return v
    except Exception as e:
        logger.warning('[FileHistory] track_edit failed for %s: %s', rel, e)
        return None


@with_project_lock
def make_snapshot(base_path: str, *, task_id: str | None, conv_id: str | None = None,
                  message_id: str | None = None, tool_names: list[str] | None = None,
                  summary: str | None = None, rel_paths: list[str] | None = None,
                  external: bool = False, redo_of: str | None = None) -> str | None:
    if not is_enabled() or not os.path.isdir(base_path):
        return None
    try:
        ensure_store(base_path)
        if rel_paths:
            for norm in _rust_bridge.call('fh_normalize_rel_list', {
                'base_path': os.path.abspath(base_path), 'rel_paths': list(rel_paths),
            }):
                stage_backup(base_path, norm, task_id=task_id)

        record = _rust_bridge.call('fh_build_snapshot_record', {
            'tracked': load_tracked(base_path), 'task_id': task_id, 'conv_id': conv_id,
            'message_id': message_id, 'tool_names': list(tool_names or []),
            'summary': summary, 'external': bool(external), 'redo_of': redo_of,
        })
        if record is None:
            logger.debug('[FileHistory] make_snapshot: no tracked files (task=%s)', task_id)
            return None

        snapshot_count = append_snapshot_record(base_path, record)
        snap_id = record['id']
        logger.info('[FileHistory] snapshot %s task=%s conv=%s files=%d%s',
                    snap_id[:8], task_id or '-', conv_id or '-',
                    len(record.get('files') or {}), ' external' if external else '')
        maybe_compact_store(base_path, snapshot_count)
        return snap_id
    except Exception as e:
        logger.warning('[FileHistory] make_snapshot failed task=%s: %s', task_id, e, exc_info=True)
        return None


def list_history(base_path: str, *, path: str | None = None, limit: int = 20) -> list[dict]:
    if not is_enabled():
        return []
    try:
        return _log_call('fh_list_history', base_path, path=path, limit=int(limit))
    except Exception as e:
        logger.warning('[FileHistory] list_history failed: %s', e)
        return []


def find_latest_snapshot_id(base_path: str, *, task_id: str | None = None, conv_id: str | None = None) -> str | None:
    if not is_enabled() or (not task_id and not conv_id):
        return None
    try:
        return find_latest_snapshot_id_by_metadata(base_path, task_id=task_id, conv_id=conv_id)
    except Exception as error:
        logger.debug('[FileHistory] latest metadata lookup failed: %s', error)
        return None


def diff_name_status(base_path: str, from_id: str | None, to_id: str | None) -> list[dict]:
    if not is_enabled() or not to_id:
        return []
    try:
        return _log_call('fh_diff_name_status', base_path, from_id=from_id, to_id=to_id)
    except Exception as e:
        logger.debug('[FileHistory] diff_name_status %s..%s failed: %s', from_id, to_id, e)
        return []


def _fault_row(rel: str, error: BaseException) -> dict:
    return {'path': rel, 'reason': FileHistoryFault.reason(error), 'refused': False}


def _restore_target(base_path: str, rel: str) -> str:
    return str(_rust_bridge.call('fh_restore_target', {
        'base_path': os.path.abspath(base_path), 'rel': rel,
    }))


def _restore_one(base_path: str, rel: str, version: int) -> tuple[bool, str]:
    try:
        target = _restore_target(base_path, rel)
        if version < 0:
            raise ValueError('Invalid backup version')
        if version == 0:
            return True, 'deleted' if undo_filesystem.remove_file(base_path, target) else 'already_absent'
        blob = read_blob(base_path, rel, version)
        if blob is None:
            return False, f'no backup for v{version}'
        undo_filesystem.write_file(base_path, target, blob)
        undo_filesystem.touch_file(base_path, target)
        return True, 'restored'
    except ValueError as error:
        logger.debug('[FileHistory] unsafe restore refused for %s: %s', rel, error)
        return False, f'restore refused: {error}'


def _apply_restore_plan(base_path: str, entries: list[dict], op_label: str) -> tuple[list[dict], list[dict]]:
    applied: list[dict] = []
    failed: list[dict] = []
    for item in entries:
        rel = item['path']
        try:
            ok, action = _restore_one(base_path, rel, int(item['version']))
            (applied if ok else failed).append(
                {'path': rel, 'action': action} if ok else {'path': rel, 'reason': action, 'refused': True},
            )
        except Exception as e:
            failed.append(_fault_row(rel, e))
            logger.warning('[FileHistory] %s %s failed: %s', op_label, rel, e, exc_info=True)
    return applied, failed


@with_project_lock
def rewind_to(base_path: str, snapshot_id: str) -> dict:
    result: dict = {'ok': False, 'snapshotId': snapshot_id, 'files': [], 'failed': []}
    if not is_enabled() or not snapshot_id:
        result.update(error='disabled or empty snapshot_id', refused=True)
        return result
    try:
        target, prior_snapshot = find_snapshot_with_previous(base_path, snapshot_id)
        if not target:
            result.update(error='snapshot not found', refused=True)
            return result
        plan = _rust_bridge.call('fh_plan_rewind', {'target': target, 'prior': prior_snapshot})
        applied, failed = _apply_restore_plan(base_path, plan['entries'], 'rewind')
        result.update(ok=not failed, files=applied, failed=failed, hadPriorSnapshot=bool(plan['hadPriorSnapshot']))
        if failed:
            result['error'] = 'Some files could not be safely rewound'
        logger.info('[FileHistory] rewind to=%s applied=%d failed=%d', snapshot_id[:8], len(applied), len(failed))
        return result
    except Exception as e:
        logger.warning('[FileHistory] rewind_to %s failed: %s',
                       snapshot_id[:8] if snapshot_id else '-', e, exc_info=True)
        result['error'] = from_exception(e, context='file-history-rewind', source='file-history')
        return result


@with_project_lock
def restore_from(base_path: str, snapshot_id: str) -> dict:
    result: dict = {'ok': False, 'snapshotId': snapshot_id, 'files': [], 'failed': []}
    if not is_enabled() or not snapshot_id:
        result.update(error='disabled or empty snapshot_id', refused=True)
        return result
    try:
        target, prior_snapshot = find_snapshot_with_previous(base_path, snapshot_id)
        if not target:
            result.update(error='snapshot not found', refused=True)
            return result
        target_files = target.get('files') or {}
        plan = _rust_bridge.call('fh_plan_restore', {'target': target, 'prior': prior_snapshot})
        applied, failed = _apply_restore_plan(base_path, plan['entries'], 'restore_from')

        with tracked_index_lock(base_path):
            tracked = load_tracked(base_path)
            confirmed: list[dict] = []
            for item in applied:
                rel = item['path']
                v_int = int(target_files[rel] or 0)
                entry = {**(tracked.get(rel) or {}), 'highest_version': highest_version(tracked.get(rel) or {})}
                if v_int == 0:
                    tracked[rel] = {**entry, 'latest_version': 0, 'deleted': True, 'mtime': 0, 'size': 0}
                else:
                    try:
                        st = undo_filesystem.stat_file(base_path, _restore_target(base_path, rel))
                        if st is None:
                            raise ValueError('Restored file disappeared')
                        tracked[rel] = {**entry, 'latest_version': v_int, 'deleted': False,
                                        'mtime': st.st_mtime, 'size': st.st_size}
                    except ValueError as error:
                        failed.append({'path': rel, 'reason': str(error), 'refused': True})
                        continue
                    except (OSError, NotImplementedError) as error:
                        failed.append(_fault_row(rel, error))
                        logger.warning('[FileHistory] restored %s cannot be confirmed: %s', rel, error, exc_info=True)
                        continue
                confirmed.append(item)
            applied = confirmed
            if applied:
                save_tracked(base_path, tracked)

        result.update(files=applied, failed=failed)
        if failed:
            result['error'] = 'Some files could not be safely restored'
            return result

        new_id = make_snapshot(
            base_path, task_id=target.get('taskId'), conv_id=target.get('convId'),
            tool_names=target.get('tools') or [], summary=f'redo-of {snapshot_id[:8]}', redo_of=snapshot_id,
        )
        result.update(ok=True, newSnapshotId=new_id)
        logger.info('[FileHistory] restore_from %s applied=%d failed=%d new=%s',
                    snapshot_id[:8], len(applied), len(failed), (new_id or '-')[:8])
        return result
    except Exception as e:
        logger.warning('[FileHistory] restore_from %s failed: %s',
                       snapshot_id[:8] if snapshot_id else '-', e, exc_info=True)
        result['error'] = from_exception(e, context='file-history-restore', source='file-history')
        return result


def _disk_matches_last_backup(base_path: str, rel: str, info: dict, abs_p: str) -> bool:
    return bool(_rust_bridge.call('fh_disk_matches_last_backup', {
        'base_path': os.path.abspath(base_path), 'rel_path': rel, 'info': info, 'abs_p': abs_p,
    }))


@with_project_lock
def detect_external_edits(base_path: str, *, message_id: str | None = None,
                          known_task_ids: set[str] | None = None) -> dict:
    out: dict = {'committed': False, 'snapshotId': None, 'files': [], 'siblingFiles': []}
    if not is_enabled() or not probe_enabled():
        return out
    try:
        tracked = load_tracked(base_path)
        if not tracked:
            return out
        scan = _rust_bridge.call('fh_scan_external_edits', {
            'base_path': os.path.abspath(base_path), 'tracked': tracked,
            'known_task_ids': sorted(known_task_ids or ()),
        })
        drifted = [rel for rel in scan['missingDrift'] if stage_backup(base_path, rel) is not None]
        sibling = list(scan['missingSibling'])
        reconcile: dict[str, dict] = {}
        for item in scan['statDrifted']:
            rel = item['path']
            if _disk_matches_last_backup(base_path, rel, tracked[rel], item['absPath']):
                reconcile[rel] = {'size': item['size'], 'mtime': item['mtime']}
            elif item['attributed']:
                sibling.append({'path': rel, 'taskId': item['writer']})
            elif stage_backup(base_path, rel) is not None:
                drifted.append(rel)

        if reconcile:
            try:
                with tracked_index_lock(base_path):
                    rec = _rust_bridge.call('fh_reconcile_tracked_stats', {
                        'fresh': load_tracked(base_path), 'reconcile': reconcile,
                    })
                    if rec['changed']:
                        save_tracked(base_path, rec['tracked'])
                if rec['changed']:
                    logger.debug('[FileHistory] reconciled stat for %d byte-identical file(s) (no drift)',
                                 len(reconcile))
            except Exception as _e:
                logger.debug('[FileHistory] stat reconcile failed: %s', _e)

        if sibling:
            out['siblingFiles'] = sibling
            logger.info('[FileHistory] %d drifted file(s) attributed to concurrent Tofu task(s) — not external',
                        len(sibling))
        if not drifted:
            return out
        snap_id = make_snapshot(
            base_path, task_id=None, conv_id=None, message_id=message_id,
            tool_names=['external_edit'], summary=f'External drift to {len(drifted)} file(s)', external=True,
        )
        out.update(committed=bool(snap_id), snapshotId=snap_id, files=drifted)
        if snap_id:
            logger.info('[FileHistory] external-edit captured: %d file(s) snap=%s', len(drifted), snap_id[:8])
        return out
    except Exception as e:
        logger.warning('[FileHistory] detect_external_edits failed: %s', e)
        return out


def get_last_snapshot_id(base_path: str) -> str | None:
    try:
        return latest_snapshot_id(base_path)
    except Exception as e:
        logger.debug('[FileHistory] get_last_snapshot_id failed: %s', e)
        return None


def diff_text(base_path: str, from_id: str | None, to_id: str | None,
              *, path: str | None = None, max_chars: int = 100_000) -> str:
    if not is_enabled() or not to_id:
        return ''
    return str(_log_call('fh_diff_text', base_path,
                         from_id=from_id, to_id=to_id, path=path, max_chars=int(max_chars)))


_BACKUP_BLOB_PATH = backup_blob_path
