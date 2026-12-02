"""Opt-in, reversible asyncio slow-callback diagnostics."""

from __future__ import annotations

import asyncio
import logging
import os
import time
from collections.abc import Callable, Mapping

from lib.runtime._rust_bridge import call as _rust_call


class SlowCallbackRateLimit(logging.Filter):
    """Bound slow-callback warnings without adding work when guard is off."""

    def __init__(
        self, *, burst: int = 20, window: float = 10.0,
        clock: Callable[[], float] = time.monotonic,
    ) -> None:
        super().__init__()
        self._burst = max(1, burst)
        self._window = max(0.1, window)
        self._clock = clock
        self._window_started = 0.0
        self._count = 0
        self._suppressed = 0

    def filter(self, record: logging.LogRecord) -> bool:
        step = _rust_call('server.loop_debug.rate_limit_step', {
            'now': self._clock(), 'window_started': self._window_started,
            'count': self._count, 'suppressed': self._suppressed,
            'burst': self._burst, 'window': self._window,
        })
        if step['suppressed_suffix']:
            record.msg = f"{record.getMessage()}{step['suppressed_suffix']}"
            record.args = ()
        self._window_started = step['window_started']
        self._count = step['count']
        self._suppressed = step['suppressed']
        return step['allow']


class LoopDebugGuard:
    """Own debug-mode and the filter installed on the asyncio logger."""

    def __init__(
        self, loop: asyncio.AbstractEventLoop,
        *, environ: Mapping[str, str] | None = None,
        logger: logging.Logger | None = None,
    ) -> None:
        self.loop = loop
        self.environ = os.environ if environ is None else environ
        self.logger = logger or logging.getLogger(__name__)
        self.asyncio_logger = logging.getLogger('asyncio')
        self.rate_filter: SlowCallbackRateLimit | None = None
        self.enabled = False
        self._started = False
        self._stopped = False
        self._previous_debug = loop.get_debug()
        self._previous_duration = loop.slow_callback_duration
        self._previous_log_level = self.asyncio_logger.level

    def start(self) -> 'LoopDebugGuard':
        if self._started:
            return self
        if self._stopped:
            raise RuntimeError('loop debug guard cannot restart after stop')
        self._started = True

        cfg = _rust_call('server.loop_debug.parse_config', {
            'guard_raw': self.environ.get('TOFU_LOOP_DEBUG_GUARD', '') or '',
            'threshold_raw': self.environ.get('TOFU_LOOP_SLOW_CALLBACK_SECS', '') or '',
        })
        if cfg['debug_log']:
            self.logger.debug('%s', cfg['debug_log'])
        if not cfg['enabled']:
            self.logger.info('%s', cfg['info_log'])
            return self

        self.loop.slow_callback_duration = cfg['threshold']
        self.loop.set_debug(True)
        self.asyncio_logger.setLevel(logging.WARNING)
        self.rate_filter = SlowCallbackRateLimit()
        self.asyncio_logger.addFilter(self.rate_filter)
        self.enabled = True
        self.logger.info('%s', cfg['info_log'])
        return self

    def stop(self) -> None:
        if self._stopped:
            return
        self._stopped = True
        if not self.enabled:
            return
        if self.rate_filter is not None:
            self.asyncio_logger.removeFilter(self.rate_filter)
            self.rate_filter = None
        self.asyncio_logger.setLevel(self._previous_log_level)
        self.loop.slow_callback_duration = self._previous_duration
        self.loop.set_debug(self._previous_debug)
        self.enabled = False


__all__ = ['LoopDebugGuard', 'SlowCallbackRateLimit']
