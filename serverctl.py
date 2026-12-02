#!/usr/bin/env python3
"""serverctl.py — thin exec shim delegating lifecycle CLI to Rust ``tofu ctl``.

Wave 6A retired the 3,000+ line Python lifecycle controller, doctor, status,
logs, cron recovery, login-url, and support-bundle CLI into ``packages/tofu-cli``
(``tofu ctl`` / ``tofu doctor``). This module remains as:
  1. a compatibility CLI shim that ``os.execv``s directly into ``tofu ctl``, and
  2. minimal pure-Python preparation/validation compatibility exports still
     imported by ``server.py``, ``bootstrap_pkg/server_entry.py``,
     ``lib/self_update/_apply.py``, ``lib/server/server_assembly.py``, and
     ``serverctl_pkg/application_restart.py``.
"""
from __future__ import annotations

import argparse
from collections.abc import Mapping
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.parse
import urllib.request

from server_manager import SERVER_ENV_KEYS, read_lock_status
from serverctl_pkg.restart_budget import (
    FRONTEND_BUILD_SECONDS,
    FRONTEND_LOCK_WAIT_SECONDS,
    LIFECYCLE_REQUEST_SECONDS,
    NATIVE_CHILD_SECONDS,
)
from supervisor_protocol import (
    SupervisorRefreshError,
    refresh_supervisor,
    supervisor_generation_matches,
)
from tofu_db._loopback import urlopen as loopback_urlopen
from tofu_dotenv import parse_env_boolean, read_dotenv_values

# The checkout this file belongs to is the project it controls.
PROJECT = os.path.realpath(os.path.dirname(os.path.abspath(__file__)))
MANAGER_HOST = os.environ.get('TOFU_SUPERVISOR_HOST', '127.0.0.1')
try:
    MANAGER_PORT = int(os.environ.get('TOFU_SUPERVISOR_PORT', '15001'))
except ValueError:
    MANAGER_PORT = 15001
BASE_URL = f'http://{MANAGER_HOST}:{MANAGER_PORT}'
BUILD_HINT = 'cargo build --release -p tofu-cli --bin tofu'

_MANAGER_LAUNCH_TIMEOUT_FLOOR = 25.0
_FRONTEND_REPAIR_TIMEOUT_SECONDS = FRONTEND_BUILD_SECONDS
_FRONTEND_BUILD_LOCK_TIMEOUT_SECONDS = FRONTEND_LOCK_WAIT_SECONDS
_FRONTEND_BUDGET_POLICY_ENV = 'TOFU_FRONTEND_BUDGET_POLICY'
_FRONTEND_BUDGET_VIOLATION_PREFIX = 'TOFU_BUNDLE_BUDGET_VIOLATION '

_INSTANCE_ACTIONS = frozenset({
    'start', 'stop', 'restart', 'ensure', 'install-recovery', 'prepare-frontend',
})


class ManagerUnavailable(RuntimeError):
    pass


class ManagerServesAnotherProject(RuntimeError):
    """The manager port answers for other projects: another live instance owns it."""

    def __init__(self, projects: list[str]):
        self.projects = list(projects)
        super().__init__(
            f'the lifecycle manager on {BASE_URL} serves {", ".join(self.projects)}, not '
            f'{PROJECT}. Nothing was changed. Give this checkout its own manager port '
            '(TOFU_SUPERVISOR_PORT) and server PORT; benchmarks/startup_idle_dispatch.py '
            'builds a complete isolated environment.')


class InheritedInstanceEnvironment(RuntimeError):
    """The environment names another instance's project: it belongs to that instance."""

    def __init__(self, inherited_project: str):
        self.inherited_project = inherited_project
        super().__init__(
            f'this environment belongs to the Tofu instance of {inherited_project} '
            f'(TOFU_PROJECT_PATH), not {PROJECT}. Its port, storage connection, heartbeat and '
            'process role would reach that instance. Nothing was changed. Start this checkout '
            'from a clean environment with its own PORT and TOFU_SUPERVISOR_PORT '
            '(benchmarks/startup_idle_dispatch.py builds one).')


def refuse_inherited_instance_environment(environment: Mapping[str, str] = os.environ) -> None:
    """Raise when *environment* carries another checkout's ``TOFU_PROJECT_PATH``."""
    inherited = (environment.get('TOFU_PROJECT_PATH') or '').strip()
    if inherited and os.path.realpath(inherited) != PROJECT:
        raise InheritedInstanceEnvironment(os.path.realpath(inherited))


