"""lib/local_serve/_process.py — Managed server lifecycle (Rust-backed policy & log I/O)."""

from __future__ import annotations

import errno
from itertools import chain
import os
import re
import signal
import socket
import subprocess
import time

from lib.http_transport import http_get
from lib.log import get_logger
from lib.proxy import register_no_proxy_url
from lib.runtime._rust_bridge import call as _rust_call
from lib.runtime.work_process_priority import work_process_argv
from lib.tools.process_environment import inherited_child_environment
from runtime_guards import pid_is_alive

from . import _env as env_mod
from . import _store as store
from ._plan import MANAGED_PORT_BASE

logger = get_logger(__name__)

__all__ = ['OOM_PATTERNS', 'allocate_port', 'start_instance', 'stop_instance',
           'status_instance', 'log_tail']

OOM_PATTERNS = tuple(
    re.compile(p, re.IGNORECASE) for p in _rust_call('local_serve.oom_pattern_strings')
)

_READY_TIMEOUT = float(os.environ.get('TOFU_LOCAL_SERVE_READY_TIMEOUT_SEC', '1200'))
_SETUP_STEP_TIMEOUT = 600
_STOP_GRACE_SEC = 10.0


def log_tail(instance_id: str, *, max_bytes: int = 4000) -> str:
    return _rust_call('local_serve.log_tail_for_instance', {
        'serve_root': env_mod.serve_root(), 'instance_id': instance_id,
        'max_bytes': int(max_bytes),
    })


def _http_get(url: str, timeout: float = 2.0) -> tuple[int, str]:
    try:
        with http_get(url, timeout=timeout, stream=True) as resp:
            resp.raise_for_status()
            return resp.status_code, resp.raw.read(65536, decode_content=True).decode('utf-8', 'replace')
    except Exception as exc:
        logger.debug('[LocalServe] readiness request failed: %s', exc, exc_info=True)
        return 0, str(exc)


def _pid_alive(pid: int | None) -> bool:
    return bool(pid) and pid_is_alive(pid)


def _try_bind_port(port: int) -> int | None:
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as cand:
            cand.bind(('127.0.0.1', port))
            return cand.getsockname()[1] if port == 0 else port
    except OSError as exc:
        if exc.errno == errno.EADDRINUSE:
            return None
        raise


def allocate_port(*, ledger_rows=None, bind_test=True) -> int | None:
    """Prefer an OS-selected loopback port; fall back across unprivileged TCP ports."""
    rows = ledger_rows if ledger_rows is not None else store.list_instances()
    plan = _rust_call('local_serve.port_plan', {'rows': rows})
    if not bind_test:
        return plan['first_free']
    blocked = set(plan['used']) | set(plan['reserved'])
    ephemeral = _try_bind_port(0)
    if ephemeral is not None and ephemeral not in blocked:
        return ephemeral
    for port in chain(range(MANAGED_PORT_BASE, 65536), range(1024, MANAGED_PORT_BASE)):
        if port not in blocked and _try_bind_port(port) is not None:
            return port
    return None


def _renew_terminal_port(record: dict) -> dict:
    rows = [row for row in store.list_instances() if row.get('id') != record['id']]
    port = allocate_port(ledger_rows=rows)
    if port is None:
        raise OSError(errno.EADDRINUSE, '本机没有可绑定的用户 TCP 端口')
    patch = _rust_call('local_serve.renew_terminal_port_patch', {'record': record, 'port': port})
    return store.update_fields(record['id'], **patch, status='installing', last_error=None)


def _apply_degrade(argv: list, env: dict, step: dict) -> tuple[list, dict]:
    res = _rust_call('local_serve.apply_degrade', {'argv': argv, 'env': env, 'step': step})
    return res['argv'], res['env']


def _log_shows_oom(text: str) -> bool:
    return bool(_rust_call('local_serve.log_shows_oom', {'text': text or ''}))


