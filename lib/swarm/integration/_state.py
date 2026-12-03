"""lib/swarm/integration/_state.py — process-wide swarm session registry (Rust-backed planners)."""

from __future__ import annotations

from contextlib import contextmanager
import threading
import time

from lib import agent_inbox
from lib.identity import require_user_id
from lib.log import get_logger
from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.integration._config import MAX_SESSIONS, SESSION_TTL_SECONDS, _CLEANUP_INTERVAL
from lib.swarm.master import MasterOrchestrator, _checkpoint_outcome  # noqa: F401
from lib.swarm.persistence_contract import SWARM_SESSION_TERMINAL_STATUSES  # noqa: F401

logger = get_logger(__name__)
_exec_rust = _rust_op("execution")
_snap_rust = _rust_op("snapshot")
_life_rust = _rust_op("lifecycle")

_autocontinue_inflight: set[str] = set()
_autocontinue_lock = threading.Lock()

_active_sessions: dict[str, MasterOrchestrator] = {}
_session_reservations: set[str] = set()
_session_timestamps: dict[str, float] = {}
_key_aliases: dict[str, str] = {}
_sessions_lock = threading.Lock()
_last_cleanup: float = 0.0
_cleanup_timer: threading.Timer | None = None
_cleanup_timer_starts = 0
_cleanup_timer_retirements = 0
_RETIRED_ALIAS_CAPACITY = max(8, MAX_SESSIONS * 4)
_stop_addresses: dict[tuple[int, str], dict] = {}
_retiring_sessions: dict[str, threading.Event] = {}
_retirement_workers: set[threading.Thread] = set()
_STOPPABLE_AGENT_STATUSES = frozenset({'running', 'retrying'})


class SwarmSessionConflict(RuntimeError):
    """The same session identity is already active or reserved."""


def task_has_running_agents(*, task_id: str, user_id: int) -> bool:
    with _sessions_lock:
        return any(
            (getattr(s, '_spawning_task_id', None)
             or (getattr(s, '_parent_task_proxy', {}).get('config') or {}).get('_swarmParentTaskId')
             or s.task_id) == task_id
            and s.user_id == user_id and not s.is_terminated
            for s in _active_sessions.values()
        )


def _resolve_key(arg: str) -> str:
    return _key_aliases.get(arg, arg)


def _purge_aliases_locked(key: str) -> None:
    for alias in [a for a, k in _key_aliases.items() if k == key]:
        _key_aliases.pop(alias, None)


def _key_is_live(swarm_key: str) -> bool:
    if not swarm_key:
        return False
    try:
        from lib.tasks_pkg.manager.runtime import chat_task_runtime
        t = chat_task_runtime.get(swarm_key)
        if t is not None and t.get('status') not in ('done', 'error', 'aborted'):
            return True
        return any(
            t.get('convId') == swarm_key and t.get('status') not in ('done', 'error', 'aborted')
            for t in chat_task_runtime.snapshot()
        )
    except Exception as e:
        logger.debug('[Swarm] key liveness check failed for %s: %s', swarm_key, e)
        return False


def _session_is_producing(swarm_key: str) -> bool:
    try:
        session = _active_sessions.get(swarm_key)
        if session is None or getattr(session, 'is_terminated', False):
            return False
        beacon = getattr(session, 'progress_beacon', None)
        if beacon is None or not beacon.tracked_agents():
            return False
        return bool(beacon.is_making_progress())
    except Exception as e:
        logger.warning('[Swarm:%s] liveness probe failed during TTL sweep (keeping session): %s', swarm_key, e)
        return True


