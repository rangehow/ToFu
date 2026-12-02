"""lib/swarm/integration/_state.py — process-wide swarm session registry."""

from __future__ import annotations


from contextlib import contextmanager
import threading
import time

from lib import agent_inbox
from lib.identity import require_user_id
from lib.log import get_logger
from lib.swarm.integration._config import (
    MAX_SESSIONS,
    SESSION_TTL_SECONDS,
    _CLEANUP_INTERVAL,
)
from lib.swarm.master import MasterOrchestrator, _checkpoint_outcome
from lib.swarm.persistence_contract import SWARM_SESSION_TERMINAL_STATUSES

logger = get_logger(__name__)

# ═══════════════════════════════════════════════════════════
#  Auto-continue (Phase 2) shared state
# ═══════════════════════════════════════════════════════════

#: conv keys with an auto-continue in flight (latch against double-fire when
#: several agents settle near-simultaneously / from spawn-more waves).
_autocontinue_inflight: set[str] = set()
_autocontinue_lock = threading.Lock()

# ═══════════════════════════════════════════════════════════
#  Session registry
# ═══════════════════════════════════════════════════════════

#: Swarm sessions are keyed by a STABLE *swarm key* — the conversation id
_active_sessions: dict[str, MasterOrchestrator] = {}

_session_reservations: set[str] = set()
_session_timestamps: dict[str, float] = {}
_key_aliases: dict[str, str] = {}
_sessions_lock = threading.Lock()
_last_cleanup: float = 0.0
_cleanup_timer: threading.Timer | None = None


def task_has_running_agents(*, task_id: str, user_id: int) -> bool:
    """Fence an owning task's worktree until its registered children settle."""
    with _sessions_lock:
        return any((getattr(session, '_spawning_task_id', None)
                    or (getattr(session, '_parent_task_proxy', {}).get('config') or {}).get('_swarmParentTaskId')
                    or session.task_id) == task_id
                   and session.user_id == user_id
                   and not session.is_terminated for session in _active_sessions.values())
_cleanup_timer_starts = 0
_cleanup_timer_retirements = 0
_RETIRED_ALIAS_CAPACITY = max(8, MAX_SESSIONS * 4)
# Recent Stop addresses only; SQL owns the outcome. Never repopulate a
# missing address by following a conversation key or task alias.
_stop_addresses: dict[tuple[int, str], dict] = {}
#: Keys whose TTL teardown (inbox clear, durable delete, abort) runs on a
_retiring_sessions: dict[str, threading.Event] = {}
_retirement_workers: set[threading.Thread] = set()


class SwarmSessionConflict(RuntimeError):
    """The same session identity is already active or reserved."""


def _resolve_key(arg: str) -> str:
    """Map a task_id (or already-a-key) to its swarm key via the alias table."""
    return _key_aliases.get(arg, arg)


# ── Cleanup ──────────────────────────────────────────────

def _key_is_live(swarm_key: str) -> bool:
    """True if ANY non-terminal task belongs to this swarm key's conversation."""
    if not swarm_key:
        return False
    try:
        from lib.tasks_pkg.manager.runtime import chat_task_runtime
        # Direct task-id hit.
        t = chat_task_runtime.get(swarm_key)
        if t is not None and t.get('status') not in ('done', 'error', 'aborted'):
            return True
        # Conversation-scoped: any live task in this conversation keeps the
        # swarm alive across turns.
        for t in chat_task_runtime.snapshot():
            if (t.get('convId') == swarm_key
                    and t.get('status') not in ('done', 'error', 'aborted')):
                return True
        return False
    except Exception as e:
        logger.debug('[Swarm] key liveness check failed for %s: %s', swarm_key, e)
        return False


