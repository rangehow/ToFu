# HOT_PATH
"""Shared adapters for tool handlers (`simple_call`, `run_batch_concurrent`)."""

from __future__ import annotations

import time
from collections.abc import Callable
from concurrent.futures import Future, as_completed
from enum import Enum
from typing import Any, TypeVar

from lib.log import get_logger, task_log_tag
from lib.observability import InstrumentedThreadPoolExecutor
from lib.tasks_pkg.executor import _build_simple_meta, _finalize_tool_round, tool_registry
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)

T = TypeVar('T')
R = TypeVar('R')

__all__ = ['BatchItemOutcome', 'simple_call', 'run_batch_concurrent']


class BatchItemOutcome(Enum):
    """What actually happened at the batch runner, independent of result shape."""

    RETURNED = 'returned'
    WORKER_FAILED = 'worker_failed'
    SUBMIT_FAILED = 'submit_failed'
    STOP_SKIPPED = 'stop_skipped'


def simple_call(
    task: dict[str, Any],
    fn_name: str,
    fn_args: dict[str, Any],
    rn: int,
    round_entry: dict[str, Any],
    tc_id: str,
    *,
    executor: Callable[..., Any],
    source: str,
    icon: str = '',
    badge: str = '',
    title: str = '',
    snippet: str = '',
    extra: dict[str, Any] | None = None,
    module_tag: str = '',
    executor_kwargs: dict[str, Any] | None = None,
    post_build: Callable[[dict[str, Any], Any, dict[str, Any]], None] | None = None,
) -> tuple[str, Any, bool]:
    tid = task_log_tag(task.get('id', '?'))
    tag = module_tag or source
    _arg_preview = str(tool_registry.log_arguments(fn_name, fn_args))[:300]
    logger.info('[Task %s] [%s] %s called with args=%s', tid, tag, fn_name, _arg_preview)

    t0 = time.time()
    tool_content = executor(fn_name, fn_args, **(executor_kwargs or {}))
    elapsed = time.time() - t0

    if source.startswith('MCP') and getattr(tool_content, 'image_contents', None):
        try:
            from lib.tasks_pkg.mcp_result_media import capture_mcp_result_images
            capture_mcp_result_images(
                task, tool_content,
                source_tool=str(fn_args.get('name') or fn_name), tool_call_id=tc_id)
        except Exception as e:
            logger.warning('[Task %s] [%s] MCP image capture failed for %s: %s',
                           tid, tag, fn_name, e, exc_info=True)

    _content_len = len(tool_content) if isinstance(tool_content, str) else len(str(tool_content))
    from lib.mcp.result_content import MCPToolResult
    from lib.tools.result_value import TrustedResultText, tool_result_failure_verdict
    _is_err_result = bool(tool_result_failure_verdict(tool_content))
    if not _is_err_result and not isinstance(tool_content, (MCPToolResult, TrustedResultText)) and isinstance(tool_content, str):
        _is_err_result = bool(_rust_bridge.call(
            'handlers.is_error_result_text',
            {'text': tool_content[:64], 'mcp_only': False}, sanitize=True))
    if _is_err_result:
        logger.warning('[Task %s] [%s] %s returned an error result in %.1fs (result_len=%d): %.200s',
                       tid, tag, fn_name, elapsed, _content_len, tool_content)
        _record_lead_refusal(task, fn_name, tool_content)
    else:
        logger.info('[Task %s] [%s] %s completed in %.1fs (result_len=%d)',
                    tid, tag, fn_name, elapsed, _content_len)

    meta = _build_simple_meta(
        fn_name, tool_content, source=source,
        icon=icon, badge=badge, title=title, snippet=snippet, extra=extra,
    )
    if post_build is not None:
        try:
            post_build(meta, tool_content, fn_args)
        except Exception as e:
            logger.warning('[Task %s] [%s] post_build hook failed for %s: %s',
                           tid, tag, fn_name, e, exc_info=True)
    _finalize_tool_round(task, rn, round_entry, [meta])
    return tc_id, tool_content, False


def _record_lead_refusal(task, fn_name, tool_content) -> None:
    from lib.logging_pkg import lead_audit
    if not lead_audit.is_lead_conversation(task.get('convId')) or not isinstance(tool_content, str):
        return
    rec = _rust_bridge.call(
        'handlers.extract_lead_refusal',
        {'tool_content': tool_content, 'task_id': str(task.get('id') or ''),
         'conv_id': str(task['convId']), 'turn_id': str(task.get('_turnId') or ''),
         'fn_name': str(fn_name or '')},
        sanitize=True,
    )
    if rec is not None:
        lead_audit.record('authority_refusal', rec)


def _log_batch_fault(tag: str, index: int, stage: str, error: Exception) -> None:
    from lib.tasks_pkg.executor._effects import is_tool_cancellation
    if is_tool_cancellation(error):
        logger.info('[%s] batch %s cancelled at idx=%d', tag, stage, index)
    else:
        logger.error('[%s] batch %s failed at idx=%d: %s', tag, stage, index, error, exc_info=True)


def run_batch_concurrent(
    items: list[T],
    worker: Callable[[T], R],
    *,
    max_workers: int,
    tag: str = 'batch',
    abort: Callable[[], bool] | None = None,
    on_item: Callable[[int, T, R | None, bool], None] | None = None,
    on_item_outcome: Callable[[int, T, R | None, BatchItemOutcome], None] | None = None,
    inherit_context: bool = False,
) -> list[R | None]:
    if on_item is not None and on_item_outcome is not None:
        raise ValueError('Choose one batch item observer')
    n = len(items)
    if n == 0:
        return []

    def _guarded(item: T) -> tuple[R | None, BatchItemOutcome]:
        if abort is not None:
            try:
                if abort():
                    return None, BatchItemOutcome.STOP_SKIPPED
            except Exception as e:
                logger.debug('[%s] abort predicate raised: %s', tag, e)
        return worker(item), BatchItemOutcome.RETURNED

    t0 = time.time()
    ordered: list[R | None] = [None] * n
    with InstrumentedThreadPoolExecutor(max_workers=max_workers,
                                        metric_pool='tool-handler-batch') as pool:
        from contextvars import copy_context
        futures = {}
        for i, item in enumerate(items):
            try:
                future = (pool.submit(copy_context().run, _guarded, item)
                          if inherit_context else pool.submit(_guarded, item))
            except Exception as error:
                _log_batch_fault(tag, i, 'submit', error)
                future = Future()
                future.set_result((None, BatchItemOutcome.SUBMIT_FAILED))
            futures[future] = i
        for fut in as_completed(futures):
            idx = futures[fut]
            try:
                ordered[idx], outcome = fut.result()
            except Exception as error:
                _log_batch_fault(tag, idx, 'worker', error)
                ordered[idx], outcome = None, BatchItemOutcome.WORKER_FAILED
            try:
                if on_item_outcome is not None:
                    on_item_outcome(idx, items[idx], ordered[idx], outcome)
                elif on_item is not None:
                    on_item(idx, items[idx], ordered[idx], outcome is BatchItemOutcome.RETURNED)
            except Exception as error:
                logger.warning('[%s] batch item observer failed at idx=%d (non-fatal): %s',
                               tag, idx, error)
    logger.debug('[%s] batch of %d completed in %.1fs', tag, n, time.time() - t0)
    return ordered
