"""Discover the installed Codex login through its native app-server protocol.

Pure environment/revision hashing, launch argv assembly, startup ceiling & LRU
budget math, protocol policy validation, source-revision stamping, and cache
publication decisions run in pure Rust via ``packages/tofu-oauth``.
"""
from __future__ import annotations

import atexit
from collections import OrderedDict
import errno
import json
import os
from pathlib import Path
import queue
import shutil
import signal
import stat
import subprocess
import threading
import time

from lib.log import get_logger
from lib.oauth._rust_bridge import call as call_rust
from lib.tools.process_environment import inherited_child_environment

_EXCHANGE_SECONDS = 4.0
_STARTUP_CEILING_SECONDS = 30.0
_STARTUP_CEILING_LIMIT_SECONDS = 300.0
_STARTUP_BUDGET_SIGNATURES = 16
_STARTUP_BUDGET_DECAY = 0.75
_STARTUP_EXHAUSTED_SECONDS = 60.0
_MAX_OUTPUT_BYTES = 1024 * 1024
_MAX_LINE_BYTES = 65536
_CONTEXT_TTL_SECONDS = 30.0
_CONTEXT_MAX_AGE_SECONDS = 120.0
_HOME_STORAGE_FULL_ISSUE = 'codex_home_storage_full'
_HOME_UNAVAILABLE_ISSUE = 'codex_home_unavailable'
_TRANSIENT_ISSUES = frozenset({
    'codex_command_timeout', 'codex_command_unavailable',
    _HOME_STORAGE_FULL_ISSUE, _HOME_UNAVAILABLE_ISSUE,
})
_MIN_HOME_FREE_INODES = 1024
_MIN_HOME_FREE_BYTES = 64 * 1024 * 1024
_SESSION_IDLE_SECONDS = 60.0
_SESSION_ROTATE_SECONDS = 90.0

_logger = get_logger(__name__)
_lock = threading.Lock()
_cached: tuple[tuple, float, dict] | None = None
_verified: tuple[tuple, float, dict, tuple] | None = None
_metadata_probe: threading.Thread | None = None
_session = None
_session_reaper: threading.Thread | None = None
_session_wake = threading.Event()
_startup_budgets: OrderedDict[str, float] = OrderedDict()
_startup_budget_lock = threading.Lock()
_startup_ceiling_rejected = ''
_startup_exhausted: OrderedDict[str, tuple[float, float]] = OrderedDict()
_cancel_lock = threading.Lock()
_cancel_requests = 0


def _native_shell(environment: dict) -> str | None:
    if os.name == 'nt':
        return None
    import pwd
    try:
        account_shell = pwd.getpwuid(os.getuid()).pw_shell
    except (KeyError, OSError):
        account_shell = ''
    for shell in (account_shell, environment.get('SHELL', '')):
        if shell and Path(shell).name in ('bash', 'zsh', 'fish', 'sh', 'dash') and Path(shell).is_file():
            return shell
    return None


def _child_env_and_rev(environment: dict, home: Path) -> tuple[dict, str]:
    res = call_rust('codex_native_child_env_and_revision', {
        'environment': {str(k): str(v) for k, v in environment.items()},
        'home': str(home), 'shell': _native_shell(environment),
    })
    return res['env'], res['revision']


def _child_environment(environment: dict, home: Path) -> dict:
    return _child_env_and_rev(environment, home)[0]


def _environment_revision(environment: dict, home: Path) -> str:
    return _child_env_and_rev(environment, home)[1]