def _session_is_producing(swarm_key: str) -> bool:
    """True while this session's agents are still emitting progress."""
    try:
        session = _active_sessions.get(swarm_key)
        if session is None:
            return False
        # A TERMINATED swarm is BY DEFINITION not producing — check this FIRST.
        if getattr(session, 'is_terminated', False):
            return False
        beacon = getattr(session, 'progress_beacon', None)
        if beacon is None:
            return False
        # An EMPTY beacon must NOT read as "producing". ``is_making_progress``
        tracked = beacon.tracked_agents()
        if not tracked:
            return False
        if beacon.is_making_progress():
            logger.info('[Swarm:%s] past TTL but still producing (%s, agents=%s) '
                        '— not reaping', swarm_key, beacon.describe(), tracked)
            return True
        return False
    except Exception as e:
        logger.warning('[Swarm:%s] liveness probe failed during TTL sweep '
                       '(keeping session): %s', swarm_key, e)
        return True


def _cleanup_stale_sessions():
    """Retire inactive memory by TTL; capacity targets never revoke live work."""
    global _last_cleanup
    # ``_last_cleanup`` is a scalar rebound via ``global`` — unlike the registry
    import lib.swarm.integration as _pkg
    now = time.time()
    _throttle = getattr(_pkg, '_last_cleanup', _last_cleanup)
    if now - _throttle < 60:
        return
    _last_cleanup = now
    _pkg._last_cleanup = now

    def _purge_aliases(key: str):
        for alias in [a for a, k in _key_aliases.items() if k == key]:
            _key_aliases.pop(alias, None)

    all_keys = list(dict.fromkeys([*_session_timestamps.keys(), *_active_sessions.keys()]))
    entries = []
    for key in all_keys:
        sess = _active_sessions.get(key)
        ts = _session_timestamps.get(key, 0.0)
        has_live_driver = bool(getattr(sess, 'has_live_driver', False))
        has_live_work = getattr(sess, 'has_live_work', False) is True
        past_ttl = (key in _session_timestamps) and (now - ts > SESSION_TTL_SECONDS)
        key_live = False
        producing = False
        if past_ttl and not has_live_driver and not has_live_work:
            key_live = bool(_key_is_live(key))
            if not key_live:
                producing = bool(_session_is_producing(key))
        entries.append({
            "key": key,
            "timestamp": float(ts) if key in _session_timestamps else now,
            "has_live_driver": has_live_driver,
            "has_live_work": has_live_work,
            "key_is_live": key_live,
            "is_producing": producing,
            "is_restart_suspended": getattr(sess, 'is_restart_suspended', False) is True,
            "is_terminated": bool(getattr(sess, 'is_terminated', False)),
            "in_active_sessions": key in _active_sessions,
        })
    from lib.swarm._rust_bridge import op as _rust_op
    plan = _rust_op("execution")(
        "plan_stale_session_cleanup",
        entries=entries,
        now=float(now),
        ttl_seconds=float(SESSION_TTL_SECONDS),
        max_sessions=int(MAX_SESSIONS),
    )
    for key in plan["retire_suspended"]:
        _retire_terminal_session_locked(key)
    expired = []
    for key in plan["expire_keys"]:
        session = _active_sessions.pop(key, None)
        _session_timestamps.pop(key, None)
        _purge_aliases(key)
        _retiring_sessions[key] = threading.Event()
        expired.append((key, session))
    if expired:
        _start_retirement_worker_locked(expired)
    for key in plan["evict_terminal_excess"]:
        _retire_terminal_session_locked(key)


def _start_retirement_worker_locked(expired: list[tuple[str, object]]) -> None:
    """Hand expired sessions' teardown to one worker. Caller holds the lock."""
    worker = threading.Thread(
        target=_retire_expired_sessions, args=(expired,),
        name='swarm-session-retire', daemon=True)
    _retirement_workers.add(worker)
    try:
        worker.start()
    except BaseException:
        # Without a worker nobody would release these keys, and a later
        # registration of one of them would wait forever. The sessions stay
        # out of memory; their durable rows remain for restart recovery.
        _retirement_workers.discard(worker)
        for key, _session in expired:
            event = _retiring_sessions.pop(key, None)
            if event is not None:
                event.set()
        raise


def _retire_expired_sessions(expired: list[tuple[str, object]]) -> None:
    """Tear down TTL-expired sessions without holding the registry lock."""
    try:
        for key, session in expired:
            try:
                _retire_expired_session(key, session)
            finally:
                with _sessions_lock:
                    event = _retiring_sessions.pop(key, None)
                if event is not None:
                    event.set()
    finally:
        with _sessions_lock:
            _retirement_workers.discard(threading.current_thread())