def _cleanup_stale_sessions():
    global _last_cleanup
    import lib.swarm.integration as _pkg
    now = time.time()
    if now - getattr(_pkg, '_last_cleanup', _last_cleanup) < 60:
        return
    _last_cleanup = _pkg._last_cleanup = now
    entries = []
    for key in list(dict.fromkeys([*_session_timestamps, *_active_sessions])):
        sess = _active_sessions.get(key)
        ts = _session_timestamps.get(key, 0.0)
        has_driver = bool(getattr(sess, 'has_live_driver', False))
        has_work = getattr(sess, 'has_live_work', False) is True
        past_ttl = (key in _session_timestamps) and (now - ts > SESSION_TTL_SECONDS)
        key_live = bool(_key_is_live(key)) if (past_ttl and not has_driver and not has_work) else False
        producing = bool(_session_is_producing(key)) if (past_ttl and not has_driver and not has_work and not key_live) else False
        entries.append({
            "key": key, "timestamp": float(ts) if key in _session_timestamps else now,
            "has_live_driver": has_driver, "has_live_work": has_work,
            "key_is_live": key_live, "is_producing": producing,
            "is_restart_suspended": getattr(sess, 'is_restart_suspended', False) is True,
            "is_terminated": bool(getattr(sess, 'is_terminated', False)),
            "in_active_sessions": key in _active_sessions,
        })
    plan = _exec_rust("plan_stale_session_cleanup", entries=entries, now=float(now),
                      ttl_seconds=float(SESSION_TTL_SECONDS), max_sessions=int(MAX_SESSIONS))
    for key in plan["retire_suspended"]:
        _retire_terminal_session_locked(key)
    expired = []
    for key in plan["expire_keys"]:
        session = _active_sessions.pop(key, None)
        _session_timestamps.pop(key, None)
        _purge_aliases_locked(key)
        _retiring_sessions[key] = threading.Event()
        expired.append((key, session))
    if expired:
        _start_retirement_worker_locked(expired)
    for key in plan["evict_terminal_excess"]:
        _retire_terminal_session_locked(key)


def _start_retirement_worker_locked(expired: list[tuple[str, object]]) -> None:
    worker = threading.Thread(target=_retire_expired_sessions, args=(expired,),
                              name='swarm-session-retire', daemon=True)
    _retirement_workers.add(worker)
    try:
        worker.start()
    except BaseException:
        _retirement_workers.discard(worker)
        for key, _ in expired:
            if (ev := _retiring_sessions.pop(key, None)) is not None:
                ev.set()
        raise


def _retire_expired_sessions(expired: list[tuple[str, object]]) -> None:
    try:
        for key, session in expired:
            try:
                _retire_expired_session(key, session)
            finally:
                with _sessions_lock:
                    ev = _retiring_sessions.pop(key, None)
                if ev is not None:
                    ev.set()
    finally:
        with _sessions_lock:
            _retirement_workers.discard(threading.current_thread())


def _record_results_then_delete(
    key: str, session, *, correlation=None, disposition='ordinary_retirement',
    identity=None, checkpoint_writer_epoch=None, observation=None,
) -> bool:
    from lib.swarm import persistence
    try:
        if session is not None and getattr(session, '_transient_runtime', False) is True:
            return True
        if persistence.uses_sql_lifecycle():
            if identity is None:
                identity = getattr(session, '_sql_run_identity', None)
            if identity is None:
                header = persistence.load_session(key, include_agents=False, required=True)
                if header is None:
                    return session is None
                identity = persistence.run_identity(key, header)
                if session is not None and (
                        identity['run_id'] != session.task_id or identity['owner_id'] != session.user_id
                        or identity['conversation_id'] != session.conv_id):
                    return False
            if correlation is not None:
                correlation.update(owner=identity['owner_id'], conversation=identity['conversation_id'],
                                   run=identity['run_id'])
            epoch = getattr(session, '_checkpoint_writer_epoch', 0) if session is not None else checkpoint_writer_epoch
            opts = {'observation': observation} if observation is not None else {}
            if epoch is not None and disposition != 'stop':
                opts['checkpoint_writer_epoch'] = epoch
            return persistence.dispose_run(identity, disposition, **opts)
        if session is not None:
            recorded = session.record_run_results()
        elif correlation is None:
            recorded = persistence.archive_session_results(key)
        else:
            recorded = persistence.archive_session_results(key, correlation=correlation)
    except Exception:
        if observation is not None and observation['requested']:
            return False
        if observation is None:
            logger.warning('[Swarm:%s] retirement preparation or storage failed', key, exc_info=True)
        recorded = False
    if not recorded:
        return False
    persistence.delete_session(key, **({'observation': observation} if observation is not None else {}))
    return True