def _startup_ceiling() -> float:
    global _startup_ceiling_rejected
    res = call_rust('codex_native_validate_ceiling', {
        'raw': os.environ.get('TOFU_CODEX_NATIVE_STARTUP_MAX_SECONDS', ''),
        'exchange_seconds': _EXCHANGE_SECONDS,
        'default_ceiling': _STARTUP_CEILING_SECONDS,
        'ceiling_limit': _STARTUP_CEILING_LIMIT_SECONDS,
    })
    if not res['valid'] and res['raw'] != _startup_ceiling_rejected:
        _startup_ceiling_rejected = res['raw']
        _logger.warning(
            'TOFU_CODEX_NATIVE_STARTUP_MAX_SECONDS ignored: expected seconds '
            'from %g to %g; using %g', _EXCHANGE_SECONDS,
            _STARTUP_CEILING_LIMIT_SECONDS, res['default'])
    return float(res['value'])


def _startup_seconds(provenance: str) -> float:
    ceiling = _startup_ceiling()
    with _startup_budget_lock:
        learned = _startup_budgets.get(provenance, _EXCHANGE_SECONDS)
    return min(ceiling, max(_EXCHANGE_SECONDS, learned))


def _native_flight_seconds(provenance: str) -> float:
    return _startup_seconds(provenance) + _EXCHANGE_SECONDS


def _learn_startup_seconds(provenance: str, observed: float, *, reason: str) -> None:
    ceiling = _startup_ceiling()
    with _startup_budget_lock:
        res = call_rust('codex_native_learn_budget', {
            'entries': list(_startup_budgets.items()), 'provenance': provenance,
            'observed': float(observed), 'exchange_seconds': _EXCHANGE_SECONDS,
            'ceiling': ceiling, 'decay': _STARTUP_BUDGET_DECAY,
            'max_entries': _STARTUP_BUDGET_SIGNATURES,
        })
        _startup_budgets.clear()
        for k, v in res['entries']:
            _startup_budgets[k] = float(v)
    if res['changed']:
        _logger.info(
            'Codex native startup budget learned reason=%s observed_ms=%d '
            'budget_ms=%d previous_ms=%d ceiling_ms=%d', reason,
            res['observed_ms'], res['budget_ms'], res['previous_ms'], res['ceiling_ms'])


def _startup_exhausted_until(provenance: str) -> float:
    ceiling = _startup_ceiling()
    with _startup_budget_lock:
        record = _startup_exhausted.get(provenance)
        if record is not None and (time.monotonic() >= record[0] or record[1] != ceiling):
            del _startup_exhausted[provenance]
            record = None
    return 0.0 if record is None else record[0]


def _refuse_cold_starts(provenance: str, ceiling: float) -> None:
    with _startup_budget_lock:
        _startup_exhausted[provenance] = (time.monotonic() + _STARTUP_EXHAUSTED_SECONDS, ceiling)
        _startup_exhausted.move_to_end(provenance)
        while len(_startup_exhausted) > _STARTUP_BUDGET_SIGNATURES:
            _startup_exhausted.popitem(last=False)
    _logger.warning(
        'Codex native startup exhausted its ceiling ceiling_ms=%d; cold starts '
        'refused for %d s (TOFU_CODEX_NATIVE_STARTUP_MAX_SECONDS raises the ceiling)',
        round(ceiling * 1000), _STARTUP_EXHAUSTED_SECONDS)


class _CommandFailure(Exception):
    """Non-secret protocol failure; subprocess/parser text never escapes."""


class _CommandCancelled(_CommandFailure):
    def __init__(self):
        super().__init__('codex_command_unavailable')


class _StartupCeilingTimeout(_CommandFailure):
    def __init__(self):
        super().__init__('codex_command_timeout')


def _explicit_home_issue(environment: dict, home: Path) -> str:
    codex_home = environment.get('CODEX_HOME')
    if not codex_home or os.name == 'nt':
        return ''
    try:
        root = Path(codex_home)
        info = (root if root.is_absolute() else home / root).stat()
    except (FileNotFoundError, NotADirectoryError):
        return _HOME_UNAVAILABLE_ISSUE
    except OSError as error:
        return _HOME_STORAGE_FULL_ISSUE if error.errno == errno.ENOSPC else 'codex_command_unavailable'
    except (ValueError, TypeError):
        return 'codex_command_unavailable'
    return '' if stat.S_ISDIR(info.st_mode) else _HOME_UNAVAILABLE_ISSUE