def _run_setup_steps(record: dict, log, http_get, runner) -> dict:
    ctx = {}
    for step in record.get('setup_steps') or []:
        kind = step.get('kind')
        if kind == 'write_file':
            ctx[step.get('name') or 'file'] = _rust_call('local_serve.write_setup_file', {
                'serve_root': env_mod.serve_root(), 'instance_id': record['id'],
                'content': step.get('content') or '',
            })
        elif kind == 'run':
            argv = _rust_call('local_serve.format_setup_argv', {
                'argv': step.get('argv') or [], 'ctx': ctx,
            })
            if log:
                log('初始化: %s' % ' '.join(argv))
            proc = runner(argv, capture_output=True, text=True,
                          timeout=step.get('timeout', _SETUP_STEP_TIMEOUT),
                          env={**inherited_child_environment(), **(record.get('env') or {})})
            if proc.returncode != 0:
                return _rust_call('local_serve.format_setup_error', {
                    'stderr': proc.stderr or '', 'stdout': proc.stdout or '',
                })
    return {'ok': True}


def _served_listed(record: dict, http_get) -> bool:
    status, body = http_get(record['base_url'] + '/models', 2.0)
    return bool(_rust_call('local_serve.served_listed_check', {
        'status': int(status), 'body': body or '', 'served_name': record.get('served_name') or '',
    }))


def _kill_pg(pid: int, is_alive, sleep=time.sleep) -> bool:
    try:
        os.killpg(os.getpgid(pid), signal.SIGTERM)
        deadline = time.monotonic() + _STOP_GRACE_SEC
        while time.monotonic() < deadline and is_alive():
            sleep(0.2)
        if is_alive():
            os.killpg(os.getpgid(pid), signal.SIGKILL)
        return True
    except (OSError, ProcessLookupError):
        return False


def _terminate(proc) -> None:
    _kill_pg(proc.pid, lambda: proc.poll() is None)


