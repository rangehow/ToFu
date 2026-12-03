"""Fail-closed Project Brain cutover and active-work restart reconciliation."""
from __future__ import annotations

import os
import time

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger
from lib.storage import get_storage_client
from lib.storage.port import query_many
from runtime_guards import storage_backup_timeout_seconds

logger = get_logger(__name__)
_REPAIR_NAMESPACE = 'project_brain.repairs.v1'
_RESTART_CANCEL_REPAIR = 'restart-drain-cancelled-to-interrupted'


def ensure_project_brain_cutover() -> dict:
    client = get_storage_client(write=True)
    if client.query('project_brain.cutover.status', {}).get('complete'):
        return {'complete': True, 'alreadyComplete': True}
    backend = str(client.health(deadline=5.0).get('backend') or '')
    if backend == 'sqlite':
        backup = client.maintenance('system.backup', deadline=float(storage_backup_timeout_seconds()))
        if not isinstance(backup, dict) or not backup.get('ok', True):
            raise RuntimeError('Project Brain pre-cutover backup failed')
    elif backend == 'postgres':
        if os.environ.get('TOFU_PROJECT_BRAIN_CUTOVER_BACKUP_CONFIRMED', '').strip() != '1':
            raise RuntimeError('Set TOFU_PROJECT_BRAIN_CUTOVER_BACKUP_CONFIRMED=1 only after '
                               'the platform PostgreSQL backup has completed')
    else:
        raise RuntimeError(f'Unsupported Project Brain cutover backup backend: {backend}')
    result = client.command('project_brain.cutover', {}, 'project-brain-cutover-v1', deadline=120.0)
    if not result.get('verified') or not client.query('project_brain.cutover.status', {}).get('complete'):
        raise RuntimeError('Project Brain cutover verification failed')
    return {'complete': True, **result}


def _replayed_task(task) -> dict:
    return _rb.invoke('conversations_ext', 'replayed_task_projection', task=dict(task or {}))


def repair_restart_cancelled_work_items() -> int:
    from lib.tasks_pkg.workspace_delivery import RESTART_INTERRUPTED, workspace_outcome
    client = get_storage_client(write=True)
    if client.query('record.get', {'namespace': _REPAIR_NAMESPACE, 'key': _RESTART_CANCEL_REPAIR}):
        return 0
    repaired, cursor = 0, None
    while True:
        req = {'include_cancelled': True, **({'cursor': cursor} if cursor is not None else {})}
        snapshot = client.maintenance('project_brain.recovery.snapshot', req, deadline=30.0)
        if not snapshot.get('includesCancelled'):
            logger.warning('[ProjectBrain] storage cannot list cancelled work; restart-cancel repair waits for a newer authority')
            return repaired
        cands = _rb.invoke('domain_batch2_ops', 'extract_cancelled_recovery_candidates', snapshot=snapshot)
        answers = query_many(client, [('task_results.replay_get', {
            'key': str(c['work'].get('taskId') or ''), 'user_id': c['owner_user_id'],
            'include_terminal_payload': False, 'include_metadata': True}) for c in cands])
        for c, task in zip(cands, answers):
            if isinstance(task, BaseException):
                raise task
            if not task or workspace_outcome(_replayed_task(task)) != RESTART_INTERRUPTED:
                continue
            wid = str(c['work'].get('id') or '')
            res = client.command('project_brain.work.finish', {
                'owner_user_id': c['owner_user_id'], 'project_key': c['project_key'],
                'work_id': wid, 'status': RESTART_INTERRUPTED,
                'result_summary': str(c['work'].get('resultSummary') or '')}, f'project-work-restart-repair:{wid}')
            if (res or {}).get('event'):
                repaired += 1
        step = _rb.invoke('domain_batch2_ops', 'validate_recovery_next_cursor', snapshot=snapshot, cursor=cursor)
        if step['done']:
            break
        cursor = step['next_cursor']
    client.command('record.put', {
        'namespace': _REPAIR_NAMESPACE, 'key': _RESTART_CANCEL_REPAIR, 'expected_version': 0,
        'value': {'version': 1, 'repaired': repaired, 'completedAt': time.time()},
    }, f'project-brain-repair:{_RESTART_CANCEL_REPAIR}')
    if repaired:
        logger.warning('[ProjectBrain] relabelled %d restart-drained work item(s) cancelled -> interrupted', repaired)
    return repaired


