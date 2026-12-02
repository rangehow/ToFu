"""lib/local_serve/_env.py — Isolated per-engine installation (Rust-backed policy & layout)."""

from __future__ import annotations

import os
import shutil
import subprocess
import tarfile
import zipfile

from lib.http_transport import http_get
from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call
from lib.runtime.runtime_paths import data_root

from ._plan import ENGINE_SPECS

logger = get_logger(__name__)

__all__ = ['check_disk_budget', 'engine_status', 'ensure_engine',
           'resolve_launcher', 'serve_root']

_DOWNLOAD_TIMEOUT = 1800
_UV_INSTALL_TIMEOUT = 600
_ENGINE_INSTALL_TIMEOUT = 5400


def _env_err(kind: str, engine: str = '', detail: str = '') -> dict:
    return _rust_call('local_serve.env_format_error', {
        'kind': kind, 'engine': engine, 'detail': detail,
    })


def serve_root() -> str:
    root = os.path.join(data_root(), 'local_serve')
    os.makedirs(root, exist_ok=True)
    return root


def check_disk_budget(engine: str, *, disk_free: int | None = None) -> dict:
    """Compatibility entry point for disk diagnostics, never install admission."""
    probe_error = None
    if disk_free is None and engine in ENGINE_SPECS:
        try:
            disk_free = shutil.disk_usage(serve_root()).free
        except OSError as exc:
            probe_error = str(exc)
    return _rust_call('local_serve.env_check_disk_budget', {
        'engine': engine, 'disk_free': disk_free, 'disk_probe_error': probe_error,
    })


def _fetch(url: str, dest: str, timeout: int = _DOWNLOAD_TIMEOUT) -> None:
    """Stream one URL in bounded chunks; propagate actual network and I/O failures."""
    with http_get(url, headers={'User-Agent': 'tofu-local-serve'},
                  timeout=timeout, stream=True) as resp, open(dest, 'wb') as out:
        resp.raise_for_status()
        while chunk := resp.raw.read(1 << 20, decode_content=True):
            out.write(chunk)


def _fetch_json(url: str, timeout: int = 30) -> dict:
    with http_get(url, headers={'User-Agent': 'tofu-local-serve'}, timeout=timeout) as resp:
        resp.raise_for_status()
        return resp.json()


def _ensure_uv(runner) -> str | None:
    plan = _rust_call('local_serve.env_uv_bootstrap_plan', {
        'serve_root': serve_root(), 'which_uv': shutil.which('uv'),
    })
    if plan['ready']:
        return plan['uv']
    try:
        for cmd in (plan['venv_cmd'], plan['pip_cmd']):
            runner(cmd, check=True, capture_output=True, text=True, timeout=_UV_INSTALL_TIMEOUT)
    except (OSError, subprocess.SubprocessError) as e:
        logger.warning('[LocalServe] uv bootstrap failed: %s', e)
        return None
    return plan['candidate'] if os.path.isfile(plan['candidate']) else None


def _install_uv_env(engine: str, runner, log) -> dict:
    uv = _ensure_uv(runner)
    if not uv:
        return _env_err('uv_missing', engine)
    plan = _rust_call('local_serve.env_uv_install_plan', {
        'engine': engine, 'uv': uv, 'serve_root': serve_root(),
    })
    if not plan.get('ok'):
        return plan
    if plan['needs_venv']:
        proc = runner(plan['venv_cmd'], capture_output=True, text=True, timeout=_UV_INSTALL_TIMEOUT)
        if proc.returncode != 0:
            return _env_err('venv_failed', engine, proc.stderr or '')
    if log:
        log('运行: %s' % ' '.join(plan['pip_cmd']))
    proc = runner(plan['pip_cmd'], capture_output=True, text=True, timeout=_ENGINE_INSTALL_TIMEOUT)
    if proc.returncode != 0:
        return _env_err('pip_failed', engine, proc.stderr or '')
    return {'ok': True, 'env_dir': plan['env_dir']}


