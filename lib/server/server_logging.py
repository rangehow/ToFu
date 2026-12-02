"""Logging runtime construction (extracted from server.py)."""

from copy import copy
import logging
import os
import queue as _queue_mod
import re
import sys
import threading
import time
from logging.handlers import (
    QueueHandler,
    QueueListener,
    RotatingFileHandler,
    TimedRotatingFileHandler,
)

from lib.incident_journal import IncidentJournalHandler
from lib.log import LogContextFilter
from lib.logging_pkg.log_aggregates import FingerprintHandler
from lib.logging_pkg.log_policy import (
    LOG_FILE_MODE,
    STREAM_POLICIES,
    stream_backup_count,
    stream_family_budget_bytes,
    stream_max_bytes,
)
from lib.logging_pkg.log_rate_limit import DuplicateCoalescingFilter
from lib.logging_pkg.log_record_values import BoundedFormatter
from lib.logging_pkg.log_retention import (
    NumberedRotationRetentionMixin,
    current_day_start,
    ensure_private_log_directory,
    log_removal,
)
from lib.logging_pkg.log_shared_rotation import SharedRotationMixin
from lib.logging_pkg.log_signals import LogBudgetFilter
from lib.runtime._rust_bridge import call as _rust_call

_LOG_FMT = ('%(asctime)s [%(levelname)s] %(name)s [%(threadName)s]: '
            '%(tofu_correlation_prefix)s%(tofu_coalesce_note)s%(message)s')
_LOG_DATEFMT = '%Y-%m-%d %H:%M:%S'
_MAILBOX_CORRELATION_EVENTS = frozenset({'swarm_mailbox_retirement', 'mailbox_input_rejection'})


class _SinkFormatter(BoundedFormatter):
    """Persist opted-in mailbox correlation only at the physical text sink."""

    def format(self, record):
        if getattr(record, 'tofu_event_name', '') in _MAILBOX_CORRELATION_EVENTS:
            record = copy(record)
            record.tofu_correlation_prefix = _rust_call(
                'server.logging.format_mailbox_correlation_prefix', {
                    'fields': getattr(record, 'tofu_event_fields', {}) or {},
                    'process': record.process if type(record.process) is int and 0 < record.process < 2**63 else None,
                    'existing_prefix': getattr(record, 'tofu_correlation_prefix', ''),
                }, sanitize=True,
            )
        return super().format(record)


_BIZ_PREFIXES = ('lib.', 'routes.', 'server', 'tofu_search', 'tofu.')


class _BizOnly(logging.Filter):
    def filter(self, record):
        return record.name.startswith(_BIZ_PREFIXES)


class _VendorOnly(logging.Filter):
    def filter(self, record):
        return (not record.name.startswith(_BIZ_PREFIXES)
                and not record.name.startswith('frontend')
                and record.name != 'werkzeug'
                and record.name != 'hypercorn'
                and not record.name.startswith('hypercorn.'))


class _FrontendOnly(logging.Filter):
    def filter(self, record):
        return record.name == 'frontend' or record.name.startswith('frontend.')


class _BizAndServerOnly(logging.Filter):
    def filter(self, record):
        return (record.name.startswith(_BIZ_PREFIXES)
                or record.name == 'hypercorn'
                or record.name.startswith('hypercorn.'))


class _AccessOnly(logging.Filter):
    def filter(self, record):
        return record.name == 'hypercorn.access' or record.name == 'werkzeug'