def resolve_tofu_binary(
    base_dir: Path | str = PROJECT,
    environ: Mapping[str, str] | None = None,
) -> str:
    """Resolve the compiled Rust ``tofu`` executable or fail closed."""
    root = Path(base_dir)
    env = os.environ if environ is None else environ
    manager_override = str(env.get('TOFU_MANAGER_BINARY') or '').strip()
    if manager_override and manager_override != 'python':
        sibling = Path(manager_override).with_name('tofu')
        if sibling.is_file() and os.access(sibling, os.X_OK):
            return str(sibling)

    for candidate in (
        root / 'target' / 'release' / 'tofu',
        root / 'target' / 'debug' / 'tofu',
        root / 'packages' / 'tofu-cli' / 'target' / 'release' / 'tofu',
        root / 'packages' / 'tofu-cli' / 'target' / 'debug' / 'tofu',
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)

    from_path = shutil.which('tofu', path=env.get('PATH'))
    if from_path and os.path.isfile(from_path) and os.access(from_path, os.X_OK):
        return from_path

    raise RuntimeError(
        f'Unified Rust CLI binary `tofu` not found. Build it with `{BUILD_HINT}`.'
    )


def _cli_passthrough_env() -> dict[str, str]:
    """Build subprocess env preserving documented Rust CLI knobs."""
    env = dict(os.environ)
    for key, value in (
        ('TOFU_SUPERVISOR_HOST', os.environ.get('TOFU_SUPERVISOR_HOST')),
        ('TOFU_SUPERVISOR_PORT', os.environ.get('TOFU_SUPERVISOR_PORT')),
        ('TOFU_PUBLIC_HOST', os.environ.get('TOFU_PUBLIC_HOST')),
        ('TOFU_PUBLIC_URL', os.environ.get('TOFU_PUBLIC_URL')),
        ('TOFU_PUBLISHED_PORT', os.environ.get('TOFU_PUBLISHED_PORT')),
        ('TOFU_STARTUP_PROGRESS', os.environ.get('TOFU_STARTUP_PROGRESS')),
    ):
        if value:
            env[key] = value
    return env


def _format_probe_summary(probe: Mapping[str, object], stat: Mapping[str, int] | None = None) -> dict[str, object]:
    """Read-only diagnostic projection of a doctor probe snapshot (never limits work)."""
    from lib.cgroup_guard import reclaimable_file_bytes
    return {
        'effective_cpu_count': probe.get('effective_cpu_count'),
        'effective_memory_available_mb': probe.get('effective_memory_available_mb'),
        'reclaimable_file_bytes': reclaimable_file_bytes(dict(stat)) if stat else None,
    }


def _version_text() -> str:
    try:
        version = (Path(PROJECT) / 'VERSION').read_text(encoding='utf-8').strip()
    except OSError:
        version = 'unknown'
    return f'Tofu {version or "unknown"}'


# ── Shared option validation & env allowlist (imported by server.py) ──────────


def _forwarded_server_env() -> dict[str, str]:
    try:
        project_values = read_dotenv_values(Path(PROJECT) / '.env')
    except OSError as exc:
        raise ManagerUnavailable(f'cannot read project .env: {exc}') from exc
    result: dict[str, str] = {}
    for key in SERVER_ENV_KEYS:
        value = os.environ.get(key) if key in os.environ else project_values.get(key)
        if value:
            result[key] = value
    return result


def _forwarded_option_values(args: list[str], name: str) -> tuple[list[str], str]:
    values: list[str] = []
    index = 0
    while index < len(args):
        item = args[index]
        if item == name:
            if index + 1 >= len(args) or args[index + 1].startswith('--'):
                return [], f'{name} requires a value'
            values.append(args[index + 1])
            index += 2
            continue
        if item.startswith(name + '='):
            value = item.partition('=')[2]
            if not value:
                return [], f'{name} requires a value'
            values.append(value)
        index += 1
    if len(values) > 1:
        return [], f'{name} may be supplied only once'
    return values, ''


