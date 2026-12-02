"""Own restart preparation, Supervisor handoff and in-place process replacement."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
import json
import logging
import os
import sys
import threading
import time

from lib.log import audit_log, get_logger
from lib.runtime import _rust_bridge
from lib.runtime._rust_bridge import call as _rust_call
from lib.runtime.runtime_paths import data_root

logger = get_logger(__name__)

ShutdownRequester = Callable[[str], None]
ExecFunction = Callable[[str, list[str]], object]

MANAGER_DELEGATION_BRIDGE = 'manager delegation'
INPLACE_REEXEC_BRIDGE = 'in-place re-exec'


@dataclass(frozen=True)
class ServerReexecOutcome:
    """What ``perform_server_reexec`` did: handed over, or each refusal with its exact reason."""

    handed_over: bool
    refusals: tuple[tuple[str, str], ...] = ()
    manager_wait_seconds: float | None = None

    @property
    def detail(self) -> str:
        return _rust_call('server.reexec.outcome_detail', {
            'handed_over': self.handed_over,
            'refusals': [list(pair) for pair in self.refusals],
        })


@dataclass(frozen=True)
class _PendingServerReexec:
    reason: str
    preparation_finished: threading.Event
    storage_boundary_released: threading.Event


_STATE_LOCK = threading.RLock()
_shutdown_requester: ShutdownRequester | None = None
_pending_request: _PendingServerReexec | None = None


def prepare_server_reexec_frontend() -> str:
    """Prepare current disk code in an isolated control interpreter."""
    from serverctl_pkg.application_restart import run_application_restart_control
    try:
        run_application_restart_control(_restart_project(), stage='prepare')
    except (OSError, RuntimeError) as exc:
        logger.warning('[Update] application restart preparation failed: %s', exc)
        return str(exc)
    return ''


def _restart_project() -> str:
    return os.path.realpath(
        os.environ.get('TOFU_PROJECT_PATH')
        or os.path.join(os.path.dirname(__file__), '..', '..'))


def _inplace_reexec_unavailable() -> str:
    """Why this process cannot replace its own image, or '' when server.py's bridge is installed."""
    with _STATE_LOCK:
        has_requester = _shutdown_requester is not None
    return _rust_call('server.reexec.inplace_unavailable', {
        'has_requester': has_requester, 'pid': os.getpid(),
    })