class _QuietPollFilter(logging.Filter):
    _NOISY_PATH_PREFIXES = (
        '/api/health', '/api/live', '/api/ready', '/api/v1/health',
        '/api/browser/commands', '/api/browser/poll',
        '/api/v1/push/poll', '/api/v1/conversations/sync',
        '/api/v4/conversations/',
        '/api/v1/project/brain/summary', '/api/v1/tasks/events',
        '/health/quiescence',
    )
    _REQUEST_STATUS_RE = re.compile(
        r'"(GET|POST|PUT|PATCH|DELETE|OPTIONS|HEAD)\s+([^\s?"]+)[^"]*"\s+(\d{3})\b')

    def __init__(self):
        super().__init__()
        self._lock = threading.Lock()
        self._poll_failure_counts: dict[str, int] = {}
        self._poll_failure_last_emit: dict[str, float] = {}

    def _allow_poll_failure_checkpoint(self, key: str) -> bool:
        now = time.monotonic()
        with self._lock:
            count = self._poll_failure_counts.get(key, 0) + 1
            self._poll_failure_counts[key] = count
            last = self._poll_failure_last_emit.get(key, 0.0)
            allowed = count <= 2 or (count & (count - 1)) == 0 or now - last >= 300.0
            if allowed:
                self._poll_failure_last_emit[key] = now
            return allowed

    def filter(self, record):
        match = self._REQUEST_STATUS_RE.search(record.getMessage())
        if match:
            method, path, status = match.groups()
            if (status.startswith(('2', '3'))
                    and any(path.startswith(prefix) for prefix in self._NOISY_PATH_PREFIXES)
                    and (not path.startswith('/api/v4/conversations/') or method in ('GET', 'HEAD'))):
                return False
            if method == 'POST' and path == '/api/browser/poll' and status.startswith('4'):
                return self._allow_poll_failure_checkpoint(f'{method}:{path}:{status}')
            if path in ('/api/health', '/api/live', '/api/ready', '/api/v1/health') and status.startswith(('4', '5')):
                return self._allow_poll_failure_checkpoint(f'{method}:{path}:{status}')
        return True


class _PrivateLogFileMixin:
    """Force every active handler inode to the policy's owner-only mode."""

    def _open(self):
        stream = super()._open()
        try:
            os.fchmod(stream.fileno(), LOG_FILE_MODE)
        except (AttributeError, OSError):
            try:
                os.chmod(self.baseFilename, LOG_FILE_MODE)
            except OSError:
                pass
        return stream


class _PrivateRotatingFileHandler(
        SharedRotationMixin, NumberedRotationRetentionMixin,
        _PrivateLogFileMixin, RotatingFileHandler):
    pass


class _SizeAndTimeRotatingFileHandler(
        SharedRotationMixin, _PrivateLogFileMixin, TimedRotatingFileHandler):
    """Daily rotation with a per-file ceiling and a whole-family budget."""

    def __init__(self, filename, *, max_bytes, total_budget_bytes, **kwargs):
        self.maxBytes = max(0, int(max_bytes))
        self.totalBudgetBytes = max(0, int(total_budget_bytes))
        super().__init__(filename, **kwargs)
        self._prune_total_budget()

    def shouldRollover(self, record):
        if super().shouldRollover(record):
            return 1
        if self.maxBytes <= 0:
            return 0
        if self.stream is None:
            self.stream = self._open()
        self.stream.seek(0, os.SEEK_END)
        rendered = '%s\n' % self.format(record)
        encoding = self.encoding or 'utf-8'
        try:
            incoming = len(rendered.encode(encoding, errors='replace'))
        except LookupError:
            incoming = len(rendered.encode('utf-8', errors='replace'))
        return 1 if self.stream.tell() + incoming >= self.maxBytes else 0

    def rotation_filename(self, default_name):
        candidate = super().rotation_filename(default_name)
        if not os.path.exists(candidate):
            return candidate
        try:
            existing = os.listdir(os.path.dirname(candidate) or '.')
        except OSError:
            existing = [os.path.basename(candidate)]
        return _rust_call('server.logging.select_rotation_filename', {
            'candidate': candidate, 'existing_names': existing, 'fallback_ns': time.time_ns(),
        })

    def doRollover(self):
        super().doRollover()
        self._prune_total_budget()

    def getFilesToDelete(self):
        """The stock backup-count expiry, minus chunks of the current day."""
        today = current_day_start(time.time())
        entries = []
        for path in super().getFilesToDelete():
            try:
                entries.append({'path': path, 'mtime': os.lstat(path).st_mtime})
            except OSError:
                continue
        if not entries:
            return []
        return _rust_call('server.logging.filter_expired_before_today', {
            'entries': entries, 'today': today,
        })

    def _prune_total_budget(self):
        """Delete oldest rotated chunks until the family fits its budget."""
        if self.totalBudgetBytes <= 0:
            return
        directory = os.path.dirname(self.baseFilename) or '.'
        prefix = os.path.basename(self.baseFilename) + '.'
        try:
            initial_total = os.path.getsize(self.baseFilename)
        except OSError:
            initial_total = 0
        try:
            names = os.listdir(directory)
        except OSError:
            return
        rotated = []
        for name in names:
            if not name.startswith(prefix):
                continue
            path = os.path.join(directory, name)
            try:
                if os.path.islink(path):
                    continue
                stat = os.lstat(path)
            except OSError:
                continue
            if os.path.isfile(path):
                rotated.append({'mtime_ns': stat.st_mtime_ns, 'name': name, 'path': path, 'size': stat.st_size})
        if not rotated:
            return
        plan = _rust_call('server.logging.plan_family_budget_prune', {
            'initial_total': initial_total, 'total_budget_bytes': self.totalBudgetBytes,
            'today_ns': int(current_day_start(time.time()) * 1e9), 'rotated': rotated,
        })
        for item in plan:
            try:
                os.remove(item['path'])
            except OSError:
                continue
            log_removal(
                item['path'], size=item['size'], modified=item['modified'],
                reason='family_budget', budget_bytes=item['budget_bytes'],
                family_bytes=item['family_bytes'],
            )


