"""Certify HEAD's storage engine in the background, ahead of the next restart."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import subprocess

from serverctl_pkg import native_engine
from serverctl_pkg._rust_bridge import call as _rust_call

IDENTITY_CACHE = 'packages/tofu-db/target/engine-certifications/precertify-identity.json'
LOG_FILE = 'logs/engine-precertify.log'

_now = lambda: _rust_call('serverctl_ep_now', {})
_log = lambda root, msg: _rust_call('serverctl_ep_log', {'root': str(root), 'pid': os.getpid(), 'message': msg})
_write_json = lambda path, doc: _rust_call('serverctl_ep_write_json', {'path': str(path), 'document': doc})
_git = lambda root, *argv: native_engine._run(['git', '-C', str(root), *argv], cwd=root, environment=dict(os.environ), timeout=native_engine.stage_seconds(30), failure_subject=f'git {argv[0]}')
_input_tree_key = lambda root, paths: _rust_call('serverctl_ep_input_tree_key', {'ls_tree_output': _git(root, 'ls-tree', '--full-tree', 'HEAD', '--', *paths)})


def _head_identity(root: Path) -> tuple[str, str, str] | None:
    commit, cache_path = _git(root, 'rev-parse', '--verify', 'HEAD').strip(), root / IDENTITY_CACHE
    cached = _rust_call('serverctl_ep_read_identity_cache', {'cache_path': str(cache_path)})
    if isinstance(cached, dict):
        try:
            if _input_tree_key(root, cached['paths']) == cached['key']:
                return None if native_engine.uncommitted_engine_inputs(root, cached['paths']) else (commit, cached['sourceSha256'], cached['contractSha256'])
        except (OSError, ValueError, KeyError, TypeError):
            pass
    paths = native_engine.engine_input_paths(root)
    if native_engine.uncommitted_engine_inputs(root, paths):
        return None
    key, source, contract = _input_tree_key(root, paths), native_engine.source_fingerprint(root), native_engine.storage_contract_sha256(root)
    _write_json(cache_path, {'paths': paths, 'key': key, 'commit': commit, 'sourceSha256': source, 'contractSha256': contract})
    return commit, source, contract


def pending_certification(root: Path) -> dict | None:
    from tofu_dotenv import read_dotenv_values
    from runtime_guards import load_deployment_configuration
    from serverctl_pkg.engine_certification import passing_record
    root = Path(root).resolve()
    env = {**read_dotenv_values(root / '.env'), **os.environ}
    if load_deployment_configuration(env).storage_backend != 'tofudb' or not (root / 'packages/tofu-db/Cargo.toml').is_file():
        return None
    dest = native_engine.managed_engine_destination(root, env)
    if not dest.is_relative_to(root / native_engine.MANAGED_ENGINE_ROOT):
        return None
    identity = _head_identity(root)
    if identity is None or identity[1] is None:
        return None
    commit, source, contract = identity
    try:
        if native_engine.build_identity(dest)['source_sha256'] == source:
            return None
    except (OSError, native_engine.EnginePreparationError):
        pass
    return None if passing_record(root, source, contract)[0] is not None else {'commit': commit, 'sourceSha256': source, 'contractSha256': contract}


def start_background(root: Path, python: str) -> dict:
    root = Path(root).resolve()
    try:
        with native_engine.certification_gate_lock(root, blocking=False) as acquired:
            if not acquired:
                return {'started': False, 'reason': 'an engine gate run is already in progress', 'status': native_engine.background_certification_status(root)}
        pending = pending_certification(root)
        if pending is None:
            return {'started': False, 'reason': "HEAD's storage engine needs no certification"}
        log = root / LOG_FILE
        log.parent.mkdir(parents=True, exist_ok=True)
        with log.open('ab') as out:
            child = subprocess.Popen([python, '-m', 'serverctl_pkg.engine_precertify', '--run', '--project', str(root)],
                                     cwd=root, stdin=subprocess.DEVNULL, stdout=out, stderr=subprocess.STDOUT, start_new_session=True)
        return {'started': True, 'reason': f"certifying HEAD's storage engine {pending['sourceSha256'][:12]}", 'pid': child.pid, 'log': str(log), **pending}
    except Exception as exc:
        reason = f'cannot start background engine certification: {type(exc).__name__}: {exc}'
        try:
            _log(root, reason)
        except OSError:
            pass
        return {'started': False, 'reason': reason}


def run(root: Path) -> int:
    from serverctl_pkg.engine_certification import passing_record
    root = Path(root).resolve()
    with native_engine.certification_gate_lock(root, blocking=False) as acquired:
        if not acquired:
            _log(root, 'another engine gate run holds the lock; nothing to do')
            return 0
        pending = pending_certification(root)
        if pending is None:
            _log(root, "HEAD's storage engine needs no certification; nothing to do")
            return 0
        status_path = root / native_engine.BACKGROUND_CERTIFICATION_STATUS
        status = {'commit': pending['commit'], 'sourceSha256': pending['sourceSha256'], 'contractSha256': pending['contractSha256'],
                  'startedAt': _now(), 'finishedAt': None, 'ok': None, 'message': 'running', 'pid': os.getpid()}
        _write_json(status_path, status)
        _log(root, f"start: certifying engine {pending['sourceSha256'][:12]} commit {pending['commit'][:12]} contract {pending['contractSha256'][:12]}")
        try:
            native_engine.certify_head_before_start(root, certify_kept_engine=True)
            rec, prob = passing_record(root, pending['sourceSha256'], pending['contractSha256'])
            ok, msg = rec is not None, rec.summary() if rec is not None else f'the gate finished but {prob}'
        except Exception as exc:
            ok, msg = False, f'{type(exc).__name__}: {exc}'
        status.update(finishedAt=_now(), ok=ok, message=msg)
        _write_json(status_path, status)
        _log(root, f'end: ok={ok} {msg}')
    return 0 if ok else 1


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument('--project', type=Path, required=True)
    p.add_argument('--run', action='store_true')
    a = p.parse_args()
    if a.run:
        return run(a.project)
    print(json.dumps({'pending': pending_certification(a.project), 'background': native_engine.background_certification_status(a.project)}, indent=2, sort_keys=True))
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
