#!/usr/bin/env python3
"""Shared lifecycle inspection and environment helpers for Tofu control clients.

Phase 2 cutover retired the Python ``LifecycleManager`` daemon; the sole
lifecycle manager is the Rust ``tofu-manager`` binary
(``packages/tofu-manager``). This module retains only the standard-library
read-only inspection, state-reading, readiness-probe, and environment helpers
still imported by ``serverctl.py``, ``supervisor_protocol.py``,
``lib/lifecycle_approval.py``, ``lib/server/server_reexec.py``,
``lib/storage/supervisor.py``, and ``serverctl_pkg/resident_service.py``.
"""

from __future__ import annotations

import contextlib
import json
import logging
import os
import shlex
import socket
import ssl
import subprocess
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

from runtime_guards import (
    RESOURCE_BUDGET_ENV_KEYS,
    install_process_resource_defaults,
    pid_is_alive,
)
from runtime_path_policy import resolve_runtime_base
from serverctl_pkg.readiness_liveness import (
    ANSWERED,
    READINESS_PROBE_DEADLINE_SECONDS,
    TIMEOUT,
    UNANSWERED,
    probe_outcome,
)
from serverctl_pkg.restart_budget import ARTIFACT_PREPARATION_SECONDS
from tofu_db._loopback import urlopen as loopback_urlopen
from tofu_dotenv import read_dotenv_values


DEFAULT_FRONTEND_PREFLIGHT_TIMEOUT = ARTIFACT_PREPARATION_SECONDS
SERVER_ENV_KEYS = frozenset({
    'PORT', 'BIND_HOST', 'TOFU_TLS', 'TLS_CERTFILE', 'TLS_KEYFILE',
    'TOFU_DEPLOYMENT_MODE',
    'TOFU_DATA_DIR', 'TOFU_DATA_LAYOUT',
    'XDG_DATA_HOME', 'LOCALAPPDATA',
    'TOFU_SERVER_PYTHON_CACHE', 'TOFU_SERVER_PYTHON_CACHE_DIR',
    # Local placement of the worker runtime replica and of task checkouts is
    # decided by the manager before spawn and by the worker's workspace control.
    'TOFU_RUNTIME_REPLICA', 'TOFU_LOCAL_DIR',
    # Agent scheduling is created before request handling starts. Preserve
    # explicit project overrides across manager-owned worker generations.
    'TOFU_AGENT_QUEUE_CAPACITY', 'TOFU_AGENT_STUCK_REPLACEMENTS',
    # The manager mirrors the worker's graceful-shutdown hard budget when
    # sizing its own SIGKILL escalation.
    'TOFU_SHUTDOWN_HARD_SECS',
    'TOFU_HTTP_WRITE_STALL_SECS',
    # These must exist before the Python worker starts. Loading them later in
    # server.py's dotenv phase cannot reconfigure glibc or already-imported
    # BLAS/OpenMP runtimes.
    'TOFU_MALLOC_ARENA_MAX', 'TOFU_NUMERIC_THREADS',
    'OPENBLAS_NUM_THREADS', 'OMP_NUM_THREADS', 'MKL_NUM_THREADS',
    'NUMEXPR_NUM_THREADS',
}) | RESOURCE_BUDGET_ENV_KEYS

_DATA_LOCATION_ENV_KEYS = (
    'TOFU_DATA_DIR',
    'XDG_DATA_HOME',
    'LOCALAPPDATA',
)
_PYTEST_CONTEXT_ENV_KEYS = (
    'PYTEST_CURRENT_TEST',
    'TOFU_PYTEST_RUN_ROOT',
)
# The interpreter and dynamic loader consume these before any Python runs.
# A project .env reached them only through the worker's post-start boot
# loader, which can steer child processes but never the worker interpreter;
# the exec-time .env overlay keeps that boundary.
_DOTENV_EXEC_EXCLUDED_KEYS = frozenset({
    'PYTHONPATH', 'PYTHONHOME', 'PYTHONSTARTUP',
    'LD_PRELOAD', 'LD_LIBRARY_PATH',
})
_DOTENV_EXEC_EXCLUDED_PREFIXES = ('DYLD_',)
# Unreadable-.env failures already warned in this process, oldest first.
_DOTENV_WARNING_MEMORY = 32
_dotenv_warned_failures: dict[tuple[str, str], None] = {}
_dotenv_warned_failures_lock = threading.Lock()