def _log_queue_capacity() -> int:
    """Bound pending LogRecord memory without requiring install-time tuning."""
    return _rust_call('server.logging.log_queue_capacity', {
        'raw': os.environ.get('TOFU_LOG_QUEUE_MAX', '') or '',
    })


class _BoundedQueueHandler(QueueHandler):
    """Shed a full async queue and summarize drops after it recovers."""

    def __init__(self, log_queue):
        super().__init__(log_queue)
        self._drop_lock = threading.Lock()
        self._dropped_pending = 0
        self._dropped_total = 0
        self._dropped_occurrences_pending = 0
        self._dropped_occurrences_total = 0

    def enqueue(self, record):
        try:
            self.queue.put_nowait(record)
        except _queue_mod.Full:
            try:
                occurrences = max(1, int(getattr(record, 'tofu_occurrence_delta', 1) or 1))
            except (TypeError, ValueError, OverflowError):
                occurrences = 1
            with self._drop_lock:
                self._dropped_pending += 1
                self._dropped_total += 1
                self._dropped_occurrences_pending += occurrences
                self._dropped_occurrences_total += occurrences
            return

        with self._drop_lock:
            dropped = self._dropped_pending
            if not dropped:
                return
            dropped_total = self._dropped_total
            dropped_occurrences = self._dropped_occurrences_pending
            dropped_occurrences_total = self._dropped_occurrences_total
            self._dropped_pending = 0
            self._dropped_occurrences_pending = 0

        summary = _rust_call('server.logging.format_queue_shed_notice', {
            'dropped': dropped, 'dropped_occurrences': dropped_occurrences,
            'capacity': self.queue.maxsize, 'dropped_total': dropped_total,
            'dropped_occurrences_total': dropped_occurrences_total,
        })
        notice = logging.LogRecord(
            name='server.logging', level=logging.WARNING,
            pathname=__file__, lineno=0, msg=summary['msg'], args=(), exc_info=None,
        )
        notice.tofu_occurrence_delta = summary['occurrence_delta']
        notice.tofu_window_count = summary['window_count']
        notice.tofu_no_coalesce = True
        notice.tofu_event_name = summary['event_name']
        notice.tofu_event_fields = summary['event_fields']
        try:
            self.queue.put_nowait(self.prepare(notice))
        except _queue_mod.Full:
            with self._drop_lock:
                self._dropped_pending += dropped
                self._dropped_occurrences_pending += dropped_occurrences


