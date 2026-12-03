"""Certification tasks that must import the checkout under test, run as child interpreters.

Usage: checkout_tasks.py build <checkout> <build-root> <out.json>
       checkout_tasks.py lane <checkout> <engine> <junit.xml> <workers> <pytest args...>
"""
from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

_CERTIFYING_ROOT = Path(__file__).resolve().parents[2]
_OPS_BRIDGE = None

COMPANION_RUST_BINARIES: tuple[dict, ...] = (
    {'crate_rel': 'packages/tofu-sql-authority', 'bin_name': 'tofu-sql-authority', 'extra_inputs': (
        'contracts/sql_authority_schema_v1.json', 'contracts/storage_operations_v1.json',
        'contracts/resource_policy_v1.json', 'contracts/paper_build_v1.schema.json',
        'contracts/automation_storage_v1.schema.json', 'contracts/automation_v1.schema.json',
        'contracts/automation_actions_v1.json', 'contracts/tool_result_query_v1.json',
    )},
    {'crate_rel': 'packages/tofu-agent-core', 'bin_name': 'tofu-agent-core-cli', 'extra_inputs': ('contracts/events_v1.json',)},
)


def _call(op: str, payload: dict):
    global _OPS_BRIDGE
    if _OPS_BRIDGE is None:
        bridge_path = _CERTIFYING_ROOT / 'tofu_db' / '_ops_rust_bridge.py'
        existing = sys.modules.get('tofu_db._ops_rust_bridge')
        if existing is not None and getattr(existing, '__file__', None) and Path(existing.__file__).resolve() == bridge_path:
            _OPS_BRIDGE = existing
        else:
            spec = importlib.util.spec_from_file_location('_certifying_ops_rust_bridge', bridge_path)
            assert spec is not None and spec.loader is not None
            mod = importlib.util.module_from_spec(spec)
            sys.modules[spec.name] = mod
            spec.loader.exec_module(mod)
            _OPS_BRIDGE = mod
    return _OPS_BRIDGE.call(f'scripts.engine_certification.{op}', payload)


def _exe_name(bin_name: str) -> str: return f'{bin_name}.exe' if os.name == 'nt' else bin_name
def companion_source_fingerprint(checkout: Path, spec: dict) -> str: return _call('companion_source_fingerprint', {'checkout': str(checkout), 'spec': spec})
def _stage_executable(source: Path, destination: Path) -> None: _call('stage_executable', {'source': str(source), 'destination': str(destination)})


def _import_from(checkout: Path, name: str):
    sys.path.insert(0, str(checkout))
    module = __import__(name, fromlist=['_'])
    if not Path(module.__file__).resolve().is_relative_to(checkout):
        raise SystemExit(f'{name} did not load from {checkout}: {module.__file__}')
    return module


def _resolve_cargo_for_companion(engines, environment: dict) -> tuple[str, dict]:
    resolver = getattr(engines, 'resolve_cargo_source', None)
    if resolver is not None:
        resolution = resolver(environment, root=None)
        if resolution.cargo:
            build_env = {**environment, 'PATH': resolution.environment['PATH']}
            for key in ('CARGO_HOME', 'RUSTUP_HOME'):
                if key in resolution.environment:
                    build_env[key] = resolution.environment[key]
                else:
                    build_env.pop(key, None)
            return resolution.cargo, build_env
    cargo = shutil.which('cargo', path=environment.get('PATH'))
    if not cargo:
        raise RuntimeError('Cargo not found while building certification companion binary')
    return cargo, dict(environment)


def ensure_companion_binaries(checkout: Path, build_root: Path, environment: dict, engines,
                              specs: tuple[dict, ...] = COMPANION_RUST_BINARIES) -> dict[str, dict]:
    staged_report: dict[str, dict] = {}
    for spec in specs:
        exe = _exe_name(spec['bin_name'])
        plan = _call('plan_companion', {'checkout': str(checkout), 'build_root': str(build_root), 'spec': spec, 'exe': exe})
        if plan['skip']:
            continue
        with engines._prepare_lock(Path(plan['cache_dir']) / '.build.lock'):
            cached = _call('try_stage_cached_companion', {'cached_artifact': plan['cached_artifact'], 'checkout_target': plan['checkout_target'], 'fingerprint': plan['fingerprint']})
            if cached['hit']:
                staged_report[plan['bin_name']] = cached['report']
                continue
            cargo, build_env = _resolve_cargo_for_companion(engines, environment)
            build_env['CARGO_TARGET_DIR'] = plan['target_dir']
            subprocess.run([cargo, 'build', '--release', '--locked', '--manifest-path', plan['manifest'], '--bin', plan['bin_name']],
                           cwd=plan['crate_dir'], env=build_env, check=True)
            staged_report[plan['bin_name']] = _call('finalize_companion_build', {
                'built': str(Path(plan['target_dir']) / 'release' / exe), 'cached_artifact': plan['cached_artifact'],
                'checkout_target': plan['checkout_target'], 'fingerprint': plan['fingerprint'],
            })
    return staged_report


def build(checkout: Path, build_root: Path, out: Path) -> int:
    engines = _import_from(checkout, 'serverctl_pkg.native_engine')
    environment = {k: v for k, v in os.environ.items() if k not in ('TOFUDB_BIN', 'TOFUDB_EXPECTED_SHA256')}
    build_root.mkdir(parents=True, exist_ok=True)
    started = time.monotonic()
    with engines._preparation_budget(engines.PREPARATION_TOTAL_TIMEOUT_SECONDS):
        with engines._prepare_lock(build_root / '.build.lock'):
            built = engines._build(checkout, build_root, environment, build_root=build_root)
            binary = Path(_call('stage_candidate_artifacts', {'built': str(built), 'candidate_dir': str(out.parent / 'candidate')}))
        companions = ensure_companion_binaries(checkout, build_root, environment, engines)
    out.write_text(json.dumps({
        'binary': str(binary), 'compile_seconds': round(time.monotonic() - started, 1),
        'build_info': engines.build_identity(binary), 'source_sha256': engines.source_fingerprint(checkout),
        'companions': companions}, indent=1))
    return 0


def lane(checkout: Path, engine: str, junit: str, workers: str, pytest_args: list[str]) -> int:
    for name in ('TOFU_TEST_TOFUDB_BIN', 'TOFU_PERSONAL_STORAGE_BACKEND'):
        os.environ.pop(name, None)
    os.environ['TOFU_PERSONAL_STORAGE_BACKEND'] = 'tofudb'
    os.environ['TOFU_TEST_TOFUDB_BIN'] = engine
    landing = _import_from(checkout, 'lib.project_mod.landing_verification')
    environment = landing._test_environment()
    if engine:
        environment['TOFU_TEST_TOFUDB_BIN'] = engine
    environment['PYTHONPATH'] = str(checkout)
    argv = _call('build_lane_argv', {'checkout': str(checkout), 'junit': junit, 'workers': workers, 'pytest_args': list(pytest_args)})
    return subprocess.call(argv, cwd=str(checkout), env=environment, start_new_session=True)


if __name__ == '__main__':
    task, checkout, *rest = sys.argv[1:]
    if task == 'build':
        raise SystemExit(build(Path(checkout).resolve(), Path(rest[0]), Path(rest[1])))
    raise SystemExit(lane(Path(checkout).resolve(), rest[0], rest[1], rest[2], rest[3:]))
