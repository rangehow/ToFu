"""Minimal job manifests and startup recovery for production capabilities (Rust-backed)."""

from __future__ import annotations

from typing import Callable, Iterable, Optional

from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['MANIFEST_NAME', 'write_manifest', 'read_manifest', 'resume_running_jobs']

MANIFEST_NAME = 'job.json'


def write_manifest(workdir: str, task: dict, *, fields: Iterable[str],
                   kind: str, state: str, log_label: str = 'Production') -> bool:
    if not workdir:
        return False
    fields_data = {k: task.get(k) for k in fields if task.get(k) is not None}
    try:
        res = _rust_call('production.jobs.write_manifest', {
            'workdir': workdir, 'fields_data': fields_data,
            'kind': kind, 'state': state,
        }, sanitize=True)
    except Exception as e:
        logger.warning('[%s] job manifest write failed (%s): %s',
                       log_label, task.get('task_id') or '?', e)
        return False
    if not res['ok'] and res.get('error'):
        logger.warning('[%s] job manifest write failed (%s): %s',
                       log_label, task.get('task_id') or '?', res['error'])
    return bool(res['ok'])


def read_manifest(workdir: str) -> Optional[dict]:
    return _rust_call('production.jobs.read_manifest', {'workdir': workdir})


def resume_running_jobs(jobs_dir: str, *, is_live: Callable[[str], bool],
                        respawn: Callable[[str, str, dict], None],
                        log_label: str = 'Production') -> int:
    scan = _rust_call('production.jobs.scan_running_manifests', {'jobs_dir': jobs_dir})
    if scan.get('error'):
        logger.warning('[%s] cannot scan jobs dir %s: %s', log_label, jobs_dir, scan['error'])
        return 0
    resumed = 0
    for entry in scan['entries']:
        task_id, workdir, manifest = entry['task_id'], entry['workdir'], entry['manifest']
        try:
            if is_live(task_id):
                continue
            respawn(task_id, workdir, manifest)
            resumed += 1
            logger.info('[%s] resumed interrupted job %s (kind=%s)',
                        log_label, task_id, manifest.get('kind'))
        except Exception as e:
            logger.warning('[%s] failed to resume job %s: %s',
                           log_label, task_id, e, exc_info=True)
    if resumed:
        logger.info('[%s] resumed %d interrupted job(s) on startup', log_label, resumed)
    return resumed
