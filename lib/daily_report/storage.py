"""Report storage + active-job tracking (validation, normalization, redaction in Rust)."""

import copy
import datetime as _dt
import os
import threading
import time

from lib.config_dir import config_path as _config_path
from lib.identity import require_user_id
from lib.json_store import JsonStoreReadError, read_json, update_json_atomic
from lib.log import get_logger
from lib.tool_results import credential_redaction

logger = get_logger(__name__)

_REPORTS_DIR = _config_path('daily_reports')
os.makedirs(_REPORTS_DIR, exist_ok=True)
_active_jobs: dict[tuple[int, str], dict] = {}
_jobs_lock = threading.Lock()


def _call(op, payload):
    from lib.knowledge._rust_bridge import call
    return call(op, payload)


def _owner_id(owner_user_id, *, context):
    return require_user_id(owner_user_id, context=context)


def _job_key(date_str, *, owner_user_id):
    return (_owner_id(owner_user_id, context='daily report job'), _parse_report_date(date_str).isoformat())


def _update_job(date_str, status, *, owner_user_id, progress=None, error=None):
    key = _job_key(date_str, owner_user_id=owner_user_id)
    with _jobs_lock:
        job = _active_jobs.setdefault(key, {'started_at': time.time()})
        job['status'] = status
        if progress is not None:
            job['progress'] = progress
        if error is not None:
            job['error'] = error


def _get_job(date_str, *, owner_user_id):
    key = _job_key(date_str, owner_user_id=owner_user_id)
    with _jobs_lock:
        job = _active_jobs.get(key)
        return dict(job) if job else None


def _clear_job(date_str, *, owner_user_id):
    key = _job_key(date_str, owner_user_id=owner_user_id)
    with _jobs_lock:
        _active_jobs.pop(key, None)


def _reports_dir_for_owner(*, owner_user_id):
    return os.path.join(_REPORTS_DIR, str(_owner_id(owner_user_id, context='daily report storage')))


def _report_path(date_str, *, owner_user_id):
    _parse_report_date(date_str)
    return os.path.join(_reports_dir_for_owner(owner_user_id=owner_user_id), f'{date_str}.json')


def _parse_report_date(date_str):
    if not isinstance(date_str, str):
        raise ValueError('report date must use YYYY-MM-DD')
    p = _call('daily_report_validate_report_date', {'date': date_str})
    return _dt.date(p['year'], p['month'], p['day'])


def _is_report_date(date_str):
    return isinstance(date_str, str) and bool(_call('daily_report_is_report_date', {'date': date_str}))


def _normalize_report(report):
    return _call('daily_report_normalize_report', {'report': report}) if isinstance(report, dict) else None


def _without_key_shapes(value):
    return _call('daily_report_redact_key_shapes', {'value': value})


def _credential_redactor(owner_id):
    # Resolved before the report's file lock: a rebuild may read storage.
    return credential_redaction.known_credential_redactor(owner_user_id=owner_id)


def _prepare_payload(date_str, report_data, redactor):
    if not isinstance(report_data, dict):
        raise TypeError('daily report payload must be a dict')
    return _call('daily_report_prepare_payload', {
        'date': date_str, 'report_data': redactor.redact_value(report_data),
        'generated_at': int(time.time() * 1000),
    })


def _invalidate_calendar(date_str, *, owner_user_id):
    from .calendar_overview import invalidate
    parsed = _parse_report_date(date_str)
    invalidate(_owner_id(owner_user_id, context='daily report calendar'), parsed.year, parsed.month)


def _log_saved(date_str, payload, *, owner_user_id):
    owner_id = _owner_id(owner_user_id, context='daily report storage')
    logger.info('[DailyReport] Saved report for owner=%d date=%s (%d items)',
                owner_id, date_str, len(payload.get('streams', payload.get('tasks', []))))
    _invalidate_calendar(date_str, owner_user_id=owner_id)


def _atomic_write(date_str, owner_user_id, context, fn, default=None):
    owner_id = _owner_id(owner_user_id, context=context)
    path = _report_path(date_str, owner_user_id=owner_id)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    redactor = _credential_redactor(owner_id)
    payload = update_json_atomic(
        path, lambda current: fn(current, path, redactor),
        default=copy.deepcopy(default), strict=True, indent=2, mode=0o600,
    )
    if payload is not None:
        _log_saved(date_str, payload, owner_user_id=owner_id)
    return payload


def _save_report(date_str, report_data, *, owner_user_id):
    return _atomic_write(
        date_str, owner_user_id, 'daily report save',
        lambda _cur, _p, red: _prepare_payload(date_str, report_data, red),
    )


def _save_generated_report(date_str, report_data, *, owner_user_id):
    def _merge(current, path, redactor):
        if current is None:
            return _prepare_payload(date_str, report_data, redactor)
        if not isinstance(current, dict):
            raise JsonStoreReadError(f'daily report is not a JSON object: {path}')
        merged = _call('daily_report_merge_manual_state', {'result': report_data, 'existing': current})
        return _prepare_payload(date_str, merged, redactor)

    return _atomic_write(date_str, owner_user_id, 'daily report generated save', _merge)


def _update_report(date_str, mutator, *, owner_user_id, default=None):
    def _mutate(current, path, redactor):
        if current is not None and not isinstance(current, dict):
            raise JsonStoreReadError(f'daily report is not a JSON object: {path}')
        updated = mutator(copy.deepcopy(current))
        return None if updated is None else _prepare_payload(date_str, updated, redactor)

    return _atomic_write(date_str, owner_user_id, 'daily report update', _mutate, default=default)


def _load_report(date_str, *, owner_user_id):
    owner_id = _owner_id(owner_user_id, context='daily report load')
    report = read_json(_report_path(date_str, owner_user_id=owner_id), default=None)
    if report is not None and not isinstance(report, dict):
        logger.warning('[DailyReport] Ignoring non-object report for %s', date_str)
        return None
    return _normalize_report(report)