def explicit_home_is_unavailable(*, environment=None, home: Path | None = None) -> bool:
    environment = os.environ if environment is None else environment
    home = home or Path(environment.get('HOME') or Path.home())
    return _explicit_home_issue(environment, home) == _HOME_UNAVAILABLE_ISSUE


def _command_failure_issue(error: Exception) -> str:
    if isinstance(error, _CommandFailure):
        return str(error)
    return (_HOME_STORAGE_FULL_ISSUE if isinstance(error, OSError)
            and error.errno == errno.ENOSPC else 'codex_command_unavailable')


def _recheck_home_failure(issue: str, home_issue: str) -> str:
    return call_rust('codex_native_recheck_home_failure', {'issue': issue, 'home_issue': home_issue})


def _home_storage_full(environment: dict, home: Path) -> bool:
    statvfs = getattr(os, 'statvfs', None)
    if statvfs is None:
        return False
    codex_home = environment.get('CODEX_HOME')
    candidates = [home, Path(codex_home) if codex_home else home / '.codex']
    for candidate in candidates:
        try:
            info = statvfs(candidate if candidate.is_dir() else candidate.parent)
        except (OSError, ValueError):
            continue
        if getattr(info, 'f_files', 0) and info.f_favail < _MIN_HOME_FREE_INODES:
            return True
        if getattr(info, 'f_blocks', 0):
            try:
                if info.f_bavail * info.f_frsize < _MIN_HOME_FREE_BYTES:
                    return True
            except (AttributeError, OverflowError):
                continue
    return False


def _launch(environment: dict, home: Path) -> list[str] | None:
    shell = _native_shell(environment)
    exe = None if (os.name == 'nt' or shell) else shutil.which('codex', path=environment.get('PATH', os.defpath))
    return call_rust('codex_native_launch_command', {
        'shell': shell, 'codex_home': environment.get('CODEX_HOME') or None,
        'codex_executable': exe, 'is_windows': os.name == 'nt',
    })


def _stop(process: subprocess.Popen, reader: threading.Thread | None) -> None:
    def terminate_group(sig):
        try:
            if os.name != 'nt':
                os.killpg(process.pid, sig)
            elif process.poll() is None:
                process.kill() if sig == signal.SIGKILL else process.terminate()
        except ProcessLookupError:
            pass
    terminate_group(signal.SIGTERM)
    try:
        process.wait(timeout=0.5)
    except subprocess.TimeoutExpired:
        terminate_group(signal.SIGKILL)
        process.wait()
    if reader is not None:
        reader.join(timeout=0.2)
    if reader is not None and reader.is_alive():
        terminate_group(signal.SIGKILL)
        reader.join(timeout=1)
    for stream in (process.stdin, process.stdout):
        if stream is not None:
            try:
                stream.close()
            except BrokenPipeError as error:
                _logger.debug('Codex native pipe closed during cleanup: %s', error)
    if reader is not None and reader.is_alive():
        raise _CommandFailure('codex_command_cleanup_failed')