class _BoundedQueueListener(QueueListener):
    """QueueListener whose shutdown is bounded even if a sink is wedged."""

    _wedged = False

    def stop(self, timeout=5.0):
        thread = self._thread
        if thread is None:
            return True
        if self._wedged:
            return False
        try:
            wait_s = max(0.0, float(timeout))
        except (TypeError, ValueError):
            wait_s = 5.0
        try:
            self.queue.put(self._sentinel, timeout=min(1.0, wait_s))
        except _queue_mod.Full:
            try:
                self.queue.get_nowait()
                self.queue.task_done()
            except _queue_mod.Empty:
                pass
            try:
                self.queue.put_nowait(self._sentinel)
            except _queue_mod.Full:
                return False
        thread.join(wait_s)
        if thread.is_alive():
            self._wedged = True
            self._exclude_wedged_sinks_from_exit_flush()
            return False
        self._thread = None
        return True

    def _exclude_wedged_sinks_from_exit_flush(self):
        sinks = [sink for handler in self.handlers
                 for sink in (handler, *(getattr(handler, '_sinks', None) or ()))]
        for handler in sinks:
            if handler.lock is None or handler.lock.acquire(blocking=False):
                if handler.lock is not None:
                    handler.lock.release()
                continue
            for reference in list(logging._handlerList):
                if reference() is handler:
                    logging._removeHandlerRef(reference)
            try:
                sys.stderr.write(
                    '[Server] log sink %s is wedged in the listener; interpreter exit skips its flush\n'
                    % (getattr(handler, 'baseFilename', None) or handler,))
                sys.stderr.flush()
            except (OSError, ValueError):
                pass


_FILTER_FACTORIES = {
    'biz': _BizOnly,
    'budget': LogBudgetFilter,
    'access': _AccessOnly,
    'biz_and_server': _BizAndServerOnly,
    'vendor': _VendorOnly,
    'frontend': _FrontendOnly,
}
_LEVEL_MAP = {
    'INFO': logging.INFO,
    'WARNING': logging.WARNING,
    'CRITICAL_PLUS_1': logging.CRITICAL + 1,
}


def _app_log_handler(log_dir, formatter):
    """app.log: business records from INFO, under each logger's line budget."""
    handler = _SizeAndTimeRotatingFileHandler(
        os.path.join(log_dir, 'app.log'),
        when='midnight', backupCount=stream_backup_count('app'), encoding='utf-8',
        max_bytes=stream_max_bytes('app'),
        total_budget_bytes=stream_family_budget_bytes('app'))
    handler.setFormatter(formatter)
    handler.setLevel(logging.INFO)
    handler.addFilter(_BizOnly())
    handler.addFilter(LogBudgetFilter())
    return handler


def _error_log_handler(log_dir, formatter):
    """error.log: business and server records from WARNING."""
    handler = _PrivateRotatingFileHandler(
        os.path.join(log_dir, 'error.log'),
        maxBytes=stream_max_bytes('error'),
        backupCount=stream_backup_count('error'), encoding='utf-8')
    handler.setFormatter(formatter)
    handler.setLevel(logging.WARNING)
    handler.addFilter(_BizAndServerOnly())
    return handler


def _build_handler_from_spec(spec, formatter):
    kind = spec['kind']
    if kind == 'size_time':
        stream = spec['stream']
        handler = _SizeAndTimeRotatingFileHandler(
            spec['path'], when='midnight', backupCount=stream_backup_count(stream),
            encoding='utf-8', max_bytes=stream_max_bytes(stream),
            total_budget_bytes=stream_family_budget_bytes(stream))
    elif kind == 'private_rotating':
        stream = spec['stream']
        handler = _PrivateRotatingFileHandler(
            spec['path'], maxBytes=stream_max_bytes(stream),
            backupCount=stream_backup_count(stream), encoding='utf-8')
    else:
        handler = logging.StreamHandler(sys.stderr)
    handler.setFormatter(formatter)
    handler.setLevel(_LEVEL_MAP[spec['level']])
    for filter_name in spec['filters']:
        handler.addFilter(_FILTER_FACTORIES[filter_name]())
    return handler