def recover_active_work_items() -> int:
    from lib.tasks_pkg.workspace_delivery import (
        RESTART_INTERRUPTED, record_task_workspace_intents, work_result_summary, workspace_outcome)
    try:
        repair_restart_cancelled_work_items()
    except Exception:
        logger.warning('[ProjectBrain] restart-cancel repair deferred', exc_info=True)
    client = get_storage_client(write=True)
    recovered, checkouts, cursor, page_number = 0, {}, None, 0
    while True:
        page_number += 1
        started = time.monotonic()
        snapshot = client.maintenance('project_brain.recovery.snapshot',
                                      {'cursor': cursor} if cursor is not None else {}, deadline=30.0)
        logger.info('[ProjectBrain] recovery snapshot page=%d elapsed=%.3fs projects=%d more=%s',
                    page_number, time.monotonic() - started,
                    len(snapshot.get('projects') or ()), bool(snapshot.get('capped')))
        step = _rb.invoke('domain_batch2_ops', 'validate_recovery_next_cursor', snapshot=snapshot, cursor=cursor)
        active = {(r['owner_user_id'], r['project_key'], r['work_id']): r['task_id']
                  for r in _rb.invoke('conversations_ext', 'extract_recovery_active_work', snapshot=snapshot)}
        answers = query_many(client, [('task_results.replay_get', {
            'key': tid, 'user_id': uid, 'include_terminal_payload': False, 'include_metadata': True,
        }) for (uid, _pk, _wid), tid in active.items()])
        for ((uid, pkey, wid), tid), task in zip(active.items(), answers):
            if isinstance(task, BaseException):
                raise task
            task = _replayed_task(task)
            status = workspace_outcome(task)
            summary = _rb.invoke('conversations_ext', 'recovery_finish_summary',
                                 status=status, error=(task or {}).get('error'))
            rec_task = dict(task or {}, id=tid, _userId=uid, config=dict((task or {}).get('config') or {}, projectPath=pkey))
            try:
                receipt = record_task_workspace_intents(rec_task, pkey, checkouts=checkouts)
                if receipt and (receipt.get('errors') or receipt.get('status') == 'error'):
                    raise RuntimeError('Workspace terminal intent remains unacknowledged')
            except Exception as exc:
                logger.warning('[ProjectBrain] recovery intent pending work=%s task=%s: %s', wid, tid, exc)
                continue
            if status == RESTART_INTERRUPTED:
                logger.info('[ProjectBrain] work=%s task=%s paused by the restart; left active for its resumed attempt', wid, tid)
                continue
            if delivery := work_result_summary(rec_task):
                summary = summary[:3000] + '\n' + delivery
            client.command('project_brain.work.finish', {
                'owner_user_id': uid, 'project_key': pkey, 'work_id': wid,
                'status': status, 'result_summary': summary[:4000]}, f'project-work-recovery:{wid}')
            recovered += 1
        if step['done']:
            break
        cursor = step['next_cursor']
    from lib.project_dispatch.recovery import recover_persisted_dispatch
    recover_persisted_dispatch(client=client)
    from lib.conversations.coordinator_reports import recover_pending_reports
    recover_pending_reports(client=client)
    if recovered:
        logger.warning('[ProjectBrain] terminally reconciled %d orphaned work item(s)', recovered)
    return recovered


__all__ = ['ensure_project_brain_cutover', 'recover_active_work_items', 'repair_restart_cancelled_work_items']
