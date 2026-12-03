"""Boot continuity pass: automatic resume of restart-interrupted durable runs (Rust-backed)."""

from __future__ import annotations

import os

from lib.log import get_logger
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.events import CONTINUITY_EVENT_TYPES

logger = get_logger(__name__)
EVENT_RESUMED, EVENT_REFUSED, EVENT_DEFERRED, EVENT_EXHAUSTED = CONTINUITY_EVENT_TYPES
_REFUSAL_REASON_CHARS = 300


def auto_resume_enabled(environ=None) -> bool:
    env = os.environ if environ is None else environ
    return bool(_rust_call('continuity.auto_resume_enabled', {
        'raw': str(env.get('TOFU_CONTINUITY_AUTO_RESUME', '')),
    }))


def _append_source_event(runs, run_id: str, event: dict) -> bool:
    cursor = 0
    while True:
        page = runs.replay(run_id, cursor)
        if page is None or page.cursor_reset:
            return False
        if page.caught_up:
            return runs.append_event(run_id, page.next_cursor, event)
        if page.next_cursor <= cursor:
            return False
        cursor = page.next_cursor


def _source_claim_exists(runs, run_id: str) -> bool:
    cursor = 0
    while True:
        page = runs.replay(run_id, cursor)
        if page is None or page.cursor_reset:
            return False
        if any(e.get('type') == 'execution_recovery_claim' for e in page.events):
            return True
        if page.caught_up or page.next_cursor <= cursor:
            return False
        cursor = page.next_cursor


def _resume_candidate(candidate: dict, *, runtime, definition_service_for_owner,
                      run_service_for_owner, resume_for_created_by=None, before_submit=None) -> str:
    from lib.orchestration.runtime_start_service import OrchestrationRuntimeStartService
    owner, tenant = int(candidate['user_id']), str(candidate.get('tenant_id') or '')
    callback = (resume_for_created_by or {}).get(candidate.get('created_by'))
    if callback is not None:
        return callback(
            run_service_for_owner(owner, tenant), str(candidate['run_id']),
            owner_user_id=owner, tenant_id=tenant,
            **({'before_submit': before_submit} if before_submit is not None else {}),
        )
    return OrchestrationRuntimeStartService(
        runtime,
        definition_service=lambda: definition_service_for_owner(owner, tenant),
        run_service=lambda: run_service_for_owner(owner, tenant),
    ).resume(str(candidate['run_id']), owner_user_id=owner)


def _retryable_recovery_failure(error: BaseException) -> bool:
    from lib.orchestration.execution_journal import RecoveryDeferred
    from lib.storage.errors import StorageError
    if isinstance(error, RecoveryDeferred):
        return True
    current = error
    for _ in range(16):
        if isinstance(current, StorageError) and (
            current.retryable or _rust_call('continuity.is_retryable_storage_code', {'code': str(current.code or '')})
        ):
            return True
        current = current.__cause__ or current.__context__
        if current is None:
            break
    return False


def run_boot_continuity_pass(
    *, candidates, auto_created_by=frozenset(), runtime=None,
    definition_service_for_owner=None, run_service_for_owner=None,
    resume_for_created_by=None, source_cursor_bound_created_by=frozenset(),
    environ=None, now: float | None = None,
) -> dict:
    summary = {'resumed': 0, 'refused': 0, 'deferred': 0, 'exhausted': 0, 'skipped': 0}
    rows = [row for row in (candidates or []) if isinstance(row, dict)]
    if not rows or not auto_resume_enabled(environ) or (runtime is None and not resume_for_created_by):
        summary['skipped'] = len(rows)
        return summary
    if definition_service_for_owner is None:
        from lib.orchestration.definition_service import OrchestrationDefinitionService
        definition_service_for_owner = lambda owner, tenant: OrchestrationDefinitionService.for_owner(owner, tenant_id=tenant)
    if run_service_for_owner is None:
        from lib.orchestration.run_service import OrchestrationRunService
        from lib.orchestration.sidecar_run_store import SidecarOrchestrationRunStore
        run_service_for_owner = lambda owner, tenant: OrchestrationRunService(SidecarOrchestrationRunStore(owner, tenant_id=tenant))

    for row in rows:
        run_id = str(row.get('run_id') or '')
        if not run_id or row.get('created_by') not in auto_created_by or (
            runtime is None and row.get('created_by') not in (resume_for_created_by or {})
        ):
            summary['skipped'] += 1
            continue
        source_issued = False
        source_cursor_bound = row.get('created_by') in source_cursor_bound_created_by
        try:
            runs = run_service_for_owner(int(row['user_id']), str(row.get('tenant_id') or ''))
            if _source_claim_exists(runs, run_id):
                summary['skipped'] += 1
                continue

            def before_submit():
                nonlocal source_issued
                from lib.orchestration.execution_journal import RecoveryDeferred
                if source_issued or not _append_source_event(runs, run_id, {
                    'type': EVENT_DEFERRED, 'automatic': True, 'reason': 'awaiting_successor_journal',
                }):
                    raise RecoveryDeferred('Recovery source audit was not acknowledged before submission')
                source_issued = True

            successor = _resume_candidate(
                row, runtime=runtime, definition_service_for_owner=definition_service_for_owner,
                run_service_for_owner=run_service_for_owner, resume_for_created_by=resume_for_created_by,
                before_submit=before_submit if source_cursor_bound else None,
            )
            if not source_cursor_bound:
                ev = _rust_call('continuity.post_resume_event', {
                    'acknowledged': _source_claim_exists(runs, run_id), 'successor': successor,
                })
                _append_source_event(runs, run_id, ev)
            summary['resumed'] += 1
        except Exception as exc:
            retryable = source_issued or _retryable_recovery_failure(exc)
            fail = _rust_call('continuity.failure_event', {'retryable': retryable, 'error': str(exc)})
            logger.warning('[Continuity] auto-resume %s run=%s: %s', fail['summary_key'], run_id, fail['reason'])
            try:
                if not source_issued:
                    _append_source_event(runs, run_id, fail['event'])
            except Exception:
                logger.warning('[Continuity] recovery decision event failed run=%s', run_id, exc_info=True)
            summary[fail['summary_key']] += 1
    return summary


__all__ = [
    'EVENT_RESUMED', 'EVENT_REFUSED', 'EVENT_DEFERRED', 'EVENT_EXHAUSTED',
    'auto_resume_enabled', 'run_boot_continuity_pass',
]