def retire_previous_run_rows(swarm_key: str, swarm_run_id: str, *, identity=None) -> bool:
    from lib.swarm import persistence
    try:
        header = persistence.load_session(swarm_key, include_agents=False, required=True)
    except Exception:
        return False
    if header is None:
        return True
    prev_identity = persistence.run_identity(swarm_key, header) if identity is not None else None
    plan = _life_rust(
        "plan_retire_previous_run", swarm_run_id=swarm_run_id, header=header,
        identity=identity, previous_identity=prev_identity,
    )
    action = plan["action"]
    if action == "raise_conflict":
        from lib.storage.errors import StorageError
        raise StorageError('database_conflict', plan["message"])
    if action == "return_false":
        return False
    if action == "return_true":
        return True
    if action == "retire_exact":
        return _record_results_then_delete(
            swarm_key, None, identity=prev_identity, disposition='replacement',
            checkpoint_writer_epoch=int(plan["epoch"]))
    return _record_results_then_delete(swarm_key, None)


def reconcile_unenqueued_run(identity: dict) -> bool:
    from lib.swarm import persistence
    key = identity['swarm_key']
    row = persistence.load_session(key, include_agents=False, required=True, identity=identity)
    if row is None:
        return True
    return _record_results_then_delete(
        key, None, identity=identity, disposition='replacement',
        checkpoint_writer_epoch=row.get('checkpoint_writer_epoch', 0))


def _retire_expired_session(key: str, session) -> None:
    try:
        agent_inbox.clear(key, modes=['swarm-update'])
    except Exception as e:
        logger.warning('[Swarm:%s] expired session inbox clear failed: %s', key, e)
    from lib.tasks_pkg.message_input_receipts import mailbox_log_fields
    correlation = dict(owner=getattr(session, 'user_id', None),
                       conversation=getattr(session, 'conv_id', None),
                       run=getattr(session, 'task_id', None))
    observation = dict(requested=False, outcome='not_requested', scope='-')
    _record_results_then_delete(key, session, correlation=correlation, observation=observation)
    logger.info('Swarm mailbox retirement category=%s outcome=%s scope=%s',
                'ttl_delete_requested' if observation['requested'] else 'ttl_delete_not_requested',
                observation['outcome'], observation['scope'],
                extra={'tofu_event_name': 'swarm_mailbox_retirement',
                       'tofu_event_fields': mailbox_log_fields(**correlation)})
    with _autocontinue_lock:
        _autocontinue_inflight.discard(key)
    if session:
        try:
            session.abort()
        except Exception as e:
            logger.debug('[Swarm:%s] cleanup abort failed: %s', key, e, exc_info=True)


def _publish_cleanup_timer(timer: threading.Timer | None) -> None:
    try:
        import lib.swarm.integration as _pkg
        _pkg._cleanup_timer = timer
    except Exception:
        pass


def _retire_cleanup_timer_locked(*, expected: threading.Timer | None = None,
                                 cancel: bool = True) -> threading.Timer | None:
    global _cleanup_timer, _cleanup_timer_retirements
    timer = _cleanup_timer
    if timer is None or (expected is not None and timer is not expected):
        return None
    _cleanup_timer = None
    _cleanup_timer_retirements += 1
    _publish_cleanup_timer(None)
    if cancel:
        timer.cancel()
    return timer


def _start_cleanup_timer_locked() -> bool:
    global _cleanup_timer, _cleanup_timer_starts
    if not _active_sessions:
        return False
    current = _cleanup_timer
    if current is not None and current.is_alive():
        return False
    if current is not None:
        _retire_cleanup_timer_locked(expected=current)
    timer: threading.Timer
    timer = threading.Timer(_CLEANUP_INTERVAL, lambda: _background_cleanup(expected_timer=timer))
    timer.daemon = True
    timer.name = 'swarm-session-cleanup'
    _cleanup_timer = timer
    _cleanup_timer_starts += 1
    _publish_cleanup_timer(timer)
    try:
        timer.start()
    except BaseException:
        _retire_cleanup_timer_locked(expected=timer)
        raise
    return True


def _reconcile_cleanup_timer_locked() -> None:
    if _active_sessions:
        _start_cleanup_timer_locked()
    else:
        _retire_cleanup_timer_locked()


def _background_cleanup(expected_timer: threading.Timer | None = None) -> None:
    global _last_cleanup
    try:
        import lib.swarm.integration as _pkg
        with _sessions_lock:
            if expected_timer is not None and _cleanup_timer is not expected_timer:
                return
            if expected_timer is not None:
                _retire_cleanup_timer_locked(expected=expected_timer, cancel=False)
            _last_cleanup = _pkg._last_cleanup = 0.0
            try:
                _cleanup_stale_sessions()
            finally:
                _reconcile_cleanup_timer_locked()
    except Exception as e:
        logger.warning('[Swarm] Background cleanup error: %s', e, exc_info=True)


