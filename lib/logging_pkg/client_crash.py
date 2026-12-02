"""lib/logging_pkg/client_crash.py — typed browser crash records and Watchdog signal."""

from __future__ import annotations

import json
from pathlib import Path
import time

from lib import client_report_store
from lib.error_envelope import BadRequest
from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)
CONTRACT = json.loads((Path(__file__).resolve().parents[2] / 'contracts' /
                       'client_crash_v1.schema.json').read_text(encoding='utf-8'))
RECORD_SCHEMA: str = CONTRACT['$id']
MAX_BODY_BYTES: int = CONTRACT['maxBodyBytes']
REPORTING_ENDPOINT_NAME: str = CONTRACT['reportingEndpointName']


def same_origin(report_url: str, *, origin_header: str, host: str) -> bool:
    return bool(_rust_call('logging_pkg.client_crash_same_origin', {
        'report_url': report_url or '', 'origin_header': origin_header or '', 'host': host or '',
    }))


def _store(owner: int, entry: dict) -> dict:
    record, meta = entry['record'], entry['log']
    client_report_store.append_report(record)
    (logger.warning if meta['level'] == 'warning' else logger.info)(
        '[client_crash] %s channel=%s page=%s reason=%s view=%s conversation=%s owner=%s',
        meta['classification'], meta['channel'], meta['page'],
        meta['reason'], meta['view'], meta['conversation'], owner)
    watchdog = entry.get('watchdog')
    if watchdog:
        try:
            from lib.router.watchdog.signals import report_client_crash
            report_client_crash(owner, page_instance_id=watchdog['page_instance_id'],
                                kind=watchdog['kind'], detail=watchdog['detail'], hint=watchdog['hint'])
        except Exception:
            logger.warning('[client_crash] Watchdog report failed page=%s owner=%s',
                           watchdog['page_instance_id'], owner, exc_info=True)
    return record


def record_client_report(owner: int, body, *, received_at: int | None = None) -> dict:
    res = _rust_call('logging_pkg.client_crash_prepare_client_report', {
        'owner': owner, 'body': body, 'received_at': received_at or int(time.time() * 1000),
    }, sanitize=True)
    if not res.get('ok'):
        raise BadRequest(res['message'], field=res['field'])
    return _store(owner, res['entry'])


def record_browser_reports(owner: int, upload, *, origin_header: str, host: str,
                           received_at: int | None = None) -> tuple[list[dict], int]:
    res = _rust_call('logging_pkg.client_crash_prepare_browser_reports', {
        'owner': owner, 'upload': upload, 'origin_header': origin_header or '',
        'host': host or '', 'received_at': received_at or int(time.time() * 1000),
    }, sanitize=True)
    if not res.get('ok'):
        raise BadRequest(res['message'], field=res['field'])
    return [_store(owner, e) for e in res['entries']], int(res['ignored'])


__all__ = ['CONTRACT', 'MAX_BODY_BYTES', 'RECORD_SCHEMA', 'REPORTING_ENDPOINT_NAME',
           'record_browser_reports', 'record_client_report', 'same_origin']