def start_instance(instance_id: str, *, log=None, popen=None, http_get=None,
                   runner=None, sleep=time.sleep, clock=time.monotonic,
                   ready_timeout: float | None = None) -> dict:
    """Install (if needed), spawn, await readiness, walk the OOM ladder."""
    record = store.get_instance(instance_id)
    if record is None:
        return {'ok': False, 'error': '未知实例: %s' % instance_id}
    popen, http_get, runner = popen or subprocess.Popen, http_get or _http_get, runner or subprocess.run
    ready_timeout = _READY_TIMEOUT if ready_timeout is None else ready_timeout

    def _log(msg):
        if log:
            log(msg)
        logger.info('[LocalServe] %s: %s', instance_id, msg)

    if record.get('status') in ('stopped', 'failed'):
        try:
            record = _renew_terminal_port(record)
        except (OSError, ValueError) as exc:
            return {'ok': False, **store.update_fields(instance_id, status='failed', last_error=str(exc))}
    engine = record['engine']
    store.update_fields(instance_id, status='installing', last_error=None)
    _log('检查 %s 运行环境…' % engine)
    install = env_mod.ensure_engine(engine, log=_log)
    if not install.get('ok'):
        store.update_fields(instance_id, status='failed', last_error=install.get('error'))
        return {'ok': False, **store.get_instance(instance_id)}

    argv = env_mod.resolve_launcher(engine, list(record['argv']))
    env = env_mod.launcher_env(engine, dict(record.get('env') or {}))
    register_no_proxy_url(record['base_url'])
    degrade, idx = record.get('degrade') or [], int(record.get('degrade_index') or 0)
    replayed = _rust_call('local_serve.replay_degrade', {
        'argv': argv, 'env': env, 'degrade': degrade, 'degrade_index': idx,
    })
    attempt_argv, attempt_env = replayed['argv'], replayed['env']

    while True:
        store.update_fields(instance_id, status='starting', pid=None)
        serve_root = env_mod.serve_root()
        log_path = _rust_call('local_serve.prepare_log_path', {
            'serve_root': serve_root, 'instance_id': record['id'], 'rotate': True,
        })
        _log('启动: %s' % ' '.join(attempt_argv))
        try:
            out = open(log_path, 'ab', buffering=0)
        except OSError as e:
            store.update_fields(instance_id, status='failed', last_error='无法打开日志文件: %s' % e)
            return {'ok': False, **store.get_instance(instance_id)}
        try:
            environment = {**inherited_child_environment(), **attempt_env}
            proc = popen(work_process_argv(attempt_argv, cwd=serve_root, env=environment),
                         stdout=out, stderr=subprocess.STDOUT, env=environment,
                         cwd=serve_root, start_new_session=True)
        except (OSError, subprocess.SubprocessError) as e:
            out.close()
            store.update_fields(instance_id, status='failed', last_error='进程启动失败: %s' % e)
            return {'ok': False, **store.get_instance(instance_id)}
        store.update_fields(instance_id, pid=proc.pid)

        setup_done, deadline, outcome = engine != 'ollama', clock() + ready_timeout, None
        while clock() < deadline:
            if proc.poll() is not None:
                outcome = 'dead'
                break
            if not setup_done:
                if http_get('http://%s/api/version' % attempt_env['OLLAMA_HOST'], 2.0)[0] != 200:
                    sleep(2.0)
                    continue
                step_result = _run_setup_steps(record, _log, http_get, runner)
                if not step_result['ok']:
                    outcome = 'dead'
                    _log(step_result['error'])
                    break
                setup_done = True
            if _served_listed(record, http_get):
                outcome = 'ready'
                break
            sleep(2.0)

        tail = log_tail(record['id'])
        if outcome == 'ready':
            store.update_fields(instance_id, status='running', argv=list(attempt_argv),
                                degrade_index=idx, last_error=None)
            _log('服务就绪: %s （模型 %s）' % (record['base_url'], record.get('served_name')))
            return {'ok': True, **store.get_instance(instance_id)}

        rc_val = proc.poll()
        try:
            if rc_val is None:
                _terminate(proc)
        except Exception as exc:
            logger.debug('[LocalServe] failed to terminate unsuccessful attempt: %s', exc, exc_info=True)
        decision = _rust_call('local_serve.evaluate_start_failure', {
            'tail': tail, 'outcome': outcome or 'timeout', 'rc': rc_val,
            'ready_timeout': float(ready_timeout), 'degrade': degrade,
            'degrade_index': idx, 'argv': attempt_argv, 'env': attempt_env,
        })
        if decision['action'] == 'retry':
            idx, attempt_argv, attempt_env = decision['degrade_index'], decision['argv'], decision['env']
            _log(decision['log_message'])
            store.update_fields(instance_id, degrade_index=idx)
            continue
        store.update_fields(instance_id, status='failed', pid=None, last_error=decision['error'])
        _log('启动失败: %s' % decision['error'])
        return {'ok': False, **store.get_instance(instance_id)}


def stop_instance(instance_id: str, *, sleep=time.sleep) -> dict:
    record = store.get_instance(instance_id)
    if record is None:
        return {'ok': False, 'error': '未知实例: %s' % instance_id}
    pid = record.get('pid')
    stopped = _kill_pg(pid, lambda: _pid_alive(pid), sleep) if _pid_alive(pid) else False
    store.update_fields(instance_id, status='stopped', pid=None)
    return {'ok': True, 'stopped': stopped, **(store.get_instance(instance_id) or {})}


def status_instance(instance_id: str, *, http_get=None) -> dict:
    record = store.get_instance(instance_id)
    if record is None:
        return {'ok': False, 'error': '未知实例: %s' % instance_id}
    alive = _pid_alive(record.get('pid'))
    plan = _rust_call('local_serve.status_reconcile', {'record': record, 'pid_alive': alive})
    serving = _served_listed(record, http_get or _http_get) if plan['should_probe_serving'] else False
    if plan['reconcile_stopped']:
        store.update_fields(instance_id, status='stopped', pid=None)
    return {'ok': True, **(store.get_instance(instance_id) or {}),
            'pid_alive': alive, 'serving': serving, 'log_tail': log_tail(instance_id)}