logger = logging.getLogger(__name__)


def _now() -> float:
    return time.time()


def _hostname() -> str:
    try:
        return socket.gethostname()
    except Exception:
        return ''


@contextlib.contextmanager
def _store_lock(path: Path, *, exclusive: bool):
    """Hold ``<path>.lock``, the file lock ``lib.json_store`` writers and readers share.

    A FUSE open racing ``os.replace`` can fail with ENOENT although the store
    exists, so absence is decided only under this lock (docs/DEFENSIVE_PATTERNS.md,
    "A missing store is decided under its writers' lock"). A reader creates
    nothing: no lock file means no locked writer ever published ``path``.
    An unopenable lock file or a filesystem without advisory locks degrades
    to no lock, as in json_store.
    """
    import fcntl
    flags = os.O_RDWR | os.O_CREAT if exclusive else os.O_RDWR
    try:
        descriptor = os.open(f'{path}.lock', flags, 0o644)
    except OSError:
        yield
        return
    try:
        with contextlib.suppress(OSError):
            fcntl.flock(descriptor, fcntl.LOCK_EX if exclusive else fcntl.LOCK_SH)
        yield
    finally:
        os.close(descriptor)


def _atomic_json(path: Path, value: dict[str, Any]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f'{path.name}.{os.getpid()}.tmp')
    with _store_lock(path, exclusive=True):
        with tmp.open('w', encoding='utf-8') as fh:
            json.dump(value, fh, ensure_ascii=False, indent=2, sort_keys=True)
            fh.write('\n')
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp, path)


def _read_present_json(path: Path) -> dict[str, Any]:
    """One read of ``path``; FileNotFoundError propagates."""
    try:
        with path.open(encoding='utf-8') as fh:
            value = json.load(fh)
        return value if isinstance(value, dict) else {}
    except FileNotFoundError:
        raise
    except (OSError, ValueError, TypeError):
        return {}


def _read_json(path: Path) -> dict[str, Any]:
    try:
        return _read_present_json(path)
    except FileNotFoundError:
        pass
    with _store_lock(path, exclusive=False):
        try:
            return _read_present_json(path)
        except FileNotFoundError:
            return {}


MANAGER_STATE_FILE = 'server-manager-state.json'
RESTART_IN_PROGRESS = frozenset({'started', 'retrying', 'deferred'})


def read_restart_outcome(project_path: str) -> dict[str, Any]:
    """The manager's last restart outcome (``lastRestart``) for application views.

    Written by ``tofu-manager`` (``packages/tofu-manager``): ``outcome`` is
    ``started``, ``refused`` (decided before the old worker stopped; it keeps
    serving), ``retrying``, ``deferred``, ``spawned`` or ``paused`` (crash
    budget exhausted); ``uncleanCloses`` names resident hosts whose close the
    replacement could not confirm. ``{}`` when no manager recorded one.
    """
    outcome = _read_json(Path(project_path) / 'data' / MANAGER_STATE_FILE).get('lastRestart')
    return dict(outcome) if isinstance(outcome, dict) else {}


def proc_start_ticks(pid: int) -> int | None:
    """Return Linux /proc start ticks, which disambiguate PID reuse."""
    try:
        raw = Path(f'/proc/{int(pid)}/stat').read_text(encoding='utf-8')
        # comm is parenthesized and may contain spaces; fields after its final
        # ')' begin with field 3.  starttime is field 22 => remainder index 19.
        rest = raw[raw.rfind(')') + 2:].split()
        return int(rest[19])
    except (OSError, ValueError, IndexError, TypeError):
        return None