def _record_results_then_delete(key: str, session, *, correlation=None,
                                disposition='ordinary_retirement', identity=None,
                                checkpoint_writer_epoch=None, observation=None) -> bool:
    """Reclaim a retired session's resumable rows once its results are durable."""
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
                if session is not None and (identity['run_id'] != session.task_id
                        or identity['owner_id'] != session.user_id
                        or identity['conversation_id'] != session.conv_id):
                    return False
            if correlation is not None:
                correlation.update(owner=identity['owner_id'], conversation=identity['conversation_id'],
                                   run=identity['run_id'])
            epoch = (getattr(session, '_checkpoint_writer_epoch', 0)
                     if session is not None else checkpoint_writer_epoch)
            options = {'observation': observation} if observation is not None else {}
            if epoch is not None and disposition != 'stop':
                options['checkpoint_writer_epoch'] = epoch
            return persistence.dispose_run(identity, disposition, **options)
        if session is not None:
            recorded = session.record_run_results()
        elif correlation is None:
            recorded = persistence.archive_session_results(key)
        else:
            recorded = persistence.archive_session_results(key, correlation=correlation)
    except Exception:
        if observation is not None and observation['requested']:
            # A command or receipt read can fail after deletion commits. The
            # correlated outcome is the only claim we can make in this case.
            return False
        if observation is None:
            logger.warning('[Swarm:%s] retirement preparation or storage failed', key, exc_info=True)
        recorded = False
    if not recorded:
        logger.warning('[Swarm:%s] retirement stopped: result archive not confirmed', key)
        return False
    if observation is None:
        persistence.delete_session(key)
    else:
        persistence.delete_session(key, observation=observation)
    return True


def retire_previous_run_rows(swarm_key: str, swarm_run_id: str, *, identity=None) -> bool:
    """Record and reclaim rows an earlier run left under this conversation key."""
    from lib.swarm import persistence
    try:
        header = persistence.load_session(
            swarm_key, include_agents=False, required=True)
    except Exception:
        # load_session already logged the storage failure.
        logger.debug('[Swarm:%s] earlier-run rows not checked before a new run',
                     swarm_key)
        return False
    if header is None:
        return True
    if identity is not None:
        from lib.storage.errors import StorageError
        previous = persistence.run_identity(swarm_key, header)
        if {**previous, 'run_id': swarm_run_id} != identity:
            raise StorageError('database_conflict', 'Prior swarm run is outside the launch scope')
        if previous == identity or header.get('status') != 'terminated':
            return False  # A missing resident handle is not proof the old run ended.
        return _record_results_then_delete(swarm_key, None, identity=previous,
                                           disposition='replacement',
                                           checkpoint_writer_epoch=header.get('checkpoint_writer_epoch', 0))
    if header.get('task_id') == swarm_run_id:
        return True
    return _record_results_then_delete(swarm_key, None)


