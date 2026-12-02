"""Durable lead-audit telemetry: one compact JSONL stream kept outside the logs/ budget."""

from __future__ import annotations

from collections.abc import Mapping
import logging
import os
from pathlib import Path
import time

from lib.runtime._rust_bridge import call as _rust_call

LEAD_AUDIT_DIRNAME = 'lead-audit'
LEAD_AUDIT_RETENTION_DAYS = 7
_LEAD_CONVERSATION_PREFIX = 'coordinator-'
_LOGGER = logging.getLogger(__name__)


def is_lead_conversation(conv_id) -> bool:
    return isinstance(conv_id, str) and conv_id.startswith(_LEAD_CONVERSATION_PREFIX)


def _default_logs_dir() -> Path:
    from runtime_path_policy import get_runtime_base
    return Path(get_runtime_base()) / 'logs'


def stream_directory(logs_dir: str | os.PathLike[str] | None = None) -> Path:
    return Path(logs_dir if logs_dir is not None else _default_logs_dir()) / LEAD_AUDIT_DIRNAME


def record(kind: str, fields: Mapping, *, logs_dir: str | os.PathLike[str] | None = None,
           now: float | None = None) -> bool:
    try:
        moment = time.time() if now is None else float(now)
        res = _rust_call('logging_pkg.lead_audit_record', {
            'directory': str(stream_directory(logs_dir)), 'kind': kind, 'fields': dict(fields),
            'ts_ms': int(moment * 1000), 'day': time.strftime('%Y-%m-%d', time.localtime(moment)),
            'oldest_day': time.strftime('%Y-%m-%d', time.localtime(moment - LEAD_AUDIT_RETENTION_DAYS * 86_400)),
        }, sanitize=True)
        for path in res.get('removed') or ():
            _LOGGER.info('logging.retention_removed path=%s reason=lead_audit_retention_days', path)
        return True
    except Exception as error:
        _LOGGER.debug('[LeadAudit] record dropped kind=%s: %s', kind, type(error).__name__)
        return False


__all__ = ['LEAD_AUDIT_DIRNAME', 'LEAD_AUDIT_RETENTION_DAYS', 'is_lead_conversation', 'record', 'stream_directory']