def _install_ollama(runner, fetcher, log) -> dict:
    plan = _rust_call('local_serve.env_ollama_install_plan', {
        'serve_root': serve_root(), 'which_ollama': shutil.which('ollama'),
    })
    if plan['action'] == 'system':
        return plan['result']
    if plan['needs_download']:
        if log:
            log('下载 Ollama 官方压缩包…')
        fetcher(plan['url'], plan['tarball'])
        with tarfile.open(plan['tarball'], 'r:gz') as tf:
            tf.extractall(plan['env_dir'], filter='data')
        os.unlink(plan['tarball'])
    return _rust_call('local_serve.env_finalize_binary', {
        'engine': 'ollama', 'env_dir': plan['env_dir'], 'binary': plan['binary'],
    })


def _find_llama_server(env_dir: str) -> str | None:
    return _rust_call('local_serve.env_find_llama_server', {'env_dir': env_dir})


def _install_llamacpp(runner, fetcher, log) -> dict:
    plan = _rust_call('local_serve.env_llamacpp_install_plan', {
        'serve_root': serve_root(), 'which_llama_server': shutil.which('llama-server'),
    })
    if plan['needs_download']:
        if log:
            log('查询 llama.cpp 最新发布…')
        try:
            meta = _fetch_json(plan['latest_api'])
        except Exception as exc:
            logger.debug('[LocalServe] llama.cpp release lookup failed: %s', exc, exc_info=True)
            return _env_err('llamacpp_lookup', 'llamacpp', str(exc))
        asset = _rust_call('local_serve.env_select_llamacpp_asset', {'meta': meta})
        if not asset.get('ok'):
            return asset
        if log:
            log('下载 %s …' % asset['filename'])
        fetcher(asset['url'], plan['zip_path'])
        with zipfile.ZipFile(plan['zip_path']) as zf:
            zf.extractall(plan['env_dir'])
        os.unlink(plan['zip_path'])
    return _rust_call('local_serve.env_finalize_binary', {
        'engine': 'llamacpp', 'env_dir': plan['env_dir'], 'binary': plan['binary'],
    })


def engine_status(engine: str) -> dict:
    """``{installed, binary}`` without touching the network."""
    return _rust_call('local_serve.env_engine_status', {
        'engine': engine, 'serve_root': serve_root(),
        'which_ollama': shutil.which('ollama'),
        'which_llama_server': shutil.which('llama-server'),
    })


def ensure_engine(engine: str, *, log=None, runner=None, fetcher=None) -> dict:
    """Install *engine* when absent; returns ``{ok, error?, ...}``."""
    if engine not in ENGINE_SPECS:
        return _env_err('unknown_engine', engine)
    status = engine_status(engine)
    if status.get('installed'):
        return {'ok': True, 'installed': False, 'binary': status['binary'],
                'system': status.get('system', False)}
    runner, fetcher = runner or subprocess.run, fetcher or _fetch
    try:
        if engine in ('vllm', 'sglang'):
            result = _install_uv_env(engine, runner, log)
        elif engine == 'ollama':
            result = _install_ollama(runner, fetcher, log)
        else:
            result = _install_llamacpp(runner, fetcher, log)
    except (OSError, subprocess.SubprocessError, RuntimeError) as e:
        logger.warning('[LocalServe] install of %s failed: %s', engine, e)
        return _env_err('install_exc', engine, str(e))
    if not result.get('ok'):
        return result
    status = engine_status(engine)
    if not status.get('installed'):
        return _env_err('missing_binary', engine)
    return {**result, 'installed': True, 'binary': status['binary'],
            'system': result.get('system', status.get('system', False))}


def resolve_launcher(engine: str, argv: list) -> list:
    return _rust_call('local_serve.env_resolve_launcher', {
        'binary': engine_status(engine).get('binary'), 'argv': list(argv),
    })


def launcher_env(engine: str, base_env: dict) -> dict:
    status = engine_status(engine) if engine == 'llamacpp' else {}
    return _rust_call('local_serve.env_launcher_env', {
        'engine': engine, 'base_env': dict(base_env), 'status': status,
    })
