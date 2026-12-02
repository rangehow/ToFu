# HOT_PATH
"""Shared tool-handler helpers — DRY finalization & meta (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.agent_core.events import EventType as EventType, build_event as build_event, now_ms as now_ms
from lib.agent_core.execution_clock import task_execution_time_ms
from lib.agent_core.publication import (
    ChildPublicationRevoked,
    check_publication,
    publication_commit,
)
from lib.log import get_logger
from lib.tasks_pkg.event_delivery import EventDeliveryError
from lib.tasks_pkg.manager import append_event
from lib.tasks_pkg.segments import _rust_bridge
from lib.tool_results.tool_rejection import (
    stamp_tool_rejection,
    tool_rejection_descriptor,
)

logger = get_logger(__name__)

_QR_SCAN_TOOLS = frozenset({'run_command', 'code_exec'})


def _attach_terminal_qr(results: list) -> None:
    for meta in results:
        if not isinstance(meta, dict):
            continue
        if meta.get('toolName') not in _QR_SCAN_TOOLS:
            continue
        text = meta.get('output')
        if not isinstance(text, str) or not text:
            continue
        try:
            from lib.qr import terminal_qr_images
            imgs = terminal_qr_images(text)
        except Exception as e:
            logger.warning('[QR] terminal QR scan failed (non-fatal): %s', e)
            continue
        if imgs:
            meta['qrImages'] = imgs
            logger.info(
                '[QR] attached %d scannable QR image(s) to a %s round',
                len(imgs),
                meta.get('toolName'),
            )


def _finalize_tool_round(
    task: dict,
    rn: int,
    round_entry: dict,
    results: list,
    *,
    query_override: str = '',
    extra_event_fields: dict[str, Any] | None = None,
    status: str = 'done',
) -> None:
    check_publication()
    if round_entry.get('_toolResultPublicationClosed'):
        return
    from lib.tasks_pkg.tool_runtime import active_context_for_call
    context = active_context_for_call(
        task,
        round_num=rn,
        tool_call_id=round_entry.get('toolCallId', ''),
        round_entry=round_entry,
    )

    def publish(_event=None):
        return _publish_tool_round(
            task,
            rn,
            round_entry,
            results,
            query_override=query_override,
            extra_event_fields=extra_event_fields,
            status=status,
        )

    if context is None:
        return publish()
    try:
        return context.result_publication.deliver(publish, None)
    except ChildPublicationRevoked:
        check_publication()
        if not context.result_publication.closed:
            raise


def _publish_tool_round(
    task: dict[str, Any],
    rn: int,
    round_entry: dict[str, Any],
    results: list,
    *,
    query_override: str = '',
    extra_event_fields: dict[str, Any] | None = None,
    status: str = 'done',
) -> None:
    if isinstance(results, list):
        _attach_terminal_qr(results)
    with publication_commit():
        if round_entry.get('_toolResultPublicationClosed'):
            return
        rejection = tool_rejection_descriptor(round_entry)
        if rejection is not None and isinstance(results, list):
            for result_meta in results:
                if isinstance(result_meta, dict):
                    stamp_tool_rejection(result_meta, rejection, legacy_result_alias=True)
        first_res_tool = (
            results[0].get('toolName')
            if isinstance(results, list) and results and isinstance(results[0], dict)
            else None
        )
        resolved = _rust_bridge.call(
            'executor.resolve_finalize_status_and_timing',
            {
                'requested_status': status,
                'prior_status': round_entry.get('status') if isinstance(round_entry.get('status'), str) else None,
                'existing_t_end': round_entry.get('tEnd'),
                'existing_t_start': round_entry.get('tStart'),
                'now_ms': int(task_execution_time_ms(task)),
                'round_tool_name': round_entry.get('toolName') if isinstance(round_entry.get('toolName'), str) else None,
                'first_result_tool_name': first_res_tool if isinstance(first_res_tool, str) else None,
            },
            sanitize=True,
        )
        if resolved.get('isSpeculative'):
            round_entry['_speculativePresentation'] = True
        else:
            round_entry.pop('_speculativePresentation', None)
        round_entry['results'] = results
        round_entry['status'] = resolved['status']
        round_entry['tEnd'] = resolved['tEnd']
        round_entry['tStart'] = resolved['tStart']
        _tool_name = resolved['toolName']

        event = build_event(
            EventType.TOOL_RESULT,
            roundNum=rn,
            toolCallId=round_entry.get('toolCallId', ''),
            toolName=_tool_name or '',
            query=query_override or round_entry['query'],
            results=results,
            status=resolved['status'],
            tStart=resolved['tStart'],
            tEnd=resolved['tEnd'],
        )
        if round_entry.get('_repaired'):
            event['_repaired'] = round_entry['_repaired']
        if rejection is not None:
            stamp_tool_rejection(event, rejection)
        if extra_event_fields:
            event.update(extra_event_fields)
    try:
        append_event(task, event)
    except EventDeliveryError as exc:
        logger.warning(
            '[Finalize] %s round %s result frame not delivered (non-fatal): %s',
            _tool_name or '?',
            rn,
            exc,
        )


def _build_simple_meta(
    fn_name: str,
    tool_content,
    *,
    source: str,
    icon: str = '',
    badge: str = '',
    title: str = '',
    snippet: str = '',
    extra: dict[str, Any] | None = None,
) -> dict[str, Any]:
    content_str = tool_content if isinstance(tool_content, str) else str(tool_content)
    meta = dict(
        _rust_bridge.call(
            'executor.build_simple_meta',
            {
                'fn_name': fn_name,
                'content_str': content_str,
                'source': source,
                'icon': icon,
                'badge': badge,
                'title': title,
                'snippet': snippet,
                'extra': None,
            },
            sanitize=True,
        )
    )
    if extra:
        meta.update(extra)
    return meta