def proc_start_epoch(pid: int) -> float | None:
    ticks = proc_start_ticks(pid)
    if ticks is None:
        return None
    try:
        boot = None
        for line in Path('/proc/stat').read_text(encoding='utf-8').splitlines():
            if line.startswith('btime '):
                boot = float(line.split()[1])
                break
        if boot is None:
            return None
        return boot + (ticks / float(os.sysconf('SC_CLK_TCK')))
    except (OSError, ValueError, TypeError):
        return None


def proc_env_value(pid: int, name: str) -> str | None:
    try:
        for item in Path(f'/proc/{int(pid)}/environ').read_bytes().split(b'\0'):
            key, sep, value = item.partition(b'=')
            if sep and key.decode(errors='ignore') == name:
                return value.decode('utf-8', errors='replace')
    except (OSError, ValueError, TypeError):
        pass
    return None


def proc_cmdline(pid: int) -> str | None:
    try:
        return Path(f'/proc/{int(pid)}/cmdline').read_bytes().replace(b'\0', b' ').decode(
            'utf-8', errors='replace').strip()
    except (OSError, ValueError, TypeError):
        return None


def proc_cwd(pid: int) -> str | None:
    try:
        return os.path.realpath(os.readlink(f'/proc/{int(pid)}/cwd'))
    except (OSError, ValueError, TypeError):
        return None


def pid_is_server(pid: int) -> bool:
    if not pid_is_alive(pid):
        return False
    cmdline = proc_cmdline(pid)
    # An unreadable live process is ambiguous: report it as live so start
    # fails closed.  Stop applies stricter identity checks before signalling.
    # `tofu-server` is the current serving entrypoint; `server.py` remains
    # recognized only so an in-flight pre-cutover process is adopted/stopped.
    return cmdline is None or 'tofu-server' in cmdline or 'server.py' in cmdline


_OFFLINE_STORAGE_COMMAND_LABELS = (
    ('scripts/storage_deep_clean.py', 'SQLite deep clean'),
    ('scripts/migrate_sqlite_to_postgres.py',
     'SQLite to PostgreSQL migration'),
)
_OFFLINE_STORAGECTL_COMMANDS = frozenset({
    'baseline', 'integrity-check', 'restore', 'handoff',
})


def _legacy_storage_lease_owner(cmdline: str | None) -> tuple[str, str]:
    """Classify old lease stamps without exposing the holder's command line."""
    command = str(cmdline or '')
    for marker, label in _OFFLINE_STORAGE_COMMAND_LABELS:
        if marker in command:
            return 'offline_maintenance', label
    if 'scripts/storagectl.py' in command:
        try:
            arguments = set(shlex.split(command))
        except ValueError:
            arguments = set(command.split())
        operation = next(
            (item for item in _OFFLINE_STORAGECTL_COMMANDS
             if item in arguments),
            None,
        )
        if operation:
            return 'offline_maintenance', f'Storage {operation}'
    if '-m lib.storage_authority_sql' in command:
        return 'storage_authority_sql', 'Storage sidecar'
    # The native Tofu-DB authority (``tofu-db serve``) is exec'd by
    # lib.storage.native_launch; it is the same child sidecar role,
    # never an independent daemon.
    try:
        tokens = shlex.split(command)
    except ValueError:
        tokens = command.split()
    if len(tokens) >= 2:
        base = os.path.basename(tokens[0]).lower()
        if base in ('tofu-db', 'tofu-db.exe') and tokens[1] == 'serve':
            return 'storage_authority_sql', 'Storage sidecar'
        if (base in ('tofu-sql-authority', 'tofu-sql-authority.exe')
                and (tokens[1] == 'serve' or tokens[1] == '--root'
                     or tokens[1].startswith('--root='))):
            return 'storage_authority_sql', 'Storage sidecar'
    return 'unknown', 'Storage operation'


