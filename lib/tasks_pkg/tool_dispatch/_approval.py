# HOT_PATH
"""Write-approval gating — Rust-backed metadata enrichers + ``_handle_approval`` gate."""

from __future__ import annotations

import json
import time
import uuid
from typing import Any

from lib.agent_core.events import EventType, build_event
from lib.log import get_logger, task_log_tag
from lib.tasks_pkg.approval import request_write_approval
from lib.tasks_pkg.executor import _finalize_tool_round
from lib.tasks_pkg.manager import append_event
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call
from lib.tools.registry import build_tool_result_meta
from lib.tool_results.tool_rejection import stamp_tool_rejection
from lib.turn_verdict import stopped_tool_result

logger = get_logger(__name__)
_TOOL_APPROVAL_RECEIPT_MAX = 64
_TOOL_APPROVAL_RECEIPT_TTL_SECONDS = 300


_TOOL_APPROVAL_RECEIPT_AUTHORITIES = (
            'human', 'auto_write_mode',
            'agent_adjudicator',
            'agent_git_guard_ack', 'agent_git_guard_solo', 'git_safe_write')


def _json_safe_args(fn_args: Any) -> dict[str, Any]:
    if not isinstance(fn_args, dict):
        return {}
    try:
        json.dumps(fn_args, ensure_ascii=False, allow_nan=False)
        return fn_args
    except (TypeError, ValueError):
        return json.loads(json.dumps(fn_args, ensure_ascii=False, default=str))


def mint_approval_receipt(task: dict, fn_name: str, tc_id: str,
                          fn_args: dict, *, authority: str) -> bool:
    """Bind an already-authorized gateway decision to one executable call."""
    if not tc_id or authority not in _TOOL_APPROVAL_RECEIPT_AUTHORITIES:
        return False
    from lib.tasks_pkg.tool_dispatch._flags import _call_id_signature, _tool_receipt_lock
    receipt = {
        'signature': _call_id_signature(fn_name, fn_args),
        'minted_at': time.time(), 'authority': authority,
    }
    with _tool_receipt_lock(task):
        receipts = task.setdefault('_tool_approval_receipts', {})
        while len(receipts) >= _TOOL_APPROVAL_RECEIPT_MAX:
            receipts.pop(next(iter(receipts)), None)
        receipts[tc_id] = receipt
    return True


def consume_approval_receipt(
    task: dict[str, Any],
    fn_name: str,
    tc_id: str,
    fn_args: dict[str, Any],
) -> bool:
    """Consume one approval bound to the exact tool name, call id, and args."""
    from lib.tasks_pkg.tool_dispatch._flags import _tool_receipt_lock
    receipts = task.get('_tool_approval_receipts')
    if not isinstance(receipts, dict):
        return False
    with _tool_receipt_lock(task):
        received = receipts.pop(str(tc_id or ''), None)
    if not isinstance(received, dict):
        return False
    res = _rust_call('dispatch.approval_receipt_check', {
        'received': received,
        'fn_name': fn_name,
        'fn_args': _json_safe_args(fn_args),
        'now': time.time(),
        'ttl_seconds': _TOOL_APPROVAL_RECEIPT_TTL_SECONDS,
    })
    return bool(res.get('valid'))


def approval_receipt_authority(task, fn_name, tc_id, fn_args):
    """Inspect an exact live receipt without consuming a handler's authority."""
    receipts = task.get('_tool_approval_receipts')
    received = receipts.get(str(tc_id or '')) if isinstance(receipts, dict) else None
    if not isinstance(received, dict):
        return None
    res = _rust_call('dispatch.approval_receipt_check', {
        'received': received,
        'fn_name': fn_name,
        'fn_args': _json_safe_args(fn_args),
        'now': time.time(),
        'ttl_seconds': _TOOL_APPROVAL_RECEIPT_TTL_SECONDS,
    })
    return res.get('authority') if res.get('valid') else None


def _risk(approval_meta, *fields, note=''):
    """Declare which arguments carry this tool's risk (mutates approval_meta)."""
    rows = []
    for label, value in fields:
        if value is None:
            continue
        text = value if isinstance(value, str) else str(value)
        if not text.strip():
            continue
        rows.append({'label': label, 'value': text})
    if rows:
        approval_meta['riskFields'] = rows
    if note:
        approval_meta['description'] = note


def _enrich_via_rust(approval_meta: dict, fn_name: str, fn_args: dict) -> None:
    payload: dict[str, Any] = {
        'approval_meta': approval_meta,
        'fn_name': fn_name,
        'fn_args': fn_args if isinstance(fn_args, dict) else {},
    }
    if fn_name == 'request_skill_install' and isinstance(fn_args, dict):
        catalog_id = str(fn_args.get('catalog_id') or '')
        try:
            from lib.skills.catalog import get_catalog_entry
            entry = get_catalog_entry(catalog_id) or {}
        except Exception as exc:
            logger.debug('[Approval] skill catalog lookup failed: %s', exc)
            entry = {}
        payload['catalog_entry'] = entry
    elif fn_name == 'browser_site' and isinstance(fn_args, dict):
        params = fn_args.get('params')
        if isinstance(params, dict):
            from lib.browser.network_evidence import redact_value
            payload['redacted_params'] = redact_value(params)
    elif fn_name == 'call_mcp_write_tool' and isinstance(fn_args, dict):
        # Preserve non-JSON-serializable argument fallback parity.
        try:
            json.dumps(fn_args, ensure_ascii=False, allow_nan=False)
        except (TypeError, ValueError):
            payload['fn_args'] = _json_safe_args(fn_args)
    enriched = _rust_call('dispatch.approval_enrich', payload)
    approval_meta.clear()
    approval_meta.update(enriched)