def reconcile_unenqueued_run(identity: dict) -> bool:
    """Retire only the generation whose pre-enqueue callback failed locally."""
    from lib.swarm import persistence

    key = identity['swarm_key']
    row = persistence.load_session(key, include_agents=False, required=True, identity=identity)
    if row is None:
        return True
    return _record_results_then_delete(key, None, identity=identity, disposition='replacement',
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
    # Drop the in-flight latch of a reaped conversation so it never strands.
    with _autocontinue_lock:
        _autocontinue_inflight.discard(key)
    if session:
        logger.info('[Swarm:%s] Session expired after %ds TTL — cleaning up',
                    key, SESSION_TTL_SECONDS)
        try:
            session.abort()
        except Exception as e:
            logger.debug('[Swarm:%s] cleanup abort failed: %s', key, e, exc_info=True)


def _publish_cleanup_timer(timer: threading.Timer | None) -> None:
    """Keep the facade's scalar timer seam synchronized with this owner."""
    try:
        import lib.swarm.integration as _pkg
        _pkg._cleanup_timer = timer
    except Exception as e:
        logger.debug('[Swarm] facade _cleanup_timer sync skipped: %s', e)


def _retire_cleanup_timer_locked(
    *,
    expected: threading.Timer | None = None,
    cancel: bool = True,
) -> threading.Timer | None:
    """Detach one exact timer generation. Caller holds ``_sessions_lock``."""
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
    """Start one timer iff a session needs it. Caller holds the registry lock."""
    global _cleanup_timer, _cleanup_timer_starts
    if not _active_sessions:
        return False
    current = _cleanup_timer
    if current is not None and current.is_alive():
        return False
    if current is not None:
        _retire_cleanup_timer_locked(expected=current)

    timer: threading.Timer

    def _fire() -> None:
        _background_cleanup(expected_timer=timer)

    timer = threading.Timer(_CLEANUP_INTERVAL, _fire)
    timer.daemon = True
    timer.name = 'swarm-session-cleanup'
    _cleanup_timer = timer
    _cleanup_timer_starts += 1
    _publish_cleanup_timer(timer)
    try:
        timer.start()
    except BaseException:
        # Even a partially started generation must lose registry/facade ownership.
        _retire_cleanup_timer_locked(expected=timer)
        raise
    return True


def _reconcile_cleanup_timer_locked() -> None:
    """Match timer residency to whether the registry has live value."""
    if _active_sessions:
        _start_cleanup_timer_locked()
    else:
        _retire_cleanup_timer_locked()


def _background_cleanup(
    expected_timer: threading.Timer | None = None,
) -> None:
    """Sweep one exact timer generation and re-arm only for live sessions."""
    global _last_cleanup
    try:
        import lib.swarm.integration as _pkg
        with _sessions_lock:
            if (expected_timer is not None
                    and _cleanup_timer is not expected_timer):
                return
            if expected_timer is not None:
                _retire_cleanup_timer_locked(
                    expected=expected_timer, cancel=False)
            _last_cleanup = 0.0
            _pkg._last_cleanup = 0.0
            try:
                _cleanup_stale_sessions()
            finally:
                _reconcile_cleanup_timer_locked()
    except Exception as e:
        logger.warning('[Swarm] Background cleanup error: %s', e, exc_info=True)


def _start_cleanup_timer() -> bool:
    """Lazily start cleanup when at least one registered session exists."""
    with _sessions_lock:
        return _start_cleanup_timer_locked()


def stop_swarm_cleanup_timer(timeout: float = 2.0) -> bool:
    """Cancel the timer; bounded-join it and in-flight TTL teardown."""
    with _sessions_lock:
        timer = _retire_cleanup_timer_locked()
        workers = list(_retirement_workers)
    threads = ([timer] if timer is not None else []) + workers
    if not threads:
        return True
    try:
        wait_seconds = max(0.0, float(timeout))
    except (TypeError, ValueError, OverflowError) as exc:
        logger.debug('[Swarm] invalid cleanup stop timeout; using 2.0: %s', exc)
        wait_seconds = 2.0
    deadline = time.monotonic() + wait_seconds
    for thread in threads:
        if thread is not threading.current_thread():
            thread.join(timeout=max(0.0, deadline - time.monotonic()))
    return not any(thread.is_alive() for thread in threads)


def swarm_cleanup_snapshot() -> dict:
    """Return bounded, non-authoritative timer lifecycle diagnostics."""
    with _sessions_lock:
        timer = _cleanup_timer
        snapshot = {
            'activeSessions': len(_active_sessions),
            'sessionCapacity': MAX_SESSIONS,
            'aliases': len(_key_aliases),
            'retiredAliasCapacity': _RETIRED_ALIAS_CAPACITY,
            'timerAlive': bool(timer is not None and timer.is_alive()),
            'timerStarts': _cleanup_timer_starts,
            'timerRetirements': _cleanup_timer_retirements,
        }
    from lib.swarm.execution_gate import process_swarm_execution_gate
    snapshot['execution'] = process_swarm_execution_gate().snapshot()
    return snapshot


# ── Session getters / setters ────────────────────────────

def _get_session(task_id: str) -> MasterOrchestrator | None:
    with _sessions_lock:
        _cleanup_stale_sessions()
        session = _active_sessions.get(_resolve_key(task_id))
        _reconcile_cleanup_timer_locked()
        return session


def _retire_terminal_session_locked(key: str) -> None:
    """Retire terminal memory only; durable results and inbox remain owned."""
    session = _active_sessions.get(key)
    if (session is None or not bool(getattr(session, 'is_terminated', False))
            or getattr(session, 'has_live_work', False) is True):
        return
    _active_sessions.pop(key, None)
    _session_timestamps.pop(key, None)
    # Keep recent task-id aliases pointing at the durable swarm key so a
    retired_aliases = [
        alias for alias, target in _key_aliases.items()
        if target not in _active_sessions
    ]
    for alias in retired_aliases[:-_RETIRED_ALIAS_CAPACITY]:
        _key_aliases.pop(alias, None)
    with _autocontinue_lock:
        _autocontinue_inflight.discard(key)
    logger.info(
        '[Swarm:%s] retired terminal in-memory session at cache target '
        '(durable result preserved)', key)


@contextmanager
def reserve_session(swarm_key: str):
    """Identity reservation for recovery; no registry lock over storage."""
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
    """Register *session* under its stable swarm key."""
    while True:
        with _sessions_lock:
            _cleanup_stale_sessions()
            retiring = _retiring_sessions.get(swarm_key)
            if retiring is None:
                if require_empty and swarm_key in _active_sessions:
                    raise SwarmSessionConflict('swarm key is already active')
                _register_session_locked(
                    swarm_key, session, task_id=task_id, reserved=reserved)
                return
        retiring.wait()


def _register_session_locked(swarm_key: str, session: MasterOrchestrator, *,
                             task_id: str, reserved: bool) -> None:
    """Publish one registration. Caller holds ``_sessions_lock``."""
    if swarm_key in _session_reservations and not reserved:
        raise SwarmSessionConflict('swarm recovery admission already reserved')
    missing = object()
    previous_session = _active_sessions.get(swarm_key, missing)
    previous_timestamp = _session_timestamps.get(swarm_key, missing)
    has_alias = bool(task_id and task_id != swarm_key)
    previous_alias = _key_aliases.get(task_id, missing)
    timestamp = time.time()
    _active_sessions[swarm_key] = session
    _session_timestamps[swarm_key] = timestamp
    if has_alias:
        _key_aliases[task_id] = swarm_key
    try:
        _reconcile_cleanup_timer_locked()
    except BaseException:
        # Publication is not acknowledged until cleanup residency succeeds.
        # Restore only this registration's writes; never delete durable truth
        # or unrelated aliases, including an alias overwritten by this turn.
        if previous_session is missing:
            _active_sessions.pop(swarm_key, None)
        else:
            _active_sessions[swarm_key] = previous_session
        if previous_timestamp is missing:
            _session_timestamps.pop(swarm_key, None)
        else:
            _session_timestamps[swarm_key] = previous_timestamp
        if has_alias:
            if previous_alias is missing:
                _key_aliases.pop(task_id, None)
            else:
                _key_aliases[task_id] = previous_alias
        raise


def _remove_session(task_id: str, *, preserve_durable: bool = False,
                    expected=None, disposition='ordinary_retirement'):
    """Remove the session resolved from *task_id* (task id or swarm key)."""
    retirement = None
    with _sessions_lock:
        key = _resolve_key(task_id)
        if expected is not None and _active_sessions.get(key) is not expected:
            return False
        session = _active_sessions.pop(key, None)
        if not preserve_durable and getattr(session, '_sql_run_identity', None) is not None:
            retirement = _retiring_sessions[key] = threading.Event()
        _session_timestamps.pop(key, None)
        for alias in [a for a, k in _key_aliases.items() if k == key]:
            _key_aliases.pop(alias, None)
        _reconcile_cleanup_timer_locked()
    if preserve_durable:
        return
    # Only the swarm lane is being torn down here. The conversation-keyed
    try:
        agent_inbox.clear(key, modes=['swarm-update'])
        return _record_results_then_delete(key, session, disposition=disposition)
    finally:
        if retirement is not None:
            with _sessions_lock:
                _retiring_sessions.pop(key, None)
            retirement.set()


def add_session_alias(task_id: str, swarm_key: str):
    """Map a later turn's task_id onto an existing conv-scoped session."""
    if not task_id or not swarm_key or task_id == swarm_key:
        return
    with _sessions_lock:
        if swarm_key in _active_sessions:
            _key_aliases[task_id] = swarm_key


def get_active_session(task_id: str) -> MasterOrchestrator | None:
    """Public accessor for routes / orchestrator to inspect a live swarm."""
    return _get_session(task_id)


def sessions_holding_parent(task_id: str) -> list[MasterOrchestrator]:
    """Live sessions whose running or future workers are born under ``task_id``."""
    with _sessions_lock:
        sessions = list({id(session): session for session in _active_sessions.values()}.values())
    # Session locks are taken outside the registry lock, as every other reader does.
    return [session for session in sessions if session.holds_parent(task_id)]


def _agent_status_counts(agents: list[dict]) -> dict[str, int]:
    """Fold the returned roster, never independently sampled pool occupancy."""
    from lib.swarm._rust_bridge import op as _rust_op
    return _rust_op("snapshot")("agent_status_counts", agents=agents)


def get_swarm_status(task_id: str, *, user_id: int) -> dict | None:
    """Return swarm status for a task — THREE states, never a bare "no"."""
    status = resident_swarm_status(task_id, user_id=user_id)
    if status is not None:
        return status
    return persisted_swarm_status(task_id, user_id=user_id)


def resident_swarm_status(task_id: str, *, user_id: int) -> dict | None:
    """Status of the owner's session held in THIS process's memory, else None."""
    from lib.identity import require_user_id

    owner_user_id = require_user_id(user_id, context='swarm status')
    session = _get_session(task_id)
    if session is None or int(session.user_id) != owner_user_id:
        return None
    try:
        from lib.swarm._rust_bridge import op as _rust_op
        return _rust_op("snapshot")(
            "build_resident_swarm_status",
            task_id=task_id,
            swarm_run_id=str(session.task_id or ''),
            status_map=session.get_status(include_tool_timeline=True),
            is_terminated=bool(session.is_terminated),
            is_restart_suspended=bool(session.is_restart_suspended),
            is_draining_handoff=getattr(session, 'is_draining_handoff', False) is True,
            created_at=_session_timestamps.get(_resolve_key(task_id), 0),
        )
    except Exception as e:
        logger.warning('[swarm] Error getting status for %s: %s',
                       task_id, e, exc_info=True)
        return {'active': True, 'known': True, 'task_id': task_id,
                'swarm_run_id': str(session.task_id or ''), 'error': str(e)}


def persisted_swarm_status(task_id: str, *, user_id: int) -> dict | None:
    """Answer a status probe from the durable record when no process holds the session."""
    from lib.identity import require_user_id

    user_id = require_user_id(user_id, context='swarm status')
    key = _resolve_key(task_id)
    from lib.swarm import persistence
    row = persistence.load_session(key)
    if row is None and key != task_id:
        # The probe may carry the ORIGINAL spawning task id whose alias was
        # lost with the process; the durable row is keyed by the swarm key.
        row = persistence.load_session(task_id)
    if row is None:
        return None
    config = row.get('config') or {}
    try:
        persisted_owner_user_id = require_user_id(
            config.get('user_id') if isinstance(config, dict) else None,
            context='persisted swarm status')
    except ValueError:
        return None
    if persisted_owner_user_id != int(user_id):
        return None
    interrupted = False
    if row.get('status') == 'running':
        try:
            from lib.swarm.restart_recovery import restart_source_attempt
            interrupted = restart_source_attempt(row, user_id=persisted_owner_user_id) is not None
        except Exception:
            logger.warning('[Swarm:%s] restart provenance unavailable; retaining unknown status',
                           key, exc_info=True)
            interrupted = False
    from lib.swarm._rust_bridge import op as _rust_op
    return _rust_op("snapshot")(
        "project_persisted_swarm_status",
        row=row,
        task_id=task_id,
        key=key,
        interrupted=interrupted,
    )


def recorded_run_status(task_id: str, *, swarm_run_id: str, agent_ids,
                        user_id: int) -> dict | None:
    """Status of an ended run from its agents' durable run results, else None."""
    owner = require_user_id(user_id, context='swarm run status')
    from lib.swarm import persistence
    from lib.swarm._rust_bridge import op as _rust_op
    records = []
    for agent_id in agent_ids:
        record = persistence.load_run_result(
            owner_id=owner, swarm_run_id=swarm_run_id, agent_id=agent_id)
        if record is not None:
            records.append([str(agent_id), record])
    return _rust_op("snapshot")(
        "project_recorded_run_status",
        records=records,
        task_id=task_id,
        resolved_key=_resolve_key(task_id),
        swarm_run_id=swarm_run_id,
    )


def list_active_swarms(*, user_id: int) -> list[dict]:
    """Bounded summaries of this owner's LIVE (non-terminated) swarm sessions."""
    owner_user_id = require_user_id(user_id, context='swarm activity list')
    with _sessions_lock:
        live = [
            (key, session, _session_timestamps.get(key, 0))
            for key, session in _active_sessions.items()
            if int(session.user_id) == owner_user_id
            and not getattr(session, 'is_terminated', False)
        ]
    out: list[dict] = []
    for key, session, created_at in live:
        try:
            agents = [
                {'id': sid, **info}
                for sid, info in session.get_status().items()
            ]
            # The dock consumes this same poll for run messages. A session key
            # is reusable; only the original task ID identifies its mailbox.
            from lib.swarm.message_receipts import resident_snapshot
            with session._lock:
                specs = list(session.specs)
            messages = resident_snapshot(session, agents, specs)
            out.append({
                'swarm_key':  key,
                'swarm_id':   session.task_id,
                **messages,
                'conv_id':    session.conv_id,
                **_agent_status_counts(agents),
                'agent_count': len(agents),
                'agents':     agents,
                'created_at': created_at,
            })
        except Exception as e:
            logger.warning('[swarm] activity snapshot failed for %s: %s',
                           key, e, exc_info=True)
    return out


def suspend_swarms_for_restart() -> int:
    """Halt unique drivers without tombstoning delivery or Stop authority."""
    with _sessions_lock:
        sessions = list(_active_sessions.values())
    seen = set()
    suspended = 0
    for session in sessions:
        if id(session) in seen or session.is_terminated:
            continue
        seen.add(id(session))
        session.suspend_for_restart()
        suspended += 1
    return suspended


def abort_swarm(task_id: str, *, user_id: int) -> dict:
    """Abort this process's swarm session; ``outcome`` is not_found, aborted or failed."""
    from lib.identity import require_user_id

    from lib.swarm import persistence

    owner_user_id = require_user_id(user_id, context='swarm abort')
    address = (owner_user_id, task_id)
    with _sessions_lock:
        target = next(((key, candidate) for key, candidate in _active_sessions.items()
                       if candidate.task_id == task_id and int(candidate.user_id) == owner_user_id), None)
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
            # Retry an unconfirmed Stop only at the pinned address. A
            # successor at the same key is not a source of either authority
            # or evidence for this operation.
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


_STOPPABLE_AGENT_STATUSES = frozenset({'running', 'retrying'})


def stop_swarm_agent(swarm_id: str, agent_id: str, *, user_id: int) -> dict:
    """Stop one running agent of the owner's live run; siblings keep running."""
    owner_user_id = require_user_id(user_id, context='swarm agent stop')
    with _sessions_lock:
        session = next((candidate for candidate in _active_sessions.values()
                        if candidate.task_id == swarm_id
                        and int(candidate.user_id) == owner_user_id), None)
    if session is None:
        return {'outcome': 'not_found', 'status': ''}
    status = str((session.get_status().get(agent_id) or {}).get('status') or '')
    if not status:
        return {'outcome': 'not_found', 'status': ''}
    if status not in _STOPPABLE_AGENT_STATUSES or not session.kill_agent(agent_id):
        return {'outcome': 'not_running', 'status': status}
    logger.info('[swarm] owner stopped agent %s of run %s', agent_id, swarm_id)
    return {'outcome': 'stopped', 'status': status}
