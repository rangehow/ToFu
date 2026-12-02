"""Checkpointed, capability-neutral stage graphs for long productions (Rust-backed)."""

from __future__ import annotations

import time
from dataclasses import dataclass
from typing import Any, Callable, Optional

from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['Stage', 'StageAborted', 'StageFailed', 'run_stages',
           'run_independent_stages', 'load_state', 'stage_is_done',
           'stage_artifact']

STATE_VERSION = 1


class StageAborted(Exception):
    """The job's abort signal fired between (or inside) stages."""


class StageFailed(Exception):
    """A stage exhausted its attempts. Carries the stage name + gate errors."""

    def __init__(self, stage: str, detail: str, errors: Optional[list] = None):
        super().__init__(f'stage {stage!r} failed: {detail}')
        self.stage = stage
        self.detail = detail
        self.errors = list(errors or [])


@dataclass(frozen=True)
class Stage:
    """One step of a production recipe."""

    name: str
    run: Callable[[dict], Any]
    gate: Optional[Callable[[dict, Any], list]] = None
    retry: int = 0
    resumable: bool = True
    resume_ttl_s: Optional[float] = None
    checkpoint_version: str = ''
    checkpoint_contract: str = ''


def _ev(kind: str, stage: str, **fields) -> dict:
    return _rust_call('production.stages.format_event',
                      {'kind': kind, 'stage': stage, **fields}, sanitize=True)


def load_state(state_path: str) -> dict:
    """Read the pipeline state file; a missing/corrupt file reads as empty."""
    res = _rust_call('production.stages.load_state', {'state_path': state_path})
    if res['incompatible']:
        logger.info('[Stages] ignoring incompatible state at %s', state_path)
    return res['state']


def stage_is_done(state: dict, name: str) -> bool:
    entry = (state.get('stages') or {}).get(name)
    return bool(isinstance(entry, dict) and entry.get('ok'))


def stage_artifact(state: dict, name: str) -> Any:
    entry = (state.get('stages') or {}).get(name)
    return entry.get('artifact') if isinstance(entry, dict) else None


def _commit(state_path: str, state: dict, stage: Stage, artifact: Any) -> None:
    """Atomically record ``stage`` as done. This IS the checkpoint."""
    from lib.json_store import write_json_atomic
    entries = state.setdefault('stages', {})
    missing = object()
    previous = entries.get(stage.name, missing)
    entry = _rust_call('production.stages.build_commit_entry', {
        'now': time.time(),
        'checkpoint_version': stage.checkpoint_version,
        'checkpoint_contract': stage.checkpoint_contract,
    })
    entry['artifact'] = artifact
    entries[stage.name] = entry
    state['version'] = STATE_VERSION
    try:
        write_json_atomic(state_path, state)
    except Exception:
        if previous is missing:
            entries.pop(stage.name, None)
        else:
            entries[stage.name] = previous
        raise


def _checkpoint_reusable(state: dict, stage: Stage, now: float) -> tuple[bool, str]:
    """Return whether a completed checkpoint satisfies this stage contract."""
    if not stage_is_done(state, stage.name):
        return False, 'missing'
    raw_entry = state['stages'][stage.name]
    entry_meta = {k: raw_entry[k] for k in ('at', 'checkpoint_version', 'checkpoint_contract')
                  if k in raw_entry}
    res = _rust_call('production.stages.checkpoint_reusable', {
        'entry': entry_meta, 'checkpoint_version': stage.checkpoint_version,
        'checkpoint_contract': stage.checkpoint_contract,
        'resume_ttl_s': stage.resume_ttl_s, 'now': now,
    }, sanitize=True)
    if res.get('debug'):
        logger.debug('[Production] invalid checkpoint timestamp: %s', res['debug'])
    return bool(res['reusable']), res['reason']