def _make_enricher(tool_name: str):
    def _enricher(approval_meta: dict, fn_args: dict) -> None:
        _enrich_via_rust(approval_meta, tool_name, fn_args)
    _enricher.__name__ = f'_approval_meta_{tool_name}'
    return _enricher


_APPROVAL_META_ENRICHERS = {
    name: _make_enricher(name)
    for name in _rust_call('dispatch.approval_enricher_names', {})
}

_approval_meta_update_search_settings = _APPROVAL_META_ENRICHERS['update_search_settings']


def enrich_approval_metadata(approval_meta, fn_name, fn_args):
    """Unknown/third-party write tools still disclose their exact arguments."""
    enricher = _APPROVAL_META_ENRICHERS.get(fn_name)
    if enricher is not None:
        enricher(approval_meta, fn_args)
    else:
        _enrich_via_rust(approval_meta, fn_name, fn_args)


def _handle_approval(
    task: dict[str, Any],
    fn_name: str,
    fn_args: dict[str, Any],
    rn: int,
    round_entry: dict[str, Any],
    project_path: str | None,
    round_num: int,
    model: str,
    cfg: dict[str, Any] | None = None,
    mint_receipt: bool = False,
    file_recovery=None,
) -> tuple[bool, str | None]:
    """Gate a write operation on manual user approval (no execution)."""
    from lib.tasks_pkg.invocation import is_child_invocation
    if is_child_invocation(task):
        tool_content = (
            f'`{fn_name}` requires human approval unavailable to this invocation. '
            'Report the blocked operation to the parent without executing it.')
        stamp_tool_rejection(
            round_entry, {'kind': 'approval_unavailable', 'tool': fn_name},
            reason=tool_content, retryable=False)
        meta = build_tool_result_meta(fn_name, fn_args, tool_content)
        meta.update(badge='rejected', writeOk=False)
        _finalize_tool_round(task, rn, round_entry, [meta])
        return False, tool_content

    if file_recovery is None and approval_receipt_authority(
            task, fn_name, round_entry.get('toolCallId'), fn_args):
        return True, None
    tid = task_log_tag(task['id'])
    approval_id = f'{task["id"]}_{uuid.uuid4().hex[:8]}'
    approval_meta = {
        'approvalId': approval_id,
        'toolName': fn_name,
        'path': fn_args.get('path', ''),
        'description': fn_args.get('description', ''),
    }

    enrich_approval_metadata(approval_meta, fn_name, fn_args)
    if file_recovery is not None:
        updated = _rust_call('dispatch.approval_enrich_file_recovery', {
            'approval_meta': approval_meta,
            'unknown': [list(row) for row in file_recovery.unknown],
            'fn_args': _json_safe_args(fn_args),
        })
        approval_meta.clear()
        approval_meta.update(updated)

    round_entry['status'] = 'pending_approval'
    round_entry['approvalId'] = approval_id
    round_entry['approvalMeta'] = approval_meta

    def publish_request():
        append_event(task, build_event(
            EventType.WRITE_APPROVAL_REQUEST,
            roundNum=rn,
            toolCallId=round_entry.get('toolCallId', ''),
            approvalId=approval_id,
            meta=approval_meta,
        ))
    logger.debug(
        '[Task %s] Waiting for write approval: tool=%s path=%s round=%d model=%s',
        tid, fn_name, fn_args.get('path', ''), round_num, model,
    )

    from lib.tasks_pkg.manager import task_user_id
    approved = request_write_approval(
        approval_id,
        timeout=120,
        owner_user_id=task_user_id(task),
        task=task,
        on_registered=publish_request,
    )

    if task.get('aborted'):
        return False, stopped_tool_result(task.get('_abort_reason'))

    if not approved:
        tool_content = f'⚠️ User rejected this {fn_name} operation on {fn_args.get("path", "")}.'
        stamp_tool_rejection(
            round_entry,
            {'kind': 'approval_denied', 'tool': fn_name},
            reason=tool_content, retryable=True,
        )
        meta = build_tool_result_meta(fn_name, fn_args, tool_content)
        meta['badge'] = 'rejected'
        meta['writeOk'] = False
        _finalize_tool_round(task, rn, round_entry, [meta])
        return False, tool_content

    logger.info('[Task %s] Write approved: tool=%s — dispatching via normal path',
                tid, fn_name)
    if fn_name.startswith('browser_'):
        if task.get('aborted'):
            return False, stopped_tool_result(task.get('_abort_reason'))
        try:
            from lib.browser.access import browser_tool_access
            browser_tool_access(
                fn_name, fn_args,
                owner_user_id=str(task.get('_userId') or ''),
                client_id=str((cfg or {}).get('browserClientId') or ''),
                grant_on_success=True,
                cancellation=task.get('abort_event'))
        except Exception as exc:
            logger.warning('[Task %s] browser domain grant could not be saved: %s',
                           tid, exc)
    if mint_receipt:
        tc_id = str(round_entry.get('toolCallId') or '')
        if not mint_approval_receipt(
                task, fn_name, tc_id, fn_args, authority='human'):
            logger.error('[Task %s] approved %s has no tool call id',
                         tid, fn_name)
            return False, 'Approval could not be bound to this tool call.'
        if file_recovery is not None:
            from lib.tasks_pkg.tool_dispatch._flags import _tool_receipt_lock
            with _tool_receipt_lock(task):
                task['_tool_approval_receipts'][tc_id]['fileRecoveryEvidence'] = file_recovery.fingerprint
    if task.get('aborted'):
        return False, stopped_tool_result(task.get('_abort_reason'))
    return True, None