def _start_cleanup_timer() -> bool:
    with _sessions_lock:
        return _start_cleanup_timer_locked()


def stop_swarm_cleanup_timer(timeout: float = 2.0) -> bool:
    with _sessions_lock:
        timer = _retire_cleanup_timer_locked()
        workers = list(_retirement_workers)
    threads = ([timer] if timer is not None else []) + workers
    if not threads:
        return True
    wait_s = float(_life_rust("normalize_timeout",
                              raw=timeout if isinstance(timeout, (int, float, str, bool)) else None, default=2.0))
    deadline = time.monotonic() + wait_s
    for thread in threads:
        if thread is not threading.current_thread():
            thread.join(timeout=max(0.0, deadline - time.monotonic()))
    return not any(thread.is_alive() for thread in threads)


def swarm_cleanup_snapshot() -> dict:
    with _sessions_lock:
        timer = _cleanup_timer
        snapshot = {
            'activeSessions': len(_active_sessions), 'sessionCapacity': MAX_SESSIONS,
            'aliases': len(_key_aliases), 'retiredAliasCapacity': _RETIRED_ALIAS_CAPACITY,
            'timerAlive': bool(timer is not None and timer.is_alive()),
            'timerStarts': _cleanup_timer_starts, 'timerRetirements': _cleanup_timer_retirements,
        }
    from lib.swarm.execution_gate import process_swarm_execution_gate
    snapshot['execution'] = process_swarm_execution_gate().snapshot()
    return snapshot


def _get_session(task_id: str) -> MasterOrchestrator | None:
    with _sessions_lock:
        _cleanup_stale_sessions()
        session = _active_sessions.get(_resolve_key(task_id))
        _reconcile_cleanup_timer_locked()
        return session


def _retire_terminal_session_locked(key: str) -> None:
    session = _active_sessions.get(key)
    if (session is None or not bool(getattr(session, 'is_terminated', False))
            or getattr(session, 'has_live_work', False) is True):
        return
    _active_sessions.pop(key, None)
    _session_timestamps.pop(key, None)
    for alias in _life_rust("retired_aliases_to_prune", aliases=dict(_key_aliases),
                            active_keys=list(_active_sessions), cap=int(_RETIRED_ALIAS_CAPACITY)):
        _key_aliases.pop(alias, None)
    with _autocontinue_lock:
        _autocontinue_inflight.discard(key)


@contextmanager
def reserve_session(swarm_key: str):
    while True:
        with _sessions_lock:
            retiring = _retiring_sessions.get(swarm_key)
            if retiring is None:
                if swarm_key in _active_sessions or swarm_key in _session_reservations:
                    raise SwarmSessionConflict('swarm session already admitted')
                _session_reservations.add(swarm_key)
                break
        retiring.wait()
    try:
        yield
    finally:
        with _sessions_lock:
            _session_reservations.discard(swarm_key)


def _set_session(swarm_key: str, session: MasterOrchestrator, *,
                 task_id: str = '', reserved: bool = False, require_empty: bool = False):
    while True:
        with _sessions_lock:
            _cleanup_stale_sessions()
            retiring = _retiring_sessions.get(swarm_key)
            if retiring is None:
                if require_empty and swarm_key in _active_sessions:
                    raise SwarmSessionConflict('swarm key is already active')
                _register_session_locked(swarm_key, session, task_id=task_id, reserved=reserved)
                return
        retiring.wait()


def _register_session_locked(swarm_key: str, session: MasterOrchestrator, *,
                             task_id: str, reserved: bool) -> None:
    if swarm_key in _session_reservations and not reserved:
        raise SwarmSessionConflict('swarm recovery admission already reserved')
    missing = object()
    prev_sess = _active_sessions.get(swarm_key, missing)
    prev_ts = _session_timestamps.get(swarm_key, missing)
    has_alias = bool(task_id and task_id != swarm_key)
    prev_alias = _key_aliases.get(task_id, missing)
    _active_sessions[swarm_key] = session
    _session_timestamps[swarm_key] = time.time()
    if has_alias:
        _key_aliases[task_id] = swarm_key
    try:
        _reconcile_cleanup_timer_locked()
    except BaseException:
        if prev_sess is missing:
            _active_sessions.pop(swarm_key, None)
        else:
            _active_sessions[swarm_key] = prev_sess
        if prev_ts is missing:
            _session_timestamps.pop(swarm_key, None)
        else:
            _session_timestamps[swarm_key] = prev_ts
        if has_alias:
            if prev_alias is missing:
                _key_aliases.pop(task_id, None)
            else:
                _key_aliases[task_id] = prev_alias
        raise