def _forwarded_server_options_error(
        args: list[str], server_env: dict[str, str]) -> str:
    value_options = ('--host', '--port', '--certfile', '--keyfile', '--workers')
    seen_flags: set[str] = set()
    index = 0
    while index < len(args):
        item = args[index]
        if item == '--no-tls':
            if item in seen_flags:
                return f'{item} may be supplied only once'
            seen_flags.add(item)
            index += 1
            continue
        if item in value_options:
            if index + 1 >= len(args) or args[index + 1].startswith('--'):
                return f'{item} requires a value'
            index += 2
            continue
        option_name, equals, option_value = item.partition('=')
        if equals and option_name in value_options:
            if not option_value:
                return f'{option_name} requires a value'
            index += 1
            continue
        if item.startswith('-'):
            return 'unsupported server option; run `python server.py --help`'
        return 'positional server arguments are not supported'

    ports, error = _forwarded_option_values(args, '--port')
    if error:
        return error
    raw_port = ports[0] if ports else server_env.get('PORT')
    if raw_port is not None:
        try:
            port = int(raw_port)
        except (TypeError, ValueError):
            port = 0
        if not 1 <= port <= 65535:
            source = '--port' if ports else 'PORT'
            return f'{source} must be an integer from 1 to 65535 (got {raw_port!r})'

    workers, error = _forwarded_option_values(args, '--workers')
    if error:
        return error
    if workers:
        try:
            worker_count = int(workers[0])
        except (TypeError, ValueError):
            worker_count = 0
        if worker_count != 1:
            return '--workers must be 1; scale with separate replicas'

    option_values: dict[str, list[str]] = {}
    for option in ('--host', '--certfile', '--keyfile'):
        values, error = _forwarded_option_values(args, option)
        if error:
            return error
        option_values[option] = values
    cert_configured = bool(option_values['--certfile'] or server_env.get('TLS_CERTFILE'))
    key_configured = bool(option_values['--keyfile'] or server_env.get('TLS_KEYFILE'))
    if cert_configured != key_configured:
        return '--certfile and --keyfile must be configured together'
    if cert_configured and key_configured:
        for label, configured_path in (
            ('--certfile/TLS_CERTFILE',
             option_values['--certfile'][0] if option_values['--certfile'] else server_env['TLS_CERTFILE']),
            ('--keyfile/TLS_KEYFILE',
             option_values['--keyfile'][0] if option_values['--keyfile'] else server_env['TLS_KEYFILE']),
        ):
            path = Path(configured_path)
            if not path.is_absolute():
                path = Path(PROJECT) / path
            if not path.is_file():
                return f'{label} file does not exist: {path}'
    raw_tls = str(server_env.get('TOFU_TLS') or '').strip()
    if raw_tls and parse_env_boolean(raw_tls) is None \
            and '--no-tls' not in seen_flags \
            and not (cert_configured and key_configured):
        return (
            f'unsupported TOFU_TLS={raw_tls!r}; expected 0/1, false/true, '
            'no/yes, off/on, or disabled/enabled')
    return ''


# ── Artifact preparation helpers (imported by server/self-update/manager) ─────


def _captured_build_output_tail(output: object) -> str:
    if output is None:
        return ''
    text = output.decode('utf-8', 'replace') if isinstance(output, bytes) else str(output)
    return text.strip()[-4000:]


def _lifecycle_owns_frontend() -> bool:
    try:
        project_values = read_dotenv_values(Path(PROJECT) / '.env')
    except OSError:
        project_values = {}
    role = os.environ.get('TOFU_PROCESS_ROLE') or project_values.get('TOFU_PROCESS_ROLE') or 'all'
    try:
        from lib.process_roles import CAPABILITY_FRONTEND, process_role_has
        return process_role_has(role, CAPABILITY_FRONTEND)
    except (ImportError, ValueError):
        return False


def _validate_frontend_artifact() -> None:
    selected_project = Path(PROJECT).resolve()
    verifier = selected_project / 'scripts' / 'verify_frontend_dist.py'
    if not verifier.is_file():
        raise RuntimeError(f'frontend validator is missing: {verifier}')
    completed = subprocess.run(
        [sys.executable, str(verifier), '--authoring-freshness'],
        cwd=selected_project, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        text=True, timeout=30.0)
    if completed.returncode:
        raise RuntimeError((completed.stdout or '').strip()[-2000:] or 'frontend artifact validation failed')


def _frontend_source_fingerprint() -> str:
    selected_project = Path(PROJECT).resolve()
    verifier = selected_project / 'scripts' / 'verify_frontend_dist.py'
    try:
        completed = subprocess.run(
            [sys.executable, str(verifier), '--source-fingerprint'],
            cwd=selected_project, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            text=True, timeout=30.0)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return f'unavailable: {exc}'
    output = (completed.stdout or '').strip()
    return output if completed.returncode == 0 else f'unavailable: {output[-2000:]}'