def _verify_artifact(stage, ctx, artifact, *, aborted, abort_exceptions, checkpoint=False):
    if aborted():
        raise StageAborted(f'aborted before validating stage {stage.name!r}')
    try:
        errors = list(stage.gate(ctx, artifact) or []) if stage.gate else []
    except (StageAborted, *abort_exceptions):
        raise
    except Exception as exc:
        if aborted():
            raise StageAborted(f'aborted while validating stage {stage.name!r}') from exc
        phase = 'checkpoint' if checkpoint else 'artifact'
        raise StageFailed(stage.name,
                          f'{phase} verification failed: {type(exc).__name__}: {exc}') from exc
    if aborted():
        raise StageAborted(f'aborted after validating stage {stage.name!r}')
    return errors


def _adopt_checkpoint_contract(state_path: str, state: dict, stage: Stage) -> None:
    if stage.checkpoint_contract and not state['stages'][stage.name].get('checkpoint_contract'):
        from lib.json_store import write_json_atomic
        entry = state['stages'][stage.name]
        state['stages'][stage.name] = dict(entry, checkpoint_contract=stage.checkpoint_contract)
        try:
            write_json_atomic(state_path, state)
        except Exception as exc:
            state['stages'][stage.name] = entry
            raise StageFailed(stage.name, 'checkpoint contract adoption failed') from exc


def _checked_checkpoint(state, stage, ctx, *, state_path, aborted, abort_exceptions,
                        emit, index, total):
    reusable, reason = _checkpoint_reusable(state, stage, time.time())
    if not stage.resumable or not reusable:
        return reusable, reason
    try:
        errors = _verify_artifact(stage, ctx, stage_artifact(state, stage.name),
                                  aborted=aborted, abort_exceptions=abort_exceptions,
                                  checkpoint=True)
        if not errors:
            _adopt_checkpoint_contract(state_path, state, stage)
            if aborted():
                raise StageAborted(f'aborted after adopting stage {stage.name!r}')
    except StageFailed as exc:
        emit(_ev('failed', stage.name, index=index, total=total,
                 detail=exc.detail, errors=exc.errors))
        raise
    if errors:
        return False, 'checkpoint gate rejected: ' + '; '.join(str(e) for e in errors[:4])
    return True, ''


def _apply_invalidation(state_path: str, state: dict, artifacts: dict, *,
                        targets: list, pending_specs: list, total: int,
                        mode: str, emit, dependents: tuple = ()) -> None:
    entries = state.setdefault('stages', {})
    plan = _rust_call('production.stages.plan_invalidation', {
        'existing_keys': list(entries), 'targets': targets,
        'pending_specs': pending_specs, 'dependents': list(dependents),
        'total': total, 'mode': mode,
    })
    removed = plan['removed']
    if not removed:
        return
    for name in removed:
        entries.pop(name, None)
        artifacts.pop(name, None)
    from lib.json_store import write_json_atomic
    state['version'] = STATE_VERSION
    write_json_atomic(state_path, state)
    label = 'dependents' if mode == 'independent' else 'suffix'
    for ev in plan['events']:
        logger.info('[Stages] %s: checkpoint invalidated (%s); %s=%s',
                    ev['stage'], ev['reason'], label, ','.join(ev['stages']))
        emit(ev)


def _make_emit(emit):
    def _emit(event: dict) -> None:
        if emit is None:
            return
        try:
            emit(event)
        except Exception as exc:
            logger.debug('[Stages] emit failed for %s: %s', event.get('type'), exc)
    return _emit