def read_storage_lease_status(data_dir: str | Path) -> dict[str, Any]:
    """Inspect one storage lease using its OS lock as the sole authority.

    The JSON stamp is diagnostic metadata only.  A stale ``status=running``
    stamp never blocks startup; conversely, an unreadable held lock remains a
    fail-closed unknown owner.  Returned data deliberately excludes command
    lines, lease IDs and authority paths so the manager API cannot leak
    operator arguments or credentials.
    """
    root = Path(data_dir)
    lock_path = root / '.storage-sidecar.lock'
    lease_path = root / '.storage-sidecar-lease.json'
    result: dict[str, Any] = {
        'held': False,
        'kind': None,
        'label': None,
        'pid': None,
        'host': None,
        'startedAt': None,
        'ageSeconds': None,
        'holderVerified': False,
    }
    if not lock_path.is_file():
        return result
    try:
        handle = lock_path.open('r+b')
    except OSError:
        return {
            **result,
            'held': True,
            'kind': 'unknown',
            'label': 'Storage operation',
        }
    try:
        try:
            if os.name == 'nt':  # pragma: no cover - Windows CI
                import msvcrt
                handle.seek(0)
                msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
                msvcrt.locking(handle.fileno(), msvcrt.LK_UNLCK, 1)
            else:
                import fcntl
                fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                fcntl.flock(handle.fileno(), fcntl.LOCK_UN)
            return result
        except (OSError, BlockingIOError):
            result['held'] = True
    finally:
        handle.close()

    stamp = _read_json(lease_path)
    host = str(stamp.get('host') or '').strip()[:255] or None
    try:
        pid = int(stamp.get('pid'))
        if pid <= 1:
            pid = None
    except (TypeError, ValueError):
        pid = None
    try:
        started_at = float(stamp.get('started_unix_ms')) / 1000.0
        if started_at <= 0:
            started_at = None
    except (TypeError, ValueError):
        started_at = None

    kind = str(stamp.get('owner_kind') or '').strip().lower()
    label = ' '.join(str(stamp.get('owner_label') or '').split())[:120]
    # ProjectLease marks the native Tofu-DB authority 'tofudb'; normalize it
    # to the sidecar role it plays so drain grace and orphan reaping apply.
    known_kinds = {
        'offline_maintenance': 'offline_maintenance',
        'storage_authority_sql': 'storage_authority_sql',
        'storage_operation': 'storage_operation',
        'tofudb': 'storage_authority_sql',
    }
    kind = known_kinds.get(kind, '')
    same_host = bool(host and host == _hostname())
    process_alive = bool(pid and same_host and pid_is_alive(pid))
    if process_alive:
        inferred_kind, inferred_label = _legacy_storage_lease_owner(
            proc_cmdline(pid))
        if not kind or inferred_kind == 'offline_maintenance':
            kind = inferred_kind
            label = inferred_label
    if not kind:
        kind = 'unknown'
    if not label:
        label = {
            'offline_maintenance': 'Offline storage maintenance',
            'storage_authority_sql': 'Storage sidecar',
            'storage_operation': 'Storage operation',
        }.get(kind, 'Storage operation')
    age_seconds = (
        max(0.0, _now() - started_at) if started_at is not None else None)
    return {
        **result,
        'kind': kind,
        'label': label,
        'pid': pid,
        'host': host,
        'startedAt': started_at,
        'ageSeconds': round(age_seconds, 1) if age_seconds is not None else None,
        'holderVerified': process_alive,
    }


_DATA_ROOT_ENV_KEYS = ('TOFU_DATA_DIR', 'TOFU_DATA_LAYOUT', 'XDG_DATA_HOME', 'LOCALAPPDATA')