def _protocol(environment: dict, home: Path, *, provenance: str,
              renew_root: Path | None = None, cap_deadline: float | None = None):
    started = time.monotonic()
    learned_startup = _startup_seconds(provenance)
    budget = learned_startup if cap_deadline is None else max(0, min(learned_startup, cap_deadline - started))
    deadline = started + budget
    if (home_issue := _explicit_home_issue(environment, home)):
        raise _CommandFailure(home_issue)
    command = _launch(environment, home)
    if command is None:
        raise _CommandFailure('codex_command_missing')
    if _home_storage_full(environment, home):
        raise _CommandFailure(_HOME_STORAGE_FULL_ISSUE)
    if _cancel_requests:
        _logger.debug('Codex native metadata phase=cancelled_before_spawn')
        raise _CommandCancelled()
    if _startup_exhausted_until(provenance):
        _logger.debug('Codex native metadata phase=cold_start_refused')
        raise _StartupCeilingTimeout()
    inbox: queue.Queue = queue.Queue(maxsize=16)
    failed = threading.Event()
    _logger.debug('Codex native metadata phase=spawn')
    process = subprocess.Popen(command, cwd=home, env=_child_environment(environment, home),
                               stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL, start_new_session=os.name != 'nt')

    def receive():
        total = 0
        try:
            while (line := process.stdout.readline(_MAX_LINE_BYTES + 1)):
                total += len(line)
                if len(line) > _MAX_LINE_BYTES or total > _MAX_OUTPUT_BYTES:
                    failed.set()
                    return
                try:
                    message = json.loads(line)
                except (ValueError, UnicodeError, RecursionError):
                    continue
                if isinstance(message, dict):
                    try:
                        inbox.put_nowait(message)
                    except queue.Full:
                        failed.set()
                        return
        except (OSError, ValueError):
            failed.set()

    try:
        reader = threading.Thread(target=receive, name='codex-login-protocol', daemon=True)
        reader.start()
    except BaseException:
        _stop(process, None)
        raise
    wire_seq, wire_ids = 0, {}

    def send(message):
        nonlocal wire_seq
        if 'id' in message:
            wire_seq += 1
            wire_ids[message['id']] = wire_seq
            message = {**message, 'id': wire_seq}
        process.stdin.write(json.dumps(message).encode() + b'\n')
        process.stdin.flush()

    def result(request_id):
        phase = {1: 'initialize', 2: 'config', 3: 'requirements', 4: 'renewal'}[request_id]
        while time.monotonic() < deadline:
            if _cancel_requests:
                _logger.info('Codex native credential probe cancelled phase=%s elapsed_ms=%d',
                             phase, round((time.monotonic() - started) * 1000))
                raise _CommandCancelled()
            if failed.is_set():
                raise _CommandFailure('codex_command_invalid_response')
            try:
                message = inbox.get(timeout=min(0.1, max(0.001, deadline - time.monotonic())))
            except queue.Empty:
                if process.poll() is not None:
                    if process.returncode == 127:
                        raise _CommandFailure('codex_command_missing')
                    raise _CommandFailure(_HOME_STORAGE_FULL_ISSUE if _home_storage_full(environment, home)
                                          else 'codex_command_unavailable')
                continue
            if message.get('id') != wire_ids[request_id]:
                continue
            if 'error' in message or not isinstance(message.get('result'), dict):
                raise _CommandFailure('codex_command_unavailable')
            return message['result']
        _logger.warning('Codex native credential probe failed phase=%s issue=codex_command_timeout '
                        'elapsed_ms=%d budget_ms=%d', phase,
                        round((time.monotonic() - started) * 1000), round(budget * 1000))
        raise _CommandFailure('codex_command_timeout')

    try:
        send({'id': 1, 'method': 'initialize', 'params': {'clientInfo': {'name': 'tofu_codex_login', 'version': '1.0.0'}}})
        _logger.debug('Codex native metadata phase=initialize_sent')
        try:
            hello = result(1)
        except _CommandFailure as error:
            if str(error) == 'codex_command_timeout' and budget >= learned_startup:
                _learn_startup_seconds(provenance, budget, reason='initialize_timeout')
                ceiling = _startup_ceiling()
                if learned_startup >= ceiling:
                    _refuse_cold_starts(provenance, ceiling)
                    raise _StartupCeilingTimeout() from None
            raise
        initialized = time.monotonic()
        _logger.debug('Codex native metadata phase=initialize_received elapsed_ms=%d', round((initialized - started) * 1000))
        _learn_startup_seconds(provenance, initialized - started, reason='initialize_observed')
        started = initialized
        budget = _EXCHANGE_SECONDS if cap_deadline is None else max(0, min(_EXCHANGE_SECONDS, cap_deadline - initialized))
        deadline = initialized + budget
        checked_hello = call_rust('codex_native_validate_hello', {'hello': hello}, sanitize=True)
        if not checked_hello['ok']:
            raise _CommandFailure(checked_hello['issue'])
        root = checked_hello['codex_home']
        send({'method': 'initialized'})
        while True:
            policy_revision = _source_revision(environment, home, {'codex_home': root})
            send({'id': 2, 'method': 'config/read', 'params': {'includeLayers': False}})
            cfg_resp = result(2)
            send({'id': 3, 'method': 'configRequirements/read', 'params': {}})
            req_resp = result(3)
            policy = call_rust('codex_native_extract_policy', {'config_resp': cfg_resp, 'req_resp': req_resp}, sanitize=True)
            if not policy['ok']:
                raise _CommandFailure(policy['issue'])
            if _source_revision(environment, home, {'codex_home': root}) != policy_revision:
                raise _CommandFailure('codex_source_changed')
            if renew_root is not None:
                if Path(root) != renew_root:
                    raise _CommandFailure('codex_source_changed')
                send({'id': 4, 'method': 'account/read', 'params': {'refreshToken': True}})
                acct = call_rust('codex_native_validate_account', {'account_resp': result(4)}, sanitize=True)
                if not acct['ok']:
                    raise _CommandFailure(acct['issue'])
            budget = yield {'codex_home': root, 'settings': policy['settings'], 'shared_login_issue': ''}
            started = time.monotonic()
            deadline = started + budget
    except BrokenPipeError as error:
        if _home_storage_full(environment, home):
            raise _CommandFailure(_HOME_STORAGE_FULL_ISSUE) from error
        raise
    finally:
        _stop(process, reader)