def _execute_stage(stage: Stage, ctx: dict, *, index: int, total: int,
                   emit: Callable[[dict], None], aborted: Callable[[], bool],
                   abort_exceptions: tuple = ()) -> tuple[Any, float]:
    attempts = max(1, stage.retry + 1)
    last_detail, last_errors, last_exc = '', [], None
    for attempt in range(1, attempts + 1):
        if aborted():
            raise StageAborted(f'aborted in stage {stage.name!r}')
        emit(_ev('started', stage.name, index=index, total=total, attempt=attempt))
        started = time.time()
        try:
            artifact = stage.run(ctx)
        except (StageAborted, *abort_exceptions):
            raise
        except Exception as exc:
            if aborted():
                raise StageAborted(f'aborted in stage {stage.name!r}') from exc
            last_detail, last_errors, last_exc = f'{type(exc).__name__}: {exc}', [], exc
            logger.warning('[Stages] %s attempt %d/%d raised: %s',
                           stage.name, attempt, attempts, exc, exc_info=True)
            continue
        errors = _verify_artifact(stage, ctx, artifact, aborted=aborted,
                                  abort_exceptions=abort_exceptions)
        if errors:
            last_detail, last_errors, last_exc = 'gate rejected the artifact', errors, None
            logger.warning('[Stages] %s attempt %d/%d gate errors: %s',
                           stage.name, attempt, attempts, '; '.join(str(e) for e in errors[:4]))
            if attempt < attempts:
                emit(_ev('retry', stage.name, attempt=attempt, errors=errors))
            continue
        return artifact, round(time.time() - started, 2)
    raise StageFailed(stage.name, last_detail or 'unknown failure', last_errors) from last_exc


def run_stages(stages: list, ctx: dict, *, state_path: str,
               emit: Optional[Callable[[dict], None]] = None,
               abort_check: Optional[Callable[[], bool]] = None,
               abort_exceptions: tuple = ()) -> dict:
    artifacts = ctx.setdefault('artifacts', {})
    state = load_state(state_path)
    total, _emit = len(stages), _make_emit(emit)
    _aborted = lambda: bool(abort_check is not None and abort_check())

    for index, stage in enumerate(stages, 1):
        if _aborted():
            raise StageAborted(f'aborted before stage {stage.name!r}')
        reusable, stale_reason = _checked_checkpoint(
            state, stage, ctx, state_path=state_path, aborted=_aborted,
            abort_exceptions=abort_exceptions, emit=_emit, index=index, total=total)
        if stage.resumable and reusable:
            artifacts[stage.name] = stage_artifact(state, stage.name)
            logger.info('[Stages] %s: resumed from checkpoint (skipped)', stage.name)
            _emit(_ev('skipped', stage.name, index=index, total=total, resumed=True))
            continue
        _apply_invalidation(
            state_path, state, artifacts,
            targets=[s.name for s in stages[index - 1:]],
            pending_specs=[{'stage': stage.name, 'index': index,
                            'resumable': stage.resumable, 'stale_reason': stale_reason}],
            total=total, mode='suffix', emit=_emit)
        try:
            artifact, elapsed = _execute_stage(
                stage, ctx, index=index, total=total,
                emit=_emit, aborted=_aborted, abort_exceptions=abort_exceptions)
        except StageFailed as exc:
            _emit(_ev('failed', stage.name, index=index, total=total,
                      detail=exc.detail, errors=exc.errors))
            raise
        artifacts[stage.name] = artifact
        try:
            _commit(state_path, state, stage, artifact)
        except Exception as exc:
            artifacts.pop(stage.name, None)
            failure = StageFailed(stage.name,
                                  f'checkpoint commit failed: {type(exc).__name__}: {exc}')
            _emit(_ev('failed', stage.name, index=index, total=total,
                      detail=failure.detail, errors=[]))
            raise failure from exc
        logger.info('[Stages] %s done in %.2fs (%d/%d)', stage.name, elapsed, index, total)
        _emit(_ev('done', stage.name, index=index, total=total, elapsed_s=elapsed))
    return artifacts