def worker_data_directory(project_path: str, server_env: dict[str, str] | None = None) -> Path:
    """The ``data/`` directory a managed worker of *project_path* resolves.

    The worker writes its instance lock under ``data_root()``, which follows
    the data-location names of its launch environment: ambient, then the
    project's current ``.env``, then validated ``serverEnv`` (the precedence of
    ``managed_worker_environment``). Reading ``<project>/data`` instead
    misreports a worker on ``TOFU_DATA_DIR`` as a foreign port owner.
    """
    project = os.path.realpath(project_path)
    project_values = _read_project_dotenv(project)
    environment: dict[str, str] = {}
    for key in _DATA_ROOT_ENV_KEYS:
        for source in (os.environ, project_values, server_env or {}):
            if source.get(key):
                environment[key] = str(source[key])
    return Path(resolve_runtime_base(
        environment, repository_root=project, allow_probe=False, report=False)) / 'data'


def read_lock_status(project_path: str, server_env: dict[str, str] | None = None) -> dict[str, Any]:
    project = os.path.realpath(project_path)
    lock_path = worker_data_directory(project, server_env) / '.server.lock'
    result: dict[str, Any] = {
        'projectPath': project,
        'running': False,
        'pid': None,
        'host': None,
        'sameHost': None,
        'lockPresent': lock_path.is_file(),
        'stale': False,
        'processStartTime': None,
        'processStartedAt': None,
        'processCwd': None,
        'projectMatches': None,
        'cmdline': None,
        'externalOwner': None,
    }
    if not result['lockPresent']:
        return result
    try:
        entry = (lock_path.read_text(encoding='utf-8').splitlines() or [''])[0].strip()
    except OSError:
        result['stale'] = True
        return result
    if '@' not in entry:
        result['stale'] = True
        return result
    raw_pid, _, host = entry.partition('@')
    if not raw_pid.isdigit():
        result['stale'] = True
        return result
    pid = int(raw_pid)
    result['pid'] = pid
    result['host'] = host or None
    result['sameHost'] = (host == _hostname()) if host else None
    result['processStartTime'] = proc_start_ticks(pid)
    result['processStartedAt'] = proc_start_epoch(pid)
    result['processCwd'] = proc_cwd(pid)
    result['projectMatches'] = (
        result['processCwd'] == project if result['processCwd'] is not None else None)
    result['cmdline'] = proc_cmdline(pid)
    result['externalOwner'] = proc_env_value(pid, 'TOFU_MANAGED_BY')
    if result['sameHost'] is False:
        return result
    if pid_is_server(pid):
        result['running'] = True
    else:
        result['stale'] = True
    return result


def listener_pids(port: int) -> list[int]:
    """Return listener PIDs visible through ss; [] also means unavailable."""
    try:
        out = subprocess.run(
            ['ss', '-ltnp'], capture_output=True, text=True, timeout=3,
        ).stdout
    except (OSError, subprocess.SubprocessError):
        return []
    found: set[int] = set()
    suffix = f':{int(port)}'
    for line in out.splitlines():
        cols = line.split()
        if not any(col.endswith(suffix) for col in cols[:6]):
            continue
        marker = 'pid='
        start = 0
        while True:
            at = line.find(marker, start)
            if at < 0:
                break
            digits = []
            for ch in line[at + len(marker):]:
                if not ch.isdigit():
                    break
                digits.append(ch)
            if digits:
                found.add(int(''.join(digits)))
            start = at + len(marker)
    return sorted(found)


def _valid_server_port(raw: Any) -> int | None:
    try:
        port = int(raw)
    except (ValueError, TypeError):
        return None
    return port if 1 <= port <= 65535 else None


HTTP_PROBE_RESPONSE_LIMIT = 64 * 1024


def _read_probe_json(
    url: str, *, timeout: float, context: ssl.SSLContext | None = None,
) -> tuple[int, dict[str, Any]]:
    """Read one bounded JSON probe response, including structured HTTP errors."""
    try:
        with loopback_urlopen(
                url, timeout=timeout, context=context) as response:
            status = int(response.status)
            body = response.read(HTTP_PROBE_RESPONSE_LIMIT + 1)
    except urllib.error.HTTPError as exc:
        status = int(exc.code)
        try:
            body = exc.read(HTTP_PROBE_RESPONSE_LIMIT + 1)
        finally:
            exc.close()
    if len(body) > HTTP_PROBE_RESPONSE_LIMIT:
        raise ValueError(
            f'probe response exceeds {HTTP_PROBE_RESPONSE_LIMIT} bytes')
    payload = json.loads(body.decode('utf-8') or '{}')
    if not isinstance(payload, dict):
        raise ValueError('probe response must be a JSON object')
    return status, payload