def _close_session() -> None:
    global _session
    owned, _session = _session, None
    _session_wake.set()
    if owned is not None:
        owned['protocol'].close()


def _publish_home_checked_context(context: dict, *, environment: dict, home: Path,
                                  deadline: float, lock_held: bool = False) -> dict:
    global _cached, _verified
    fresh_issue = _explicit_home_issue(environment, home)
    if fresh_issue not in {_HOME_UNAVAILABLE_ISSUE, 'codex_command_unavailable'}:
        return context
    context = {'shared_login_issue': _recheck_home_failure(context.get('shared_login_issue') or '', fresh_issue)}
    signature = (_environment_revision(environment, home),)
    acquired = lock_held or _lock.acquire(timeout=max(0, deadline - time.monotonic()))
    if acquired:
        try:
            if _verified is not None and _verified[0] == signature:
                _verified = None
            if _cached is not None and _cached[0] == signature:
                _cached = (signature, 0.0, context)
            if _session is not None and _session['environment'] == signature[0]:
                _close_session()
        finally:
            if not lock_held:
                _lock.release()
    return context


def _reap_idle_session(owner: threading.Thread, wake: threading.Event) -> None:
    global _session_reaper
    try:
        while True:
            with _lock:
                if _session_reaper is not owner:
                    return
                if _session is None:
                    _session_reaper = None
                    return
                remaining = min(_session['used'] + _SESSION_IDLE_SECONDS,
                                _session['born'] + _CONTEXT_MAX_AGE_SECONDS) - time.monotonic()
                if remaining <= 0:
                    _close_session()
                    _session_reaper = None
                    return
                wake.clear()
            wake.wait(remaining)
    except BaseException:
        with _lock:
            if _session_reaper is owner:
                _close_session()
                _session_reaper = None
        raise


