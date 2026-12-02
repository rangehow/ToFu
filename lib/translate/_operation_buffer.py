"""Owned translation backlog without count admission or pressure eviction."""

from __future__ import annotations

import queue
import tempfile
import threading
from typing import Any

from lib.knowledge import _rust_bridge
from lib.log import get_logger
from lib.translate._completed_cache import _copy_ranges, _tag, _write_all

logger = get_logger(__name__)
_call = _rust_bridge.call
NARRATION = 'narration'
REASONING = 'reasoning'
_NO_TERMINAL = object()


def segment_kind(key: int | str) -> str:
    """Reasoning keys are ``thinking:`` block ids; others are narration."""
    return _call('translate_op_buffer_segment_kind', {'key': _tag(key)})


class IncrementalOperationBuffer:
    def __init__(self, capacity: int | None = None) -> None:
        self._condition = threading.Condition()
        self._terminal_item: Any = _NO_TERMINAL
        self._spool = None
        self._handle: int = _call('translate_op_buffer_new', {})['handle']
        self._gen = _rust_bridge.daemon_generation()
        self._depth_val, self._closed_flag, self._accepting = 0, False, True

    def __del__(self) -> None:
        h = getattr(self, '_handle', None)
        if h is not None:
            _rust_bridge.queue_drop('translate_op_buffer_drop', {'handle': h}, getattr(self, '_gen', None))

    def _sync(self, res: dict[str, Any]) -> None:
        self._depth_val, self._closed_flag, self._accepting = int(res['depth']), bool(res['closed']), bool(res['accepting'])

    def _append_text(self, text: str) -> tuple[int, int, int]:
        raw = text.encode('utf-8')
        if self._spool is None:
            self._spool = tempfile.TemporaryFile(mode='w+b', buffering=0)
        offset = self._spool.seek(0, 2)
        try:
            _write_all(self._spool, raw, 'translation spool write made no progress')
        except BaseException:
            _call('translate_op_buffer_set_stored_bytes', {'handle': self._handle, 'stored_bytes': self._spool.seek(0, 2)})
            raise
        return offset, len(raw), self._spool.seek(0, 2)

    def _try_reclaim(self, plan: dict[str, Any]) -> None:
        action = plan['action']
        if action == 'none' or self._spool is None:
            return
        try:
            if action == 'truncate':
                self._spool.truncate(0)
                _call('translate_op_buffer_commit_truncate', {'handle': self._handle})
                return
            replacement, offsets = _copy_ranges(
                self._spool, plan['entries'], tempfile.TemporaryFile,
                'translation spool ended before its owned range',
                'translation spool reclamation made no progress',
            )
            _call('translate_op_buffer_commit_reclaim', {'handle': self._handle, 'offsets': offsets})
            prev = self._spool
            self._spool = replacement
            prev.close()
        except OSError as exc:
            logger.warning('[IncTranslate] spool reclamation deferred: %s', type(exc).__name__)

    def put_segment(self, key: int | str, text: str) -> int:
        """Accept/coalesce a complete segment; -1 means its owner has retired."""
        with self._condition:
            if not self._accepting:
                res = _call('translate_op_buffer_put_segment', {'handle': self._handle, 'check_only': True})
                self._sync(res)
                return int(res['code'])
            offset, length, stored = self._append_text(text)
            res = _call('translate_op_buffer_put_segment', {
                'handle': self._handle, 'key': _tag(key), 'offset': offset, 'length': length, 'stored_bytes': stored,
            })
            self._sync(res)
            if res['code'] >= 0:
                self._try_reclaim(res['reclaim'])
                self._condition.notify()
            return int(res['code'])

    def put_terminal(
        self, item: Any, *, replace: bool = False, discard_segments: bool = False,
        preserve_segment_keys: frozenset[int | str] = frozenset(),
    ) -> int:
        """Replace a pending handoff; only explicit cancellation discards text."""
        with self._condition:
            res = _call('translate_op_buffer_put_terminal', {
                'handle': self._handle, 'replace': replace, 'discard_segments': discard_segments,
                'preserve_keys': [_tag(k) for k in preserve_segment_keys],
            })
            self._sync(res)
            if res['dropped'] < 0:
                return -1
            self._terminal_item = item
            self._try_reclaim(res['reclaim'])
            self._condition.notify()
            return int(res['dropped'])

    def _release_local_locked(self) -> None:
        self._terminal_item = _NO_TERMINAL
        if self._spool is not None:
            self._spool.close()
            self._spool = None
        self._condition.notify_all()

    def close(self) -> None:
        with self._condition:
            self._sync(_call('translate_op_buffer_close', {'handle': self._handle}))
            self._release_local_locked()

    def get(self, timeout: float) -> Any:
        with self._condition:
            ready = self._condition.wait_for(
                lambda: bool(self._depth_val) or self._closed_flag, timeout=max(0.0, float(timeout)),
            )
            res = _call('translate_op_buffer_begin_get', {'handle': self._handle})
            if not ready or res['action'] == 'empty':
                self._sync(res)
                self._release_local_locked()
                raise queue.Empty
            if res['action'] == 'segment':
                offset, length = res['offset'], res['length']
                self._spool.seek(offset)
                raw = self._spool.read(length)
                if len(raw) != length:
                    raise OSError('translation spool ended before its owned range')
                fin = _call('translate_op_buffer_finish_get_segment', {'handle': self._handle, 'kind': res['kind']})
                self._sync(fin)
                self._try_reclaim(fin['reclaim'])
                return ('segment', res['key'][1], raw.decode('utf-8'))
            item = self._terminal_item
            self._sync(res)
            self._release_local_locked()
            return item

    def retired_for_idle(self) -> bool:
        with self._condition:
            return bool(_call('translate_op_buffer_retired_for_idle', {'handle': self._handle}))

    def snapshot(self) -> dict[str, int | bool]:
        with self._condition:
            return _call('translate_op_buffer_snapshot', {'handle': self._handle})