def build_logging_runtime(*, log_dir, under_pytest, log_agg_enabled, log_agg_store):
    """Build the production/pytest logging wiring and return its runtime parts."""
    formatter = _SinkFormatter(_LOG_FMT, datefmt=_LOG_DATEFMT)
    plan = _rust_call('server.logging.plan_runtime_handlers', {
        'log_dir': log_dir,
        'under_pytest': bool(under_pytest),
        'log_agg_enabled': bool(log_agg_enabled()),
        'is_server_worker': os.environ.get('TOFU_SERVER_WORKER') == '1',
        'incident_filename': STREAM_POLICIES['incident'].filename,
    })
    real_log_handlers = [_build_handler_from_spec(spec, formatter) for spec in plan['handlers']]
    incident_handler = IncidentJournalHandler(plan['incident_path'])
    log_agg_handler = FingerprintHandler(log_agg_store())
    log_agg_handler.setLevel(logging.WARNING)
    log_agg_handler.addFilter(_BizAndServerOnly())

    if plan['include_agg']:
        real_log_handlers.append(log_agg_handler)
    if plan['include_incident']:
        real_log_handlers.append(incident_handler)

    if not plan['use_queue']:
        for handler in real_log_handlers:
            handler.addFilter(LogContextFilter())
        logging.basicConfig(level=logging.INFO, handlers=list(real_log_handlers))
        return (formatter, real_log_handlers, None, None, None, None)

    log_queue = _queue_mod.Queue(maxsize=_log_queue_capacity())
    queue_handler = _BoundedQueueHandler(log_queue)
    queue_handler.addFilter(LogContextFilter())
    coalescing_filter = DuplicateCoalescingFilter()
    queue_handler.addFilter(coalescing_filter)
    queue_handler.setFormatter(BoundedFormatter('%(message)s'))
    logging.basicConfig(level=logging.INFO, handlers=[queue_handler])
    listener = _BoundedQueueListener(log_queue, *real_log_handlers, respect_handler_level=True)
    return (formatter, real_log_handlers, log_queue, queue_handler, coalescing_filter, listener)


class _FileSinksBuiltOnFirstRecord(logging.Handler):
    """Dispatches to file sinks that the first record builds, on its thread."""

    def __init__(self, build_sinks):
        super().__init__()
        self._build_sinks = build_sinks
        self._sinks = None

    def handle(self, record):
        if self._sinks is None:
            try:
                self._sinks = tuple(self._build_sinks())
            except Exception:
                self._sinks = ()
                self.handleError(record)
        for sink in self._sinks:
            if record.levelno >= sink.level:
                sink.handle(record)
        return True

    def emit(self, record):
        self.handle(record)

    def close(self):
        for sink in self._sinks or ():
            sink.close()
        super().close()


def build_storage_host_logging_runtime(*, console_handler):
    """The native storage host's logging: app sinks plus its console, one queue."""
    formatter = _SinkFormatter(_LOG_FMT, datefmt=_LOG_DATEFMT)

    def build_file_sinks():
        from lib.runtime import runtime_paths
        log_dir = runtime_paths.logs_root()
        ensure_private_log_directory(log_dir)
        return (
            _app_log_handler(log_dir, formatter),
            _error_log_handler(log_dir, formatter),
            IncidentJournalHandler(os.path.join(log_dir, STREAM_POLICIES['incident'].filename)),
        )

    log_queue = _queue_mod.Queue(maxsize=_log_queue_capacity())
    queue_handler = _BoundedQueueHandler(log_queue)
    queue_handler.addFilter(LogContextFilter())
    queue_handler.setFormatter(BoundedFormatter('%(message)s'))
    listener = _BoundedQueueListener(
        log_queue, _FileSinksBuiltOnFirstRecord(build_file_sinks),
        console_handler, respect_handler_level=True)
    return queue_handler, listener