def run_independent_stages(
    stages: list, ctx: dict, *, state_path: str, max_workers: Optional[int] = None,
    dependent_stage_names=(), emit: Optional[Callable[[dict], None]] = None,
    abort_check: Optional[Callable[[], bool]] = None, abort_exceptions: tuple = (),
) -> dict:
    stages = list(stages or [])
    artifacts = ctx.setdefault('artifacts', {})
    if not stages:
        return artifacts
    dependents = tuple(_rust_call('production.stages.validate_independent', {
        'names': [stage.name for stage in stages],
        'dependent_stage_names': list(dependent_stage_names),
    })['dependents'])
    state = load_state(state_path)
    total, _emit = len(stages), _make_emit(emit)
    _aborted = lambda: bool(abort_check is not None and abort_check())

    pending: list[tuple[int, Stage, str]] = []
    targets: list[str] = []
    for index, stage in enumerate(stages, 1):
        if _aborted():
            raise StageAborted(f'aborted before independent stage {stage.name!r}')
        reusable, stale_reason = _checked_checkpoint(
            state, stage, ctx, state_path=state_path, aborted=_aborted,
            abort_exceptions=abort_exceptions, emit=_emit, index=index, total=total)
        if stage.resumable and reusable:
            artifacts[stage.name] = stage_artifact(state, stage.name)
            logger.info('[Stages] %s: resumed independent checkpoint (skipped)', stage.name)
            _emit(_ev('skipped', stage.name, index=index, total=total, resumed=True))
            continue
        pending.append((index, stage, stale_reason))
        targets.append(stage.name)
        targets.extend(dependents)
    _apply_invalidation(
        state_path, state, artifacts, targets=targets, dependents=dependents,
        pending_specs=[{'stage': s.name, 'index': i, 'resumable': s.resumable, 'stale_reason': r}
                       for i, s, r in pending],
        total=total, mode='independent', emit=_emit)
    if not pending:
        return artifacts

    from concurrent.futures import CancelledError, FIRST_COMPLETED, wait
    from lib.production.concurrency import production_executor

    active, failures, abort_failure = {}, {}, None

    def _failed(index, stage, failure):
        failures[index] = failure
        _emit(_ev('failed', stage.name, index=index, total=total,
                  detail=failure.detail, errors=failure.errors))

    def _settle(done):
        nonlocal abort_failure
        for (index, stage), future in sorted(
                ((active.pop(f), f) for f in done), key=lambda item: item[0][0]):
            try:
                artifact, elapsed = future.result()
            except CancelledError as exc:
                if future.cancelled() and (abort_failure is not None or failures):
                    continue
                if isinstance(exc, (StageAborted, *abort_exceptions)):
                    abort_failure = abort_failure or exc
                else:
                    _failed(index, stage, StageFailed(stage.name, 'stage future cancelled'))
            except (StageAborted, *abort_exceptions) as exc:
                abort_failure = abort_failure or exc
            except StageFailed as exc:
                _failed(index, stage, exc)
            except Exception as exc:
                _failed(index, stage, StageFailed(stage.name, f'{type(exc).__name__}: {exc}'))
            else:
                artifacts[stage.name] = artifact
                try:
                    _commit(state_path, state, stage, artifact)
                except Exception as exc:
                    artifacts.pop(stage.name, None)
                    _failed(index, stage, StageFailed(
                        stage.name, f'checkpoint commit failed: {type(exc).__name__}: {exc}'))
                    continue
                logger.info('[Stages] %s done in %.2fs (independent %d/%d)',
                            stage.name, elapsed, index, total)
                _emit(_ev('done', stage.name, index=index, total=total, elapsed_s=elapsed))

    def _observe_abort():
        nonlocal abort_failure
        if _aborted() and abort_failure is None:
            abort_failure = StageAborted('aborted during independent stage batch')

    with production_executor(name='production-stage', idle_reuse_hint=max_workers) as pool:
        for index, stage, _stale_reason in pending:
            _settle([f for f in active if f.done()])
            _observe_abort()
            if abort_failure is not None or failures:
                break
            try:
                future = pool.submit(_execute_stage, stage, ctx, index=index, total=total,
                                     emit=_emit, aborted=_aborted,
                                     abort_exceptions=abort_exceptions)
            except (StageAborted, *abort_exceptions) as exc:
                abort_failure = exc
                break
            except Exception as exc:
                _failed(index, stage, StageFailed(
                    stage.name, f'stage worker could not start: {type(exc).__name__}: {exc}'))
                break
            active[future] = (index, stage)
        while active:
            if abort_failure is not None or failures:
                for future in active:
                    future.cancel()
            done, _ = wait(active, return_when=FIRST_COMPLETED)
            _settle(done)
            _observe_abort()

    if abort_failure is not None:
        raise abort_failure
    if failures:
        raise failures[min(failures)]
    return artifacts