def perform_server_reexec(reason: str, *, frontend_prevalidated: bool = False,
                          requested_at: float | None = None) -> ServerReexecOutcome:
    """Request a graceful process replacement through its lifecycle owner."""
    if frontend_prevalidated:
        logger.info('[Update] Frontend preflight already passed in-request; skipping the duplicate build')
    else:
        preflight_error = prepare_server_reexec_frontend()
        if preflight_error:
            logger.error('[Update] Restart preflight refused before shutdown: %s', preflight_error)
            audit_log('self_update_restart_preflight_failed', pid=os.getpid(),
                      reason=reason, detail=preflight_error[:500])
            return ServerReexecOutcome(False, (('restart preflight', preflight_error),))

    project = _restart_project()
    refusals: list[tuple[str, str]] = []
    try:
        from serverctl_pkg.application_restart import run_application_restart_control
        supervisor_started = time.monotonic()
        restart_kwargs: dict[str, object] = {'stage': 'delegate', 'reason': reason}
        if requested_at is not None:
            restart_kwargs['requested_at'] = requested_at
        result = run_application_restart_control(project, **restart_kwargs)
        logger.info('[Update] Supervisor accepted deferred worker restart in %.1fs',
                    time.monotonic() - supervisor_started)
    except Exception as exc:
        logger.warning('[Update] Manager delegation unavailable (%s); falling back to in-place re-exec', exc)
        with _STATE_LOCK:
            has_requester = _shutdown_requester is not None
        plan = _rust_call('server.reexec.plan_fallback', {
            'pid': os.getpid(), 'manager_error': str(exc),
            'manager_error_type': type(exc).__name__, 'has_requester': has_requester,
        })
        audit_log('self_update_manager_delegation_unavailable', pid=os.getpid(),
                  reason=reason, detail=plan['manager_audit_detail'])
        refusals = [(p[0], p[1]) for p in plan['refusals']]
        if not plan['attempt_inplace']:
            logger.error('[Update] In-place re-exec %s', plan['inplace_unavailable'])
            audit_log('self_update_inplace_reexec_skipped', pid=os.getpid(),
                      reason=reason, detail=plan['inplace_unavailable'])
        else:
            try:
                run_application_restart_control(project, stage='prepare-storage-engine')
            except (OSError, RuntimeError) as engine_exc:
                engine_error = str(engine_exc)
                logger.error('[Update] In-place re-exec refused: storage engine preparation failed: %s', engine_error)
                audit_log('self_update_restart_preflight_failed', pid=os.getpid(),
                          reason=reason, detail=engine_error[:500])
                refusals.append((INPLACE_REEXEC_BRIDGE, f'storage engine preparation failed: {engine_error}'))
            else:
                if not begin_server_reexec(reason):
                    refusals.append((
                        INPLACE_REEXEC_BRIDGE,
                        'the serving loop refused the shutdown request ("Server re-exec" in the log names why)',
                    ))
    else:
        audit_log(
            'self_update_managed_restart_requested', pid=os.getpid(), reason=reason,
            manager_pid=(result.get('supervisorRefresh') or {}).get('managerPid'),
        )
        logger.warning('[Update] Current Supervisor accepted a fresh worker generation (%s)', reason)
        return ServerReexecOutcome(True, manager_wait_seconds=float(result.get('maxWaitS', 0)))

    if refusals[1:]:
        try:
            from lib.lifecycle_approval import rollback_restart_stamp
            if rollback_restart_stamp(pid=os.getpid()):
                logger.warning('[Update] Restart refused by every bridge; acceptance stamp rolled back so a retry can proceed')
        except Exception as rb_exc:
            logger.warning('[Update] Restart stamp rollback failed: %s', rb_exc)
        return ServerReexecOutcome(False, tuple(refusals))

    logger.info('[Update] Graceful server re-exec requested (%s); draining lifecycle', reason)
    try:
        from lib import write_freshness as _wf
        _wf.save_snapshot()
    except Exception as wf_exc:
        logger.warning('[Update] write-freshness snapshot save failed: %s', wf_exc)
    try:
        with open(os.path.join(data_root(), '.reexec_in_progress'), 'w') as fh:
            json.dump({'pid': os.getpid(), 'ts': time.time()}, fh)
    except Exception as mk_exc:
        logger.warning('[Update] re-exec marker write failed (guard may race): %s', mk_exc)
    finish_server_reexec_preparation()
    return ServerReexecOutcome(True, tuple(refusals))


def await_managed_restart_failure(outcome: ServerReexecOutcome, requested_at: float | None) -> str:
    """Keep the restart fence until the accepted manager request settles."""
    if not outcome.handed_over:
        return outcome.detail
    if outcome.manager_wait_seconds is None or requested_at is None:
        return ''
    from server_manager import read_restart_outcome
    from serverctl_pkg.restart_budget import LIFECYCLE_REQUEST_SECONDS

    deadline = time.monotonic() + outcome.manager_wait_seconds + LIFECYCLE_REQUEST_SECONDS
    while True:
        status = read_restart_outcome(_restart_project())
        step = _rust_call('server.reexec.classify_managed_status', {
            'status': status, 'requested_at': float(requested_at),
            'remaining': deadline - time.monotonic(),
        }, sanitize=True)
        if step['action'] == 'spawned':
            return ''
        if step['action'] == 'failed':
            detail = step['detail']
            break
        time.sleep(step['sleep_s'])
    try:
        from lib.lifecycle_approval import rollback_restart_stamp
        rollback_restart_stamp(pid=os.getpid())
    except Exception:
        logger.exception('[Update] Restart stamp rollback failed')
    return detail


def install_server_reexec_shutdown_requester(requester: ShutdownRequester) -> None:
    """Install the serving-loop shutdown bridge before requests are accepted."""
    if not callable(requester):
        raise TypeError('server re-exec shutdown requester must be callable')
    global _shutdown_requester
    with _STATE_LOCK:
        _shutdown_requester = requester


def begin_server_reexec(reason: str) -> bool:
    """Fence the serving loop and arm its hard shutdown deadline."""
    normalized_reason = _rust_call('server.reexec.normalize_reason', {'reason': reason}, sanitize=True)
    global _pending_request
    with _STATE_LOCK:
        if _pending_request is not None:
            return True
        requester = _shutdown_requester
        if requester is None:
            logging.getLogger(__name__).critical('Server re-exec refused: graceful shutdown bridge is absent')
            return False
        request = _PendingServerReexec(
            reason=normalized_reason,
            preparation_finished=threading.Event(),
            storage_boundary_released=threading.Event(),
        )
        _pending_request = request
    try:
        requester(normalized_reason)
    except Exception:
        with _STATE_LOCK:
            if _pending_request is request:
                _pending_request = None
        logging.getLogger(__name__).exception('Server re-exec shutdown bridge failed')
        return False
    return True