def _source_frontend_build_command() -> list[str] | None:
    project = Path(PROJECT)
    build_script = project / 'scripts' / 'build_frontend.mjs'
    vite_package = project / 'node_modules' / 'vite' / 'package.json'
    if not build_script.is_file() or not vite_package.is_file():
        return None
    project_values = read_dotenv_values(project / '.env')
    override = (os.environ.get('TOFU_NODE') or project_values.get('TOFU_NODE') or '').strip()
    candidates = [override] if override else [str(Path(sys.executable).with_name('node'))]
    if not override:
        candidates.extend(str(Path(directory) / 'node') for directory in os.get_exec_path())
    failures = []
    for node in dict.fromkeys(candidates):
        if not Path(node).is_file() or not os.access(node, os.X_OK):
            if override:
                failures.append(f'{node}: executable not found')
            continue
        try:
            probe = subprocess.run(
                [node, '--version'], stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                text=True, timeout=5)
        except (OSError, subprocess.TimeoutExpired) as exc:
            failures.append(f'{node}: {exc}')
            continue
        if probe.returncode == 0:
            return [node, str(build_script)]
        failures.append(f'{node}: {_captured_build_output_tail(probe.stdout)}')
    if failures:
        raise RuntimeError('No runnable Node for frontend preparation. Set TOFU_NODE '
                           'to a compatible executable.\n' + '\n'.join(failures)[-4000:])
    return None


def _ensure_canary_browser(build_environment: dict[str, str]) -> str:
    python = (build_environment.get('TOFU_PYTHON')
              or build_environment.get('PYTHON') or sys.executable)
    from serverctl_pkg.native_engine import _run
    try:
        _run(
            [python, str(Path(PROJECT) / 'chromium_env.py'), '--ensure-headless-shell'],
            cwd=Path(PROJECT), environment=build_environment,
            timeout=_FRONTEND_REPAIR_TIMEOUT_SECONDS,
            progress='Preparing frontend canary Chromium',
            failure_subject='Headless Chromium preparation')
    except (OSError, RuntimeError) as exc:
        lines = [line for line in str(exc).splitlines() if line.strip()]
        return ('the frontend bundle canary needs a headless Chromium: '
                + (lines[-1].strip() if lines else type(exc).__name__))
    return ''


def _relay_frontend_budget_violation(output: str) -> None:
    for line in output.splitlines():
        if not line.startswith(_FRONTEND_BUDGET_VIOLATION_PREFIX):
            continue
        detail = line[len(_FRONTEND_BUDGET_VIOLATION_PREFIX):]
        try:
            payload = json.loads(detail)
        except ValueError:
            payload = None
        if isinstance(payload, dict) and payload.get('detail'):
            detail = str(payload['detail'])
        print(f'[{time.strftime("%H:%M:%S")}] Frontend bundle budget violation '
              f'(automatic preparation still publishes it): {detail}',
              file=sys.stderr, flush=True)


def _rebuild_frontend_until_sources_settle(
        command: list[str], build_environment: dict[str, str],
        capture_output: bool, initial_error_message: str) -> str:
    from serverctl_pkg.native_engine import _run
    attempt_sources = _frontend_source_fingerprint()
    while True:
        try:
            output = _run(
                command, cwd=Path(PROJECT), timeout=_FRONTEND_REPAIR_TIMEOUT_SECONDS,
                environment=build_environment,
                progress=None if capture_output else 'Building frontend resources',
                failure_subject='frontend artifact rebuild')
        except KeyboardInterrupt as exc:
            message = str(exc) or 'frontend artifact rebuild cancelled'
            return message if capture_output else message + '; run `npm run build:frontend` manually'
        except RuntimeError as exc:
            message = str(exc) or 'frontend artifact rebuild failed'
            failure = message if capture_output else message + '; run `npm run build:frontend` manually'
        except OSError as exc:
            return f'frontend artifact rebuild could not start: {exc}'
        else:
            _relay_frontend_budget_violation(output)
            try:
                _validate_frontend_artifact()
                return ''
            except Exception as final_error:
                failure = (
                    'frontend artifact remained invalid after rebuild: '
                    f'{final_error}; initial error: {initial_error_message}')
        settled_sources = _frontend_source_fingerprint()
        if settled_sources == attempt_sources:
            return failure
        attempt_sources = settled_sources