def _readiness_failure_detail(
    status: int, payload: dict[str, Any],
) -> str:
    error = payload.get('error')
    error_code = ''
    error_message = ''
    if isinstance(error, dict):
        error_code = str(error.get('code') or '').strip()
        error_message = str(error.get('message') or '').strip()
    elif error:
        error_message = str(error).strip()
    message = str(payload.get('message') or error_message or '').strip()
    state = str(payload.get('state') or 'unknown').strip()
    storage = payload.get('storage')
    storage_state = (
        str(storage.get('state') or 'unknown').strip()
        if isinstance(storage, dict) else 'unknown')
    reason = ': '.join(part for part in (error_code, message) if part)
    suffix = f'lifecycle={state}, storage={storage_state}, HTTP {status}'
    return f'{reason}; {suffix}' if reason else suffix


def _settle_readiness_probe(
    result: dict[str, Any],
    *,
    scheme: str,
    port: int,
    status: int,
    payload: dict[str, Any],
) -> dict[str, Any]:
    """Project one already-fetched readiness response onto a live worker."""
    storage = payload.get('storage')
    readiness_state = payload.get('state')
    storage_state = storage.get('state') if isinstance(storage, dict) else None
    ready = bool(
        200 <= status < 300
        and payload.get('ok') is True
        and payload.get('ready') is True)
    result.update({
        'ready': ready,
        'readinessState': readiness_state,
        'storageState': storage_state,
    })
    if ready:
        result['url'] = f'{scheme}://localhost:{port}'
        return result
    detail = 'application readiness failed: ' + _readiness_failure_detail(
        status, payload)
    result.update(readinessError=detail, error=detail)
    return result