def finish_server_reexec_preparation() -> bool:
    """Publish that best-effort restart metadata is safe to leave behind."""
    with _STATE_LOCK:
        request = _pending_request
    if request is None:
        return False
    request.preparation_finished.set()
    return True


def confirm_server_reexec_storage_boundary_released() -> bool:
    """Certify that no application-owned Storage Sidecar crosses ``execv``."""
    with _STATE_LOCK:
        request = _pending_request
    if request is None:
        return False
    request.storage_boundary_released.set()
    return True


def pending_server_reexec_reason() -> str:
    """Return the bounded pending reason without changing coordinator state."""
    with _STATE_LOCK:
        request = _pending_request
    return request.reason if request is not None else ''


def _clear_inheritable_file_descriptors(logger: logging.Logger) -> int:
    """Make every non-stdio descriptor close on the upcoming exec."""
    try:
        descriptors = [int(name) for name in os.listdir('/proc/self/fd') if name.isdigit()]
    except OSError as exc:
        logger.debug('[Restart] /proc/self/fd unavailable (%s); scanning bounded FDs', exc)
        maximum = os.sysconf('SC_OPEN_MAX') if hasattr(os, 'sysconf') else 4096
        descriptors = range(3, min(maximum, 65536))
    changed = 0
    for descriptor in descriptors:
        if descriptor < 3:
            continue
        try:
            if os.get_inheritable(descriptor):
                os.set_inheritable(descriptor, False)
                changed += 1
        except OSError:
            continue
    return changed


def execute_pending_server_reexec(
    *, lifecycle_stopped: bool, preparation_timeout: float = 2.0,
    exec_function: ExecFunction | None = None, logger: logging.Logger | None = None,
) -> bool:
    """Replace the process image only after the production lifespan stopped."""
    global _pending_request
    with _STATE_LOCK:
        request = _pending_request
    if request is None:
        return False
    prep_ok = (
        request.preparation_finished.wait(timeout=max(0.0, float(preparation_timeout)))
        if lifecycle_stopped else False
    )
    from serverctl_pkg.runtime_replica import authoritative_interpreter
    executable = authoritative_interpreter()
    plan = _rust_call('server.reexec.plan_execute', {
        'lifecycle_stopped': bool(lifecycle_stopped),
        'preparation_finished': bool(prep_ok),
        'storage_released': bool(request.storage_boundary_released.is_set()),
        'runtime_port': os.environ.get('_TOFU_RUNTIME_PORT', '') or '',
        'executable': executable,
        'argv': list(sys.argv),
        'reason': request.reason,
    })

    log = logger or logging.getLogger(__name__)
    os.environ.pop('_TOFU_ENV_REEXEC', None)
    if plan['set_reexec_port']:
        os.environ['_TOFU_REEXEC_PORT'] = plan['set_reexec_port']
    changed = _clear_inheritable_file_descriptors(log)
    if changed:
        log.info('[Restart] Marked %d inherited descriptor(s) close-on-exec', changed)
    log.info('%s', plan['log_line'])
    execute = os.execv if exec_function is None else exec_function
    _rust_bridge.reset_daemon()
    try:
        execute(executable, plan['arguments'])
    except OSError as exc:
        log.critical('[Restart] execv failed after graceful shutdown: %s', exc, exc_info=True)
        raise RuntimeError('server re-exec failed after shutdown') from exc

    with _STATE_LOCK:
        if _pending_request is request:
            _pending_request = None
    return True


def _reset_server_reexec_state_for_tests() -> None:
    """Reset process globals for isolated unit tests only."""
    global _pending_request, _shutdown_requester
    with _STATE_LOCK:
        _pending_request = None
        _shutdown_requester = None


__all__ = [
    'ServerReexecOutcome', 'perform_server_reexec', 'prepare_server_reexec_frontend',
    'begin_server_reexec', 'confirm_server_reexec_storage_boundary_released',
    'execute_pending_server_reexec', 'finish_server_reexec_preparation',
    'install_server_reexec_shutdown_requester', 'pending_server_reexec_reason',
]