def _exchange(environment: dict, home: Path, *, renew_root: Path | None = None,
              timeout_seconds: float | None = None) -> dict:
    global _session, _session_reaper
    cap_deadline = None if timeout_seconds is None else time.monotonic() + max(0, timeout_seconds)
    provenance = _environment_revision(environment, home)
    if renew_root is not None:
        protocol = _protocol(environment, home, provenance=provenance, renew_root=renew_root, cap_deadline=cap_deadline)
        try:
            return next(protocol)
        finally:
            protocol.close()
    owned = _session
    try:
        if (home_issue := _explicit_home_issue(environment, home)):
            raise _CommandFailure(home_issue)
        if owned is not None and (owned['environment'] != provenance
                or time.monotonic() >= owned['born'] + _SESSION_ROTATE_SECONDS
                or _source_revision(environment, home, owned['context']) != owned['revision']):
            _close_session()
            owned = None
        if owned is not None:
            _logger.debug('Codex native metadata phase=session_reuse')
            budget = _EXCHANGE_SECONDS if cap_deadline is None else min(_EXCHANGE_SECONDS, cap_deadline - time.monotonic())
            context = owned['protocol'].send(max(0, budget))
        else:
            born = time.monotonic()
            protocol = _protocol(environment, home, provenance=provenance, cap_deadline=cap_deadline)
            try:
                context = next(protocol)
                revision = _source_revision(environment, home, context)
            except BaseException:
                protocol.close()
                raise
            owned = {'protocol': protocol, 'environment': provenance, 'born': born,
                     'context': dict(context), 'revision': revision, 'used': time.monotonic()}
            _session = owned
        owned['used'] = time.monotonic()
        _session_wake.set()
        if context['settings'].get('cli_auth_credentials_store') not in (None, 'file'):
            _close_session()
        elif _session_reaper is None:
            wake = _session_wake
            reaper = threading.Thread(target=lambda: _reap_idle_session(reaper, wake),
                                      name='codex-metadata-reaper', daemon=True)
            _session_reaper = reaper
            try:
                reaper.start()
            except BaseException:
                _session_reaper = None
                raise
        return context
    except BaseException:
        _close_session()
        raise


def _source_revision(environment: dict, home: Path, context: dict) -> tuple:
    res = call_rust('codex_native_source_revision', {
        'environment': {str(k): str(v) for k, v in environment.items()},
        'home': str(home), 'codex_home': str(context['codex_home']),
        'shell': _native_shell(environment),
        'executable': shutil.which('codex', path=environment.get('PATH', os.defpath)),
    })
    if not res['ok']:
        raise OSError(res.get('errno') or errno.EIO, res.get('error') or 'source revision failed')
    return tuple(tuple(item) if isinstance(item, list) else item for item in res['stamps'])