def prepare_source_frontend_artifact(
        operation: str, *, capture_output: bool = False) -> str:
    if not _lifecycle_owns_frontend():
        return ''
    try:
        _validate_frontend_artifact()
        return ''
    except Exception as initial_error:
        initial_error_message = str(initial_error)
        try:
            command = _source_frontend_build_command()
        except RuntimeError as builder_error:
            return str(builder_error)
        if command is None:
            return (
                'frontend artifact validation failed and no local Vite '
                f'builder is available: {initial_error_message}')
    lock_path = Path(PROJECT) / 'data' / '.frontend-build.lock'
    try:
        lock_path.parent.mkdir(parents=True, exist_ok=True)
        lock_fd = os.open(lock_path, os.O_CREAT | os.O_RDWR, 0o600)
    except OSError as exc:
        return f'frontend artifact rebuild lock could not be created: {exc}'
    import fcntl
    with os.fdopen(lock_fd, 'a+', encoding='utf-8') as build_lock:
        lock_started = time.monotonic()
        while True:
            try:
                fcntl.flock(build_lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                if time.monotonic() - lock_started >= _FRONTEND_BUILD_LOCK_TIMEOUT_SECONDS:
                    return ('another frontend build is still running; '
                            'preparation stopped before shutdown. Retry after '
                            'that build finishes; the current service remains online.')
                time.sleep(0.2)
        try:
            _validate_frontend_artifact()
            return ''
        except Exception:
            pass
        build_environment = dict(os.environ)
        build_environment[_FRONTEND_BUDGET_POLICY_ENV] = 'report'
        if not build_environment.get('TOFU_PYTHON') and not build_environment.get('PYTHON'):
            build_environment['TOFU_PYTHON'] = sys.executable
        browser_error = _ensure_canary_browser(build_environment)
        if browser_error:
            return browser_error
        return _rebuild_frontend_until_sources_settle(
            command, build_environment, capture_output, initial_error_message)


def prepare_native_engine_artifact(operation: str, *, project: str | None = None,
                                   uncertified_override: str | None = None) -> str:
    root = Path(project or PROJECT).resolve()
    previous_project = read_dotenv_values(root / '.env')
    environment = {**previous_project, **os.environ}
    from runtime_guards import load_deployment_configuration
    if load_deployment_configuration(environment).storage_backend != 'tofudb':
        return ''
    from serverctl_pkg.native_engine import _run, reconcile_project_pin
    try:
        inherited_pin = os.environ.get('TOFUDB_EXPECTED_SHA256')
        if reconcile_project_pin(root, previous_project, environment):
            if os.environ.get('TOFUDB_EXPECTED_SHA256') == inherited_pin:
                os.environ['TOFUDB_EXPECTED_SHA256'] = environment['TOFUDB_EXPECTED_SHA256']
        command = [sys.executable, '-m', 'serverctl_pkg.native_engine', '--project', str(root)]
        if uncertified_override:
            command += ['--uncertified-engine-override', uncertified_override]
        _run(command, cwd=root, environment=environment, timeout=NATIVE_CHILD_SECONDS,
             progress='Preparing storage engine', termination_grace=15)
        updated_project = read_dotenv_values(root / '.env')
        for key in ('TOFUDB_EXPECTED_SHA256', 'TOFUDB_BIN'):
            if (key in updated_project and key in previous_project
                    and os.environ.get(key) == previous_project[key]):
                os.environ[key] = updated_project[key]
        return ''
    except KeyboardInterrupt:
        return 'Storage engine preparation cancelled; the running service has not been stopped.'
    except (OSError, RuntimeError) as exc:
        return f'{exc}\nStorage engine preparation failed; the running service has not been stopped.'


def certify_head_engine_before(operation: str) -> str:
    from serverctl_pkg.native_engine import certify_head_before_start
    try:
        certify_head_before_start(Path(PROJECT))
    except KeyboardInterrupt:
        return f'Storage engine certification cancelled before {operation}; nothing was stopped.'
    except (OSError, RuntimeError) as exc:
        return str(exc)
    return ''


def _repair_source_frontend_artifact(operation: str) -> str:
    return prepare_native_engine_artifact(operation) or prepare_source_frontend_artifact(operation)


def cmd_prepare_frontend(args: argparse.Namespace) -> int:
    from serverctl_pkg.native_engine import EnginePreparationCancelledError
    def interrupted(_signal, _frame):
        raise EnginePreparationCancelledError('Artifact preparation was cancelled.')
    previous = None
    if os.name != 'nt' and threading.current_thread() is threading.main_thread():
        previous = signal.signal(signal.SIGTERM, interrupted)
    try:
        parts = getattr(args, 'parts', 'all')
        override = getattr(args, 'uncertified_engine_override', None)
        if parts == 'storage-engine':
            error = prepare_native_engine_artifact(args.operation, uncertified_override=override)
        elif parts == 'frontend':
            error = prepare_source_frontend_artifact(args.operation)
        elif override:
            error = (prepare_native_engine_artifact(args.operation, uncertified_override=override)
                     or prepare_source_frontend_artifact(args.operation))
        else:
            error = _repair_source_frontend_artifact(args.operation)
    except (EnginePreparationCancelledError, KeyboardInterrupt):
        error = 'Artifact preparation was cancelled; the running service has not been stopped.'
    finally:
        if previous is not None:
            signal.signal(signal.SIGTERM, previous)
    if error:
        print(f'Frontend preflight failed: {error}', file=sys.stderr)
        return 1
    print('Frontend artifact is ready.')
    return 0


# ── Manager HTTP & operator-approval compat hooks (used by external tests) ───


def _request(path: str, body: dict | None = None, timeout: float = 5.0) -> dict:
    data = json.dumps(body).encode('utf-8') if body is not None else None
    request = urllib.request.Request(
        BASE_URL + path, data=data, method='POST' if body is not None else 'GET')
    if data is not None:
        request.add_header('Content-Type', 'application/json')
    try:
        with loopback_urlopen(request, timeout=timeout) as response:
            return json.loads(response.read().decode('utf-8') or '{}')
    except urllib.error.HTTPError as exc:
        try:
            payload = json.loads(exc.read().decode('utf-8') or '{}')
        except (ValueError, TypeError):
            payload = {'ok': False, 'message': str(exc)}
        payload.setdefault('httpStatus', exc.code)
        return payload
    except (OSError, ValueError, urllib.error.URLError) as exc:
        raise ManagerUnavailable(str(exc)) from exc


def _manager_health() -> dict | None:
    try:
        payload = _request('/health', timeout=1.0)
    except ManagerUnavailable:
        return None
    projects = [str(item) for item in payload.get('projects') or []]
    if payload.get('ok') and PROJECT in projects:
        return payload
    if payload.get('ok') and projects:
        raise ManagerServesAnotherProject(projects)
    return None


def ensure_manager(timeout: float = 8.0) -> dict:
    health = _manager_health()
    if health:
        if supervisor_generation_matches(health, PROJECT):
            return health
        try:
            refresh_supervisor(PROJECT, environment=os.environ, timeout=max(8.0, timeout))
        except SupervisorRefreshError as exc:
            raise ManagerUnavailable(f'cannot refresh stale lifecycle manager: {exc}') from exc
        refreshed = _manager_health()
        if refreshed and supervisor_generation_matches(refreshed, PROJECT):
            return refreshed
        raise ManagerUnavailable('lifecycle manager restarted without current generation')
    repair_error = prepare_source_frontend_artifact('manager startup')
    if repair_error:
        raise ManagerUnavailable(repair_error)
    script = os.path.join(PROJECT, 'supervisor.sh')
    env = {**os.environ, 'TOFU_SUPERVISOR_PROJECTS': PROJECT, 'TOFU_SUPERVISOR_PYTHON': sys.executable}
    try:
        subprocess.run(
            ['bash', script, 'daemon'], cwd=PROJECT, env=env,
            capture_output=True, text=True,
            timeout=max(_MANAGER_LAUNCH_TIMEOUT_FLOOR, timeout + 2.0))
    except (OSError, subprocess.SubprocessError) as exc:
        raise ManagerUnavailable(f'cannot launch manager: {exc}') from exc
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        health = _manager_health()
        if health and supervisor_generation_matches(health, PROJECT):
            return health
        time.sleep(0.2)
    raise ManagerUnavailable(f'manager did not become ready on {BASE_URL}')


def _remote_status(*, probe: bool = False) -> dict | None:
    query = urllib.parse.urlencode({'projectPath': PROJECT, 'probe': '1' if probe else '0'})
    try:
        return _request('/status?' + query, timeout=12.0 if probe else 2.0)
    except ManagerUnavailable:
        return None


def _post(action: str, **extra) -> dict:
    ensure_manager()
    timeout = LIFECYCLE_REQUEST_SECONDS if action in ('start', 'stop', 'restart') else 5.0
    return _request('/' + action, {
        'projectPath': PROJECT, 'source': extra.pop('source', 'serverctl'), **extra,
    }, timeout=timeout)


def _record_operator_pass(action: str, provenance: dict) -> str | None:
    try:
        from lib.lifecycle_approval import record_operator_pass
        return record_operator_pass(action, provenance).get('id')
    except Exception as exc:
        print(f'Warning: the {action} approval record could not be written: {exc}', file=sys.stderr)
        return None


def _operator_provenance(kind: str, **extra) -> dict:
    try:
        parent = Path(f'/proc/{os.getppid()}/cmdline').read_bytes().replace(b'\0', b' ')
        parent_command = parent.decode('utf-8', 'replace').strip()[:300]
    except OSError:
        parent_command = ''
    return {'kind': kind, 'pid': os.getpid(), 'ppid': os.getppid(),
            'user': os.environ.get('USER') or os.environ.get('LOGNAME') or '',
            'parentCommand': parent_command, **extra}


def _approve_lifecycle_if_needed(
        args: argparse.Namespace, *, action: str, prompt: str) -> bool:
    variable = next((name for name, value in (
        ('TOFU_LIFECYCLE_GATE_PASSED', action),
        ('TOFU_RESTART_GATE_PASSED', '1' if action == 'restart' else None),
    ) if value is not None and os.environ.get(name) == value), '')
    if variable:
        args.lifecycle_approval_id = _record_operator_pass(action, _operator_provenance(
            'environment-override', variable=variable, source=args.source))
        return True
    if sys.stdin.isatty():
        if args.yes:
            confirmed = True
        else:
            try:
                confirmed = input(prompt).strip().lower() in ('y', 'yes')
            except EOFError:
                confirmed = False
        if confirmed:
            try:
                terminal = os.ttyname(sys.stdin.fileno())
            except OSError:
                terminal = ''
            args.lifecycle_approval_id = _record_operator_pass(action, _operator_provenance(
                'interactive-terminal', tty=terminal, source=args.source,
                confirmation='yes-flag' if args.yes else 'typed'))
        return confirmed
    try:
        from lib.lifecycle_approval import consume_any, create_request, list_records
        ok, why, args.lifecycle_approval_id = consume_any(action)
    except Exception as exc:
        print(f'{action.capitalize()} approval check failed: {exc}', file=sys.stderr)
        return False
    if not ok:
        print(f'{action.capitalize()} requires human approval ({why}).', file=sys.stderr)
        try:
            pending = list_records(status='pending', action=action, limit=1)
            request = pending[0] if pending else create_request(
                action, origin={'source': 'serverctl', 'pid': os.getpid(), 'project_path': PROJECT})
            request_id = str(request.get('id') or '')
        except Exception as exc:
            print(f'Could not register pending approval: {exc}', file=sys.stderr)
            request_id = ''
        suffix = f' (request {request_id[:8]})' if request_id else ''
        print(f'Approve and execute the pending {action} action in the Tofu UI{suffix}. '
              'The UI runs the action; use "python serverctl.py status" to check completion. '
              'Human operators may instead run this command in their own interactive terminal.',
              file=sys.stderr)
    return ok


def _approve_restart_if_needed(args: argparse.Namespace) -> bool:
    return _approve_lifecycle_if_needed(
        args, action='restart', prompt='Restart the running Tofu server? [y/N] ')


class _StartupProgress:
    def __init__(self, *_a, **_k) -> None:
        pass

    def start(self) -> None:
        pass

    def finish(self, **_k) -> None:
        pass


def managed_start(server_args: list[str] | None = None, *, wait: float = 180.0,
                  source: str = 'python-server.py') -> int:
    """Start through the manager; used by ``bootstrap_pkg/server_entry.py``."""
    forwarded = list(server_args or [])
    if forwarded[:1] == ['--']:
        forwarded = forwarded[1:]
    server_env = _forwarded_server_env()
    option_error = _forwarded_server_options_error(forwarded, server_env)
    if option_error:
        print(f'Cannot start Tofu: {option_error}', file=sys.stderr)
        return 2
    repair_error = (certify_head_engine_before('Tofu startup')
                    or _repair_source_frontend_artifact('Tofu startup'))
    if repair_error:
        print(f'Cannot start Tofu: {repair_error}', file=sys.stderr)
        return 1
    progress = _StartupProgress()
    progress.start()
    result = _post('start', source=source, serverArgs=forwarded, serverEnv=server_env)
    if not result.get('ok'):
        progress.finish(ready=False)
        print(f"Tofu failed to start: {result.get('message') or result.get('error')}", file=sys.stderr)
        return 1
    progress.finish(ready=True)
    return 0


def cmd_restart(args: argparse.Namespace) -> int:
    """Compatibility restart entrypoint exercising certification/override hooks."""
    forwarded = list(getattr(args, 'server_args', None) or [])
    if forwarded[:1] == ['--']:
        forwarded = forwarded[1:]
    server_env = _forwarded_server_env()
    option_error = _forwarded_server_options_error(forwarded, server_env)
    if option_error:
        print(f'Cannot restart Tofu: {option_error}', file=sys.stderr)
        return 2
    reason = getattr(args, 'deploy_uncertified_engine', None)
    terminal = None
    if reason is not None:
        try:
            if sys.stdin.isatty():
                try:
                    terminal = os.ttyname(sys.stdin.fileno())
                except OSError:
                    terminal = ''
        except (AttributeError, ValueError):
            terminal = None
        if terminal is None:
            print('Cannot restart Tofu: --deploy-uncertified-engine is an operator decision and is '
                  'accepted only from an interactive terminal; nothing was changed.', file=sys.stderr)
            return 2
    current = _remote_status()
    live = bool(current and current.get('running')) or bool(read_lock_status(PROJECT).get('running'))
    if live and not _approve_restart_if_needed(args):
        return 3
    override: dict[str, object] = {}
    if reason is not None:
        from serverctl_pkg.native_engine import record_uncertified_override
        try:
            override = {'engineOverride': record_uncertified_override(
                reason, door='serverctl restart', terminal=terminal).payload()}
        except (ImportError, OSError, ValueError) as exc:
            print(f'Cannot restart Tofu: {exc}', file=sys.stderr)
            return 2
    certification_error = certify_head_engine_before('Tofu restart') if reason is None else ''
    if certification_error:
        line = (time.strftime('%Y-%m-%d %H:%M:%S') + ',000 ERROR [serverctl] '
                f'restart failed stage=storage engine certification reason={certification_error}\n')
        try:
            log_dir = Path(PROJECT) / 'logs'
            log_dir.mkdir(parents=True, exist_ok=True)
            with open(log_dir / 'server-manager.log', 'a', encoding='utf-8') as handle:
                handle.write(line)
        except OSError:
            pass
        print(f'Cannot restart Tofu: {certification_error}', file=sys.stderr)
        return 1
    frontend_error = prepare_source_frontend_artifact('Tofu restart')
    if frontend_error:
        print(f'Cannot restart Tofu: {frontend_error}', file=sys.stderr)
        return 1
    result = _post('restart', source=getattr(args, 'source', 'serverctl'),
                   serverArgs=forwarded or None, serverEnv=server_env, **override)
    if not result.get('ok'):
        print(f"Restart failed: {result.get('message') or result.get('error')}", file=sys.stderr)
        return 1
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog='serverctl.py', description='Manage Tofu via Rust `tofu ctl`')
    parser.add_argument('--version', action='version', version=_version_text())
    sub = parser.add_subparsers(dest='command', required=True)
    restart = sub.add_parser('restart', help='restart Tofu through the manager')
    restart.add_argument('-y', '--yes', action='store_true')
    restart.add_argument('--wait', type=float, default=180.0)
    restart.add_argument('--source', default='serverctl')
    restart.add_argument('--deploy-uncertified-engine', metavar='REASON')
    restart.add_argument('server_args', nargs=argparse.REMAINDER)
    restart.set_defaults(func=cmd_restart)
    prep = sub.add_parser('prepare-frontend', help='validate or repair frontend/engine artifacts')
    prep.add_argument('--operation', default='frontend preflight')
    prep.add_argument('--parts', choices=('all', 'frontend', 'storage-engine'), default='all')
    prep.add_argument('--uncertified-engine-override', metavar='JSON', help=argparse.SUPPRESS)
    prep.set_defaults(func=cmd_prepare_frontend)
    return parser


