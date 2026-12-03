"""Owner-scoped, explicit recovery of a process-interrupted durable Flow (Rust-backed)."""

from __future__ import annotations

from lib.goal_runs.contract import GOAL_EXECUTION_LAUNCH_FORMATS
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.errors import RunRecoveryError
from lib.orchestration.execution_journal import RecoveryRefused, read_journal


def recovery_run_id(source_run_id: str) -> str:
    return _rust_call('recovery.run_id', {'source_run_id': source_run_id})


def _interrupted(run) -> bool:
    return bool(_rust_call('recovery.is_interrupted_run', {'run': run}))


def load_recovery_records(runs, run_id: str, *, owner_user_id=None):
    from lib.orchestration.invocation_recovery import completion_resolver
    reconcile = completion_resolver(owner_user_id) if owner_user_id is not None else None
    visited, original, goal_formats = set(), None, list(GOAL_EXECUTION_LAUNCH_FORMATS)
    while True:
        if run_id in visited:
            raise RunRecoveryError('Recovery history contains a cycle')
        visited.add(run_id)
        run = runs.get_execution_snapshot(run_id)
        if run is None:
            raise RunRecoveryError('Run or required recovery history not found', not_found=True)
        if not _interrupted(run):
            raise RunRecoveryError('Only a run interrupted by restart or continuation handoff can be resumed')
        if original is None:
            original = run
        elif run.get('definition') != original.get('definition') or run.get('input', '') != original.get('input', ''):
            raise RunRecoveryError('Recovery ancestor definition/input changed')
        cursor, events = 0, []
        while True:
            page = runs.replay(run_id, cursor)
            if page is None or page.cursor_reset:
                raise RunRecoveryError('Recovery history disappeared during replay')
            events.extend(_rust_call('recovery.scan_page', {
                'events': page.events, 'is_original': run_id == original['id'], 'goal_formats': goal_formats,
            }))
            if page.caught_up:
                break
            if page.next_cursor <= cursor:
                raise RunRecoveryError('Recovery history cursor did not advance')
            cursor = page.next_cursor
        try:
            records, parent = read_journal(
                events, definition=run['definition'], initial_context=run.get('input', ''), reconcile_agent=reconcile,
            )
        except RecoveryRefused as exc:
            raise RunRecoveryError(str(exc)) from exc
        if not parent:
            return original, records
        run_id = parent


def record_recovery_claim(runs, source_id: str, successor_id: str):
    cursor = 0
    while True:
        page = runs.replay(source_id, cursor)
        if page is None or page.cursor_reset:
            raise RunRecoveryError('Recovery source disappeared before launch')
        existing = _rust_call('recovery.scan_claims', {'events': page.events, 'current_successor': ''})
        if existing:
            if existing == successor_id:
                return
            raise RunRecoveryError('Recovery source already has a different successor')
        if page.caught_up:
            break
        if page.next_cursor <= cursor:
            raise RunRecoveryError('Recovery source cursor did not advance')
        cursor = page.next_cursor
    if not runs.append_event(source_id, page.next_cursor, {'type': 'execution_recovery_claim', 'successor_run_id': successor_id}):
        if recovery_claim_successor(runs, source_id) == successor_id:
            return
        raise RunRecoveryError('Could not commit recovery launch claim')


def recovery_claim_successor(runs, source_id: str) -> str:
    cursor, successor = 0, ''
    while True:
        page = runs.replay(source_id, cursor)
        if page is None or page.cursor_reset:
            raise RunRecoveryError('Recovery source history disappeared')
        successor = _rust_call('recovery.scan_claims', {'events': page.events, 'current_successor': successor})
        if page.caught_up:
            return successor
        if page.next_cursor <= cursor:
            raise RunRecoveryError('Recovery source cursor did not advance')
        cursor = page.next_cursor