def probe_application_readiness(
    port: int,
    expected_pid: int | None,
    *,
    preferred_scheme: str = '',
    timeout: float = READINESS_PROBE_DEADLINE_SECONDS,
) -> dict[str, Any]:
    """Verify loopback worker identity and its dependency readiness.

    ``health`` remains a compatibility alias for identity liveness. It must
    not be used as traffic readiness; callers require both ``liveness`` and
    ``ready``. Current workers return their PID from ``/api/ready``, allowing
    one normal probe. Older workers fall back to the two-endpoint contract.

    ``timeout`` bounds the whole probe (the readiness liveness contract's
    per-probe deadline). ``outcome`` says whether anything answered
    (``serverctl_pkg.readiness_liveness``) and ``latencySeconds`` how long
    the probe took: to the deciding answer, or to the deadline. A deadline
    expiry stops the probe: a server that accepted the request but did not
    answer it cannot answer another endpoint or scheme sooner.
    """
    started = time.monotonic()
    deadline_at = started + timeout
    result: dict[str, Any] = {
        'health': False,
        'liveness': False,
        'ready': False,
        'scheme': None,
        'url': None,
        'liveUrl': None,
        'payloadPid': None,
        'pidMatches': False,
        'livenessError': '',
        'readinessError': '',
        'readinessState': None,
        'storageState': None,
        'outcome': UNANSWERED,
        'latencySeconds': 0.0,
        'deadlineSeconds': timeout,
    }

    def settled(outcome: str) -> dict[str, Any]:
        result['outcome'] = outcome
        result['latencySeconds'] = round(time.monotonic() - started, 3)
        return result

    def read(url: str, context: ssl.SSLContext | None) -> tuple[int, dict[str, Any]]:
        remaining = deadline_at - time.monotonic()
        if remaining <= 0:
            raise TimeoutError(f'readiness probe deadline of {timeout:g} s expired')
        return _read_probe_json(url, timeout=remaining, context=context)

    checked_port = _valid_server_port(port)
    if checked_port is None:
        result['livenessError'] = f'invalid application port: {port!r}'
        result['error'] = result['livenessError']
        return settled(UNANSWERED)
    if not isinstance(expected_pid, int):
        result['livenessError'] = 'locked worker PID is unavailable'
        result['error'] = result['livenessError']
        return settled(UNANSWERED)

    schemes = ([preferred_scheme]
               if preferred_scheme in ('http', 'https') else [])
    schemes.extend(
        scheme for scheme in ('http', 'https') if scheme not in schemes)
    last_error = ''
    outcome = UNANSWERED
    for scheme in schemes:
        context = ssl._create_unverified_context() if scheme == 'https' else None
        base_url = f'{scheme}://127.0.0.1:{checked_port}'
        ready_status = None
        ready_payload = None
        ready_error = ''
        try:
            ready_status, ready_payload = read(base_url + '/api/ready', context)
        except (OSError, ValueError, urllib.error.URLError,
                json.JSONDecodeError) as exc:
            ready_error = f'{scheme} readiness probe failed: {exc}'
            if probe_outcome(exc) == TIMEOUT:
                last_error = (f'{scheme} readiness probe gave no answer within '
                              f'{timeout:g} s')
                outcome = TIMEOUT
                break
            if isinstance(exc, ValueError):
                outcome = ANSWERED

        if ready_payload is not None:
            outcome = ANSWERED
        if ready_payload is not None and ready_payload.get('pid') is not None:
            payload_pid = ready_payload.get('pid')
            if payload_pid != expected_pid:
                last_error = (
                    'readiness response PID does not match the locked worker '
                    f'(expected {expected_pid}, got {payload_pid})')
                continue
            result.update({
                'health': True,
                'liveness': True,
                'scheme': scheme,
                'liveUrl': f'{scheme}://localhost:{checked_port}',
                'payloadPid': payload_pid,
                'pidMatches': True,
                'livenessError': '',
            })
            _settle_readiness_probe(
                result,
                scheme=scheme,
                port=checked_port,
                status=int(ready_status),
                payload=ready_payload,
            )
            return settled(ANSWERED)

        # Compatibility path for a worker generation whose readiness payload
        # predates the PID field, or when readiness transport itself failed.
        try:
            health_status, health_payload = read(base_url + '/api/health', context)
        except (OSError, ValueError, urllib.error.URLError,
                json.JSONDecodeError) as exc:
            last_error = f'{scheme} identity liveness probe failed: {exc}'
            if probe_outcome(exc) == TIMEOUT:
                last_error = (f'{scheme} identity liveness probe gave no answer '
                              f'within {timeout:g} s')
                outcome = TIMEOUT
                break
            if isinstance(exc, ValueError):
                outcome = ANSWERED
            continue
        outcome = ANSWERED

        payload_pid = health_payload.get('pid')
        pid_matches = payload_pid == expected_pid
        live = bool(
            200 <= health_status < 300
            and health_payload.get('ok') is True
            and pid_matches)
        if not live:
            if not pid_matches:
                last_error = (
                    'identity liveness response PID does not match the '
                    f'locked worker (expected {expected_pid}, got {payload_pid})')
            else:
                last_error = (
                    f'identity liveness probe returned HTTP {health_status} '
                    'without ok=true')
            continue

        result.update({
            'health': True,
            'liveness': True,
            'scheme': scheme,
            'liveUrl': f'{scheme}://localhost:{checked_port}',
            'payloadPid': payload_pid,
            'pidMatches': True,
            'livenessError': '',
        })
        if ready_payload is None:
            detail = ready_error or f'{scheme} readiness probe failed'
            result.update(readinessError=detail, error=detail)
            return settled(ANSWERED)
        _settle_readiness_probe(
            result,
            scheme=scheme,
            port=checked_port,
            status=int(ready_status),
            payload=ready_payload,
        )
        return settled(ANSWERED)

    result['livenessError'] = last_error or 'identity liveness probe failed'
    result['error'] = result['livenessError']
    return settled(outcome)