def _build_tofu_ctl_argv(binary: str, raw: list[str]) -> list[str]:
    if not raw or raw[0] in ('-h', '--help'):
        return [binary, 'ctl', '--help']
    action = raw[0]
    rest = raw[1:]
    cmd = [binary, 'ctl', '--project', PROJECT, '--check-inherited-env', action]
    wants_help = any(arg in ('-h', '--help') for arg in rest)
    if not wants_help:
        if action == 'start':
            cmd.append('--ensure')
        elif action in ('stop', 'restart'):
            cmd.extend(['--ensure', '--require-approval'])
    cmd.extend(rest)
    return cmd


def main(argv: list[str] | None = None) -> int:
    raw = list(sys.argv[1:] if argv is None else argv)
    if raw and raw[0] in _INSTANCE_ACTIONS | {'install'}:
        try:
            refuse_inherited_instance_environment()
        except InheritedInstanceEnvironment as exc:
            print(f'Refused: {exc}', file=sys.stderr)
            return 2

    if raw in (['--version'], ['-V']):
        print(_version_text())
        return 0

    if raw and raw[0] == 'prepare-frontend':
        args = build_parser().parse_args(raw)
        return int(args.func(args))

    try:
        binary = resolve_tofu_binary(PROJECT)
    except RuntimeError as exc:
        print(str(exc), file=sys.stderr)
        return 1

    cmd = _build_tofu_ctl_argv(binary, raw)
    env = _cli_passthrough_env()
    if argv is None:
        os.execve(binary, cmd, env)
    return int(subprocess.call(cmd, env=env))


if __name__ == '__main__':
    raise SystemExit(main())