def _remove_session(task_id: str, *, preserve_durable: bool = False,
                    expected=None, disposition='ordinary_retirement'):
    retirement = None
    with _sessions_lock:
        key = _resolve_key(task_id)
        if expected is not None and _active_sessions.get(key) is not expected:
            return False
        session = _active_sessions.pop(key, None)
        if not preserve_durable and getattr(session, '_sql_run_identity', None) is not None:
            retirement = _retiring_sessions[key] = threading.Event()
        _session_timestamps.pop(key, None)
        _purge_aliases_locked(key)
        _reconcile_cleanup_timer_locked()
    if preserve_durable:
        return
    try:
        agent_inbox.clear(key, modes=['swarm-update'])
        return _record_results_then_delete(key, session, disposition=disposition)
    finally:
        if retirement is not None:
            with _sessions_lock:
                _retiring_sessions.pop(key, None)
            retirement.set()


def add_session_alias(task_id: str, swarm_key: str):
    if task_id and swarm_key and task_id != swarm_key:
        with _sessions_lock:
            if swarm_key in _active_sessions:
                _key_aliases[task_id] = swarm_key


def get_active_session(task_id: str) -> MasterOrchestrator | None:
    return _get_session(task_id)


def sessions_holding_parent(task_id: str) -> list[MasterOrchestrator]:
    with _sessions_lock:
        sessions = list({id(s): s for s in _active_sessions.values()}.values())
    return [s for s in sessions if s.holds_parent(task_id)]


def _agent_status_counts(agents: list[dict]) -> dict[str, int]:
    return _snap_rust("agent_status_counts", agents=agents)


def get_swarm_status(task_id: str, *, user_id: int) -> dict | None:
    status = resident_swarm_status(task_id, user_id=user_id)
    return status if status is not None else persisted_swarm_status(task_id, user_id=user_id)


def resident_swarm_status(task_id: str, *, user_id: int) -> dict | None:
    owner_user_id = require_user_id(user_id, context='swarm status')
    session = _get_session(task_id)
    if session is None or int(session.user_id) != owner_user_id:
        return None
    try:
        return _snap_rust(
            "build_resident_swarm_status", task_id=task_id, swarm_run_id=str(session.task_id or ''),
            status_map=session.get_status(include_tool_timeline=True),
            is_terminated=bool(session.is_terminated),
            is_restart_suspended=bool(session.is_restart_suspended),
            is_draining_handoff=getattr(session, 'is_draining_handoff', False) is True,
            created_at=_session_timestamps.get(_resolve_key(task_id), 0),
        )
    except Exception as e:
        logger.warning('[swarm] Error getting status for %s: %s', task_id, e, exc_info=True)
        return {'active': True, 'known': True, 'task_id': task_id,
                'swarm_run_id': str(session.task_id or ''), 'error': str(e)}


def persisted_swarm_status(task_id: str, *, user_id: int) -> dict | None:
    user_id = require_user_id(user_id, context='swarm status')
    key = _resolve_key(task_id)
    from lib.swarm import persistence
    row = persistence.load_session(key)
    if row is None and key != task_id:
        row = persistence.load_session(task_id)
    if row is None:
        return None
    config = row.get('config') or {}
    try:
        persisted_owner = require_user_id(
            config.get('user_id') if isinstance(config, dict) else None, context='persisted swarm status')
    except ValueError:
        return None
    if persisted_owner != int(user_id):
        return None
    interrupted = False
    if row.get('status') == 'running':
        try:
            from lib.swarm.restart_recovery import restart_source_attempt
            interrupted = restart_source_attempt(row, user_id=persisted_owner) is not None
        except Exception:
            logger.warning('[Swarm:%s] restart provenance unavailable', key, exc_info=True)
    return _snap_rust("project_persisted_swarm_status", row=row, task_id=task_id,
                      key=key, interrupted=interrupted)