def command_context(*, environment=None, home: Path | None = None,
                    retry_failed: bool = False, flight_started: float | None = None) -> dict:
    global _cached, _verified, _metadata_probe
    deadline = time.monotonic() + _EXCHANGE_SECONDS
    environment = inherited_child_environment() if environment is None else dict(environment)
    home = home or Path(environment.get('HOME') or Path.home())
    signature = (_environment_revision(environment, home),)
    home_issue = _explicit_home_issue(environment, home)
    home_unverifiable = home_issue in {_HOME_UNAVAILABLE_ISSUE, 'codex_command_unavailable'}
    observed = _cached

    def verified_context():
        verified = _verified
        if home_unverifiable or not verified or verified[0] != signature or time.monotonic() >= verified[1]:
            return None
        try:
            matches = _source_revision(environment, home, verified[2]) == verified[3]
        except (OSError, ValueError):
            matches = False
        if not matches or _explicit_home_issue(environment, home) in {_HOME_UNAVAILABLE_ISSUE, 'codex_command_unavailable'}:
            return None
        return dict(verified[2])

    def select(ctx):
        if ctx.get('shared_login_issue') in _TRANSIENT_ISSUES and ctx.get('shared_login_issue') != _HOME_UNAVAILABLE_ISSUE:
            return verified_context() or dict(ctx)
        return dict(ctx)

    def usable(cached, *, bypass_failure):
        if not cached or cached[0] != signature or time.monotonic() >= cached[1]:
            return False
        if home_unverifiable or cached[2].get('shared_login_issue') == _HOME_UNAVAILABLE_ISSUE:
            return False
        if not cached[2].get('shared_login_issue') and verified_context() is None:
            return False
        return not (bypass_failure and cached[2].get('shared_login_issue') in _TRANSIENT_ISSUES)

    def run_probe(probe_deadline):
        global _cached, _verified
        now, startup_exhausted, revision = time.monotonic(), False, ()
        try:
            context = _exchange(environment, home, timeout_seconds=max(0, probe_deadline - now))
        except _CommandCancelled as error:
            return {'shared_login_issue': _command_failure_issue(error)}
        except (_CommandFailure, OSError, ValueError, TypeError, RuntimeError) as error:
            startup_exhausted = isinstance(error, _StartupCeilingTimeout)
            context = {'shared_login_issue': _command_failure_issue(error)}
        if not context.get('shared_login_issue') and _verified and _verified[0] == signature and context['codex_home'] != _verified[2]['codex_home']:
            context = {'shared_login_issue': 'codex_source_changed'}
        if not context.get('shared_login_issue'):
            try:
                revision = _source_revision(environment, home, context)
            except (OSError, ValueError) as error:
                _verified = None
                context = {'shared_login_issue': _command_failure_issue(error)}
        now_pub = time.monotonic()
        dec = call_rust('codex_native_decide_publication', {
            'context': context, 'fresh_home_issue': _explicit_home_issue(environment, home),
            'entry_home_unverifiable': home_unverifiable, 'startup_exhausted': startup_exhausted,
            'exhausted_until': _startup_exhausted_until(signature[0]) if startup_exhausted else 0.0,
            'session_born': _session['born'] if _session is not None else None,
            'now': now_pub, 'context_ttl': _CONTEXT_TTL_SECONDS, 'context_max_age': _CONTEXT_MAX_AGE_SECONDS,
        }, sanitize=True)
        context = dec['context']
        if dec['set_verified_limit'] is not None:
            _verified = (signature, float(dec['set_verified_limit']), dict(context), revision)
        elif dec['clear_verified']:
            _verified = None
        if dec['close_session']:
            _close_session()
        _cached = (signature, time.monotonic() + float(dec['lifetime']), context)
        selected = select(context)
        if context.get('shared_login_issue') and not selected.get('shared_login_issue'):
            _logger.warning('Codex native credential probe using bounded verified metadata issue=%s', context['shared_login_issue'])
        return _publish_home_checked_context(selected, environment=environment, home=home, deadline=probe_deadline, lock_held=True)

    if usable(observed, bypass_failure=retry_failed):
        return _publish_home_checked_context(select(observed[2]), environment=environment, home=home, deadline=deadline)
    verified = verified_context()
    if verified is not None and not retry_failed:
        if _lock.acquire(blocking=False):
            cached = _cached
            if usable(cached, bypass_failure=False):
                _lock.release()
                return _publish_home_checked_context(select(cached[2]), environment=environment, home=home, deadline=deadline)
            def revalidate():
                try:
                    run_probe(time.monotonic() + _native_flight_seconds(signature[0]))
                finally:
                    _lock.release()
            try:
                worker = threading.Thread(target=revalidate, name='codex-metadata-revalidation', daemon=True)
                _metadata_probe = worker
                worker.start()
            except (OSError, RuntimeError) as error:
                _metadata_probe = None
                issue = _HOME_STORAGE_FULL_ISSUE if getattr(error, 'errno', None) == errno.ENOSPC else 'codex_command_unavailable'
                _cached = (signature, time.monotonic() + 5.0, {'shared_login_issue': issue})
                _lock.release()
            except BaseException:
                _metadata_probe = None
                _lock.release()
                raise
        return _publish_home_checked_context(verified, environment=environment, home=home, deadline=deadline)
    if not home_issue:
        deadline = (time.monotonic() if flight_started is None else flight_started) + _native_flight_seconds(signature[0])
    if not _lock.acquire(timeout=max(0, deadline - time.monotonic())):
        if home_issue:
            return _publish_home_checked_context({'shared_login_issue': home_issue}, environment=environment, home=home, deadline=deadline)
        _logger.warning('Codex native credential probe failed phase=lock issue=codex_command_timeout')
        return _publish_home_checked_context(select({'shared_login_issue': 'codex_command_timeout'}), environment=environment, home=home, deadline=deadline)
    try:
        cached = _cached
        if usable(cached, bypass_failure=retry_failed and cached is observed):
            return _publish_home_checked_context(select(cached[2]), environment=environment, home=home, deadline=deadline, lock_held=True)
        return run_probe(deadline)
    finally:
        _lock.release()