def _read_project_dotenv(project_path: str) -> dict[str, str]:
    """Read the project's current ``.env`` with the canonical parser.

    An unreadable, oversized or non-UTF-8 file reads as empty after a warning
    (once per distinct failure until the file reads again).
    """
    dotenv = Path(project_path) / '.env'
    try:
        values = read_dotenv_values(dotenv)
    except OSError as exc:
        failure = (str(dotenv), str(exc))
        with _dotenv_warned_failures_lock:
            first_occurrence = failure not in _dotenv_warned_failures
            if first_occurrence:
                _dotenv_warned_failures[failure] = None
                while len(_dotenv_warned_failures) > _DOTENV_WARNING_MEMORY:
                    del _dotenv_warned_failures[next(iter(_dotenv_warned_failures))]
        if first_occurrence:
            logger.warning(
                'project .env not applied; inherited Supervisor values remain '
                'in effect: %s', exc)
        return {}
    with _dotenv_warned_failures_lock:
        for failure in [failure for failure in _dotenv_warned_failures
                        if failure[0] == str(dotenv)]:
            del _dotenv_warned_failures[failure]
    return values


def project_server_env(project_path: str) -> dict[str, str]:
    """Return the lifecycle-allowlisted values of the project's ``.env``."""
    return {
        key: value
        for key, value in _read_project_dotenv(project_path).items()
        if key in SERVER_ENV_KEYS
    }


def managed_worker_environment(
    project_path: str,
    manager_values: dict[str, str],
    server_env: dict[str, str],
) -> dict[str, str]:
    """Compose the launch environment of one Supervisor-managed worker."""
    env = os.environ.copy()
    env.update({
        key: value
        for key, value in _read_project_dotenv(project_path).items()
        if key not in _DOTENV_EXEC_EXCLUDED_KEYS
        and not key.startswith(_DOTENV_EXEC_EXCLUDED_PREFIXES)
    })
    env.update(manager_values)
    env.update({str(key): str(value) for key, value in server_env.items()})
    install_process_resource_defaults(env)
    return env


def _path_is_pytest_owned(raw_path: object, project_path: str) -> bool:
    """Return whether a path is inside a recognizable pytest-owned root."""
    value = str(raw_path or '').strip()
    if not value:
        return False
    try:
        path = Path(value).expanduser()
        if not path.is_absolute():
            path = Path(project_path) / path
        parts = path.resolve(strict=False).parts
    except (OSError, RuntimeError, ValueError):
        return False
    for part in parts:
        if part.startswith(('tofu-pytest-runs-', 'tofu-test-data-',
                            'tofu-test-storage-')):
            return True
        if part.startswith('pytest-of-'):
            return True
        if part.startswith('pytest-') and part[7:].isdigit():
            return True
        if part.startswith('popen-gw') and part[8:].isdigit():
            return True
    return False


def production_server_environment_error(
    project_path: str,
    environment: dict[str, object],
) -> str:
    """Reject test-owned state from a non-test (production) checkout.

    Test projects are allowed to use their disposable data roots. The unsafe
    combination is a durable/real checkout plus either a pytest process marker
    or a data-location variable rooted in pytest's temporary namespace.
    """
    if _path_is_pytest_owned(project_path, project_path):
        return ''
    for key in _DATA_LOCATION_ENV_KEYS:
        if _path_is_pytest_owned(environment.get(key), project_path):
            return (
                f'production lifecycle refused: {key} points into '
                'pytest-owned temporary storage')
    for key in _PYTEST_CONTEXT_ENV_KEYS:
        if str(environment.get(key) or '').strip():
            return (
                f'production lifecycle refused: inherited pytest context '
                f'({key})')
    if str(environment.get('TOFU_TESTING') or '').strip() == '1':
        return 'production lifecycle refused: inherited pytest context (TOFU_TESTING)'
    return ''