def recorded_run_status(task_id: str, *, swarm_run_id: str, agent_ids, user_id: int) -> dict | None:
    owner = require_user_id(user_id, context='swarm run status')
    from lib.swarm import persistence
    records = [
        [str(aid), rec] for aid in agent_ids
        if (rec := persistence.load_run_result(owner_id=owner, swarm_run_id=swarm_run_id, agent_id=aid)) is not None
    ]
    return _snap_rust("project_recorded_run_status", records=records, task_id=task_id,
                      resolved_key=_resolve_key(task_id), swarm_run_id=swarm_run_id)


def list_active_swarms(*, user_id: int) -> list[dict]:
    owner_user_id = require_user_id(user_id, context='swarm activity list')
    with _sessions_lock:
        live = [(k, s, _session_timestamps.get(k, 0)) for k, s in _active_sessions.items()
                if int(s.user_id) == owner_user_id and not getattr(s, 'is_terminated', False)]
    from lib.swarm.message_receipts import resident_snapshot
    out: list[dict] = []
    for key, session, created_at in live:
        try:
            agents = [{'id': sid, **info} for sid, info in session.get_status().items()]
            with session._lock:
                specs = list(session.specs)
            out.append(_life_rust(
                "build_active_swarm_summary", swarm_key=key, swarm_id=str(session.task_id),
                conv_id=str(session.conv_id), agents=agents,
                messages=resident_snapshot(session, agents, specs), created_at=created_at,
            ))
        except Exception as e:
            logger.warning('[swarm] activity snapshot failed for %s: %s', key, e, exc_info=True)
    return out


def suspend_swarms_for_restart() -> int:
    with _sessions_lock:
        sessions = list(_active_sessions.values())
    seen, suspended = set(), 0
    for session in sessions:
        if id(session) not in seen and not session.is_terminated:
            seen.add(id(session))
            session.suspend_for_restart()
            suspended += 1
    return suspended


def abort_swarm(task_id: str, *, user_id: int) -> dict:
    from lib.swarm import persistence
    owner_user_id = require_user_id(user_id, context='swarm abort')
    address = (owner_user_id, task_id)
    with _sessions_lock:
        target = next(((k, c) for k, c in _active_sessions.items()
                       if c.task_id == task_id and int(c.user_id) == owner_user_id), None)
        identity = _stop_addresses.get(address)
        if target is not None:
            key, session = target
            identity = getattr(session, '_sql_run_identity', None) or identity
            if identity is not None:
                _stop_addresses.pop(address, None)
                _stop_addresses[address] = dict(identity)
                if len(_stop_addresses) > _RETIRED_ALIAS_CAPACITY:
                    _stop_addresses.pop(next(iter(_stop_addresses)))
    succeeded = {'success': True, 'outcome': 'aborted', 'task_id': task_id}
    try:
        if target is not None:
            session.abort()
            reclaimed = _remove_session(key, expected=session, disposition='stop')
            if reclaimed or (identity is None and not persistence.uses_sql_lifecycle()):
                return succeeded
        if identity is not None:
            receipt = persistence.read_lifecycle(identity)
            if receipt and receipt.get('disposition') == 'stop':
                return succeeded
            if target is None and receipt and receipt.get('disposition') is None:
                if persistence.dispose_run(identity, 'stop'):
                    return succeeded
        else:
            if persistence.has_committed_stop(run_id=task_id, owner_id=owner_user_id):
                return succeeded
            if target is None:
                return {'success': False, 'outcome': 'not_found', 'error': 'No active swarm for this run'}
    except Exception:
        logger.warning('[swarm] Stop outcome unconfirmed for run %s', task_id, exc_info=True)
    return {'success': False, 'outcome': 'failed', 'error': 'Swarm Stop durability not confirmed'}


def stop_swarm_agent(swarm_id: str, agent_id: str, *, user_id: int) -> dict:
    owner_user_id = require_user_id(user_id, context='swarm agent stop')
    with _sessions_lock:
        session = next((c for c in _active_sessions.values()
                        if c.task_id == swarm_id and int(c.user_id) == owner_user_id), None)
    status = str((session.get_status().get(agent_id) or {}).get('status') or '') if session is not None else ''
    kill_ok = bool(session.kill_agent(agent_id)) if (session is not None and status in _STOPPABLE_AGENT_STATUSES) else False
    return _life_rust("plan_stop_swarm_agent", has_session=session is not None, status=status, kill_ok=kill_ok)