def renew_command_login(root: Path, *, expected_account_id: str, settings: dict,
                        environment=None, home: Path | None = None,
                        flight_started: float | None = None) -> dict:
    environment = inherited_child_environment() if environment is None else dict(environment)
    home = home or Path(environment.get('HOME') or Path.home())
    deadline = (time.monotonic() if flight_started is None else flight_started) + _native_flight_seconds(_environment_revision(environment, home))
    if not _lock.acquire(timeout=max(0, deadline - time.monotonic())):
        return _publish_home_checked_context({'shared_login_issue': 'codex_command_timeout'}, environment=environment, home=home, deadline=deadline)
    try:
        home_issue = _explicit_home_issue(environment, home)
        if home_issue in {_HOME_UNAVAILABLE_ISSUE, 'codex_command_unavailable'}:
            return _publish_home_checked_context({'shared_login_issue': home_issue}, environment=environment, home=home, deadline=deadline, lock_held=True)
        from lib.oauth.codex_local_login import _read_file_login
        current = _read_file_login(expected_account_id=expected_account_id, environment={'CODEX_HOME': str(root)},
                                   command_settings=settings, command_verified=True)
        ctx = ({'codex_home': str(root), 'settings': settings, 'shared_login_issue': ''}
               if current.get('access_token') else {'shared_login_issue': current.get('shared_login_issue', 'codex_credentials_unreadable')})
        ctx = _publish_home_checked_context(ctx, environment=environment, home=home, deadline=deadline, lock_held=True)
        if ctx.get('shared_login_issue') != 'codex_access_expired':
            return ctx
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return _publish_home_checked_context({'shared_login_issue': 'codex_command_timeout'}, environment=environment, home=home, deadline=deadline, lock_held=True)
        try:
            context = _exchange(environment, home, renew_root=root, timeout_seconds=remaining)
        except (_CommandFailure, OSError, ValueError, TypeError, RuntimeError) as error:
            context = {'shared_login_issue': _command_failure_issue(error)}
        issue = _recheck_home_failure(context.get('shared_login_issue') or '', _explicit_home_issue(environment, home))
        return _publish_home_checked_context({'shared_login_issue': issue} if issue else context, environment=environment, home=home, deadline=deadline, lock_held=True)
    finally:
        _lock.release()


def clear_command_context() -> None:
    global _cached, _verified, _metadata_probe, _session_reaper, _session_wake, _cancel_requests
    with _cancel_lock:
        _cancel_requests += 1
    try:
        with _lock:
            _close_session()
            reaper, _session_reaper = _session_reaper, None
            _session_wake = threading.Event()
            _cached = _verified = None
            worker, _metadata_probe = _metadata_probe, None
            with _startup_budget_lock:
                _startup_exhausted.clear()
        if worker is not None:
            worker.join()
        if reaper is not None:
            reaper.join()
    finally:
        with _cancel_lock:
            _cancel_requests -= 1


atexit.register(clear_command_context)
