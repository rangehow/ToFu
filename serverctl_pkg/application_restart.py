"""Fresh-code control boundary for approved application restarts."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import time

from .native_engine import _run
from .restart_budget import ARTIFACT_PREPARATION_SECONDS

RESULT_PREFIX, PREPARATION_TIMEOUT_SECONDS, DELEGATION_TIMEOUT_SECONDS = 'TOFU_RESTART_RESULT ', ARTIFACT_PREPARATION_SECONDS, 45
_MANAGED_ENGINE_ENVIRONMENT = ('TOFUDB_EXPECTED_SHA256', 'TOFUDB_BIN')
_REAL_WHICH, _REAL_RUN = shutil.which, subprocess.run


def _rcall(op: str, payload: dict):
    try:
        from serverctl_pkg._rust_bridge import call
        return call(op, payload)
    except ImportError:
        t = Path(__file__).resolve().parents[1] / 'packages/tofu-runtime-ops/target'
        cli = _REAL_WHICH('tofu-runtime-ops-cli') or next(
            (str(c) for c in (t / 'release/tofu-runtime-ops-cli', t / 'debug/tofu-runtime-ops-cli') if c.is_file() and os.access(c, os.X_OK)), None)
        if not cli:
            raise RuntimeError(f'tofu-runtime-ops-cli binary not found for {op}')
        proc = _REAL_RUN([cli, 'jsonl'], input=json.dumps({'id': 1, 'op': op, 'payload': payload}) + '\n', text=True, capture_output=True, check=False)
        if not proc.stdout.strip():
            raise RuntimeError(f'tofu-runtime-ops-cli failed for {op}: {proc.stderr.strip()}')
        resp = json.loads(proc.stdout.splitlines()[0])
        if not resp.get('ok'):
            err = resp.get('error') or {}
            raise (ValueError if err.get('type') == 'ValueError' else RuntimeError)(err.get('message', f'{op} failed'))
        return resp.get('result')


def run_application_restart_control(project_path: str, *, stage: str, reason: str = 'update', requested_at: float | None = None) -> dict:
    if stage not in ('prepare', 'prepare-storage-engine', 'delegate'):
        raise ValueError(f'Unknown application restart stage: {stage}')
    from .runtime_replica import authoritative_interpreter
    spec = _rcall('serverctl_ar_build_command', {
        'interpreter': authoritative_interpreter(), 'stage': stage, 'reason': reason, 'requested_at': requested_at,
        'now': time.time(), 'delegation_timeout': DELEGATION_TIMEOUT_SECONDS, 'preparation_timeout': PREPARATION_TIMEOUT_SECONDS})
    output = _run(spec['command'], cwd=Path(project_path).resolve(), environment=dict(os.environ), timeout=spec['timeout'],
                  progress=spec['progress'], termination_grace=40, failure_subject=spec['failure_subject'])
    parsed = _rcall('serverctl_ar_parse_receipt', {'stage': stage, 'output': output, 'current_env': dict(os.environ)})
    os.environ.update(parsed.get('env_updates') or {})
    return parsed['result']


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--stage', required=True, choices=('prepare', 'prepare-storage-engine', 'delegate'))
    p.add_argument('--reason', default='update')
    p.add_argument('--requested-at', type=float)
    p.add_argument('--deadline-at', type=float)
    args = p.parse_args(argv)
    project = str(Path.cwd().resolve())
    try:
        if args.stage == 'prepare-storage-engine':
            from lib.server.tofu_prepare import prepare_native_engine_artifact
            before = {k: os.environ.get(k) for k in _MANAGED_ENGINE_ENVIRONMENT}
            if err := prepare_native_engine_artifact('in-place restart', project=project):
                raise RuntimeError(err)
            after = {k: os.environ.get(k) for k in _MANAGED_ENGINE_ENVIRONMENT}
            result = {'ok': True, 'environmentChanges': _rcall('serverctl_ar_env_diff', {'before': before, 'after': after})}
        elif args.stage == 'prepare':
            from lib.server.tofu_prepare import prepare_source_frontend_artifact
            from .native_engine import _report_stage
            from lib.process_roles import CAPABILITY_FRONTEND, process_role_has
            if process_role_has(os.environ.get('TOFU_PROCESS_ROLE') or 'all', CAPABILITY_FRONTEND):
                _report_stage('frontend', 'Preparing frontend resources.')
                if err := prepare_source_frontend_artifact('in-app restart', capture_output=True):
                    raise RuntimeError(err)
            result = {'ok': True}
        else:
            from supervisor_protocol import request_deferred_worker_restart
            result = request_deferred_worker_restart(project, source=f'application-{args.reason}', environment=os.environ,
                                                     requested_at=args.requested_at, deadline_at=args.deadline_at)
    except (OSError, RuntimeError, ValueError) as exc:
        print(str(exc), file=sys.stderr, flush=True)
        return 1
    print(RESULT_PREFIX + json.dumps(result), flush=True)
    return 0


if __name__ == '__main__':
    if os.name != 'nt':
        signal.signal(signal.SIGTERM, lambda *_: (_ for _ in ()).throw(RuntimeError('Application restart control was cancelled.')))
    raise SystemExit(main())
