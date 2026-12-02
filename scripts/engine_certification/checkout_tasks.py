"""Certification tasks that must import the checkout under test, run as child interpreters.

  build  compile the checkout's engine exactly as restart preparation does
         (its own ``native_engine._build``: same Cargo command, release
         profile and snapshot sync) into a persistent private build root, and
         ensure required companion Rust binaries (``tofu-sql-authority`` for
         ``ff-native`` SQLite tests and ``tofu-agent-core-cli`` for ``load``)
         are compiled/cached by source fingerprint and staged into the
         checkout's expected ``packages/<crate>/target/release/`` paths
  lane   run pytest in the canonical landing-verification environment
         (the checkout's ``landing_verification._test_environment``) with the
         native backend pinned to one engine binary

Ported from GATE-PUBLISH-CARRY's build_engine.py and runlane.py.
Usage: checkout_tasks.py build <checkout> <build-root> <out.json>
       checkout_tasks.py lane <checkout> <engine> <junit.xml> <workers> <pytest args...>
"""
from __future__ import annotations

import hashlib
import json
import os
import shutil
from pathlib import Path
import subprocess
import sys
import time


COMPANION_RUST_BINARIES: tuple[dict, ...] = (
    {
        'crate_rel': 'packages/tofu-sql-authority',
        'bin_name': 'tofu-sql-authority',
        'extra_inputs': (
            'contracts/sql_authority_schema_v1.json',
            'contracts/storage_operations_v1.json',
            'contracts/resource_policy_v1.json',
            'contracts/paper_build_v1.schema.json',
            'contracts/automation_storage_v1.schema.json',
            'contracts/automation_v1.schema.json',
            'contracts/automation_actions_v1.json',
            'contracts/tool_result_query_v1.json',
        ),
    },
    {
        'crate_rel': 'packages/tofu-agent-core',
        'bin_name': 'tofu-agent-core-cli',
        'extra_inputs': (
            'contracts/events_v1.json',
        ),
    },
)


def _exe_name(bin_name: str) -> str:
    return f'{bin_name}.exe' if os.name == 'nt' else bin_name


def _import_from(checkout: Path, name: str):
    sys.path.insert(0, str(checkout))
    module = __import__(name, fromlist=['_'])
    if not Path(module.__file__).resolve().is_relative_to(checkout):
        raise SystemExit(f'{name} did not load from {checkout}: {module.__file__}')
    return module


def companion_source_fingerprint(checkout: Path, spec: dict) -> str:
    """Deterministic SHA-256 over a companion crate's Rust sources and contract inputs."""
    crate_dir = checkout / spec['crate_rel']
    files: list[tuple[str, Path]] = []
    for name in ('Cargo.toml', 'Cargo.lock', 'build.rs'):
        candidate = crate_dir / name
        if candidate.is_file():
            files.append((f"{spec['crate_rel']}/{name}", candidate))
    src_dir = crate_dir / 'src'
    if src_dir.is_dir():
        for path in sorted(src_dir.rglob('*')):
            if path.is_file():
                rel = path.relative_to(checkout).as_posix()
                files.append((rel, path))
    for rel in spec.get('extra_inputs', ()):
        candidate = checkout / rel
        if candidate.is_file():
            files.append((rel, candidate))
    files.sort(key=lambda item: item[0])
    digest = hashlib.sha256()
    digest.update(b'tofu-cert-companion-v1\0')
    digest.update(spec['bin_name'].encode('utf-8') + b'\0')
    for rel, path in files:
        data = path.read_bytes()
        digest.update(rel.encode('utf-8') + b'\0')
        digest.update(len(data).to_bytes(8, 'little'))
        digest.update(data)
    return digest.hexdigest()


def _stage_executable(source: Path, destination: Path) -> None:
    destination.parent.mkdir(parents=True, exist_ok=True)
    temporary = destination.parent / f'.{destination.name}.{os.getpid()}.tmp'
    try:
        shutil.copy2(source, temporary)
        temporary.chmod(0o755)
        os.replace(temporary, destination)
    except BaseException:
        try:
            temporary.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def _resolve_cargo_for_companion(engines, environment: dict) -> tuple[str, dict]:
    resolver = getattr(engines, 'resolve_cargo_source', None)
    if resolver is not None:
        resolution = resolver(environment, root=None)
        if resolution.cargo:
            build_env = dict(environment)
            build_env['PATH'] = resolution.environment['PATH']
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


def ensure_companion_binaries(
    checkout: Path,
    build_root: Path,
    environment: dict,
    engines,
    specs: tuple[dict, ...] = COMPANION_RUST_BINARIES,
) -> dict[str, dict]:
    """Ensure companion Rust binaries exist in the checkout's expected release target paths.

    Artifacts are cached under ``build_root/companions/<bin>/artifacts/<source_sha256>/``
    and reused whenever the crate + contract source fingerprint matches. Historical
    checkouts that lack a companion crate's ``Cargo.toml`` are skipped cleanly.
    """
    staged_report: dict[str, dict] = {}
    for spec in specs:
        crate_dir = checkout / spec['crate_rel']
        manifest = crate_dir / 'Cargo.toml'
        if not manifest.is_file():
            continue
        bin_name = spec['bin_name']
        exe = _exe_name(bin_name)
        fingerprint = companion_source_fingerprint(checkout, spec)
        cache_dir = build_root / 'companions' / bin_name
        cache_dir.mkdir(parents=True, exist_ok=True)
        cached_artifact = cache_dir / 'artifacts' / fingerprint / exe
        checkout_target = crate_dir / 'target' / 'release' / exe

        with engines._prepare_lock(cache_dir / '.build.lock'):
            if cached_artifact.is_file() and os.access(cached_artifact, os.X_OK):
                _stage_executable(cached_artifact, checkout_target)
                staged_report[bin_name] = {
                    'binary': str(checkout_target),
                    'source_sha256': fingerprint,
                    'cached': True,
                }
                continue
            cargo, build_env = _resolve_cargo_for_companion(engines, environment)
            target_dir = cache_dir / 'target'
            build_env['CARGO_TARGET_DIR'] = str(target_dir)
            command = [
                cargo,
                'build',
                '--release',
                '--locked',
                '--manifest-path',
                str(manifest),
                '--bin',
                bin_name,
            ]
            subprocess.run(command, cwd=str(crate_dir), env=build_env, check=True)
            built = target_dir / 'release' / exe
            if not (built.is_file() and os.access(built, os.X_OK)):
                raise RuntimeError(f'companion build did not produce executable {built}')
            _stage_executable(built, cached_artifact)
            _stage_executable(cached_artifact, checkout_target)
            staged_report[bin_name] = {
                'binary': str(checkout_target),
                'source_sha256': fingerprint,
                'cached': False,
            }
    return staged_report


def build(checkout: Path, build_root: Path, out: Path) -> int:
    engines = _import_from(checkout, 'serverctl_pkg.native_engine')
    environment = {key: value for key, value in os.environ.items()
                   if key not in ('TOFUDB_BIN', 'TOFUDB_EXPECTED_SHA256')}
    build_root.mkdir(parents=True, exist_ok=True)
    started = time.monotonic()
    with engines._preparation_budget(engines.PREPARATION_TOTAL_TIMEOUT_SECONDS):
        # Cargo locks its target, but snapshot synchronization precedes Cargo.
        # Protect both, then detach the candidate before another run can rebuild it.
        with engines._prepare_lock(build_root / '.build.lock'):
            built = engines._build(checkout, build_root, environment, build_root=build_root)
            candidate = out.parent / 'candidate'
            candidate.mkdir()
            binary = candidate / built.name
            shutil.copy2(built, binary)
            for library in ('libtofu_db.so', 'libtofu_db.dylib', 'tofu_db.dll'):
                if (built.parent / library).is_file():
                    shutil.copy2(built.parent / library, candidate / library)
        companions = ensure_companion_binaries(checkout, build_root, environment, engines)
    out.write_text(json.dumps({
        'binary': str(binary), 'compile_seconds': round(time.monotonic() - started, 1),
        'build_info': engines.build_identity(binary),
        'source_sha256': engines.source_fingerprint(checkout),
        'companions': companions}, indent=1))
    return 0


def lane(checkout: Path, engine: str, junit: str, workers: str, pytest_args: list[str]) -> int:
    for name in ('TOFU_TEST_TOFUDB_BIN', 'TOFU_PERSONAL_STORAGE_BACKEND'):
        os.environ.pop(name, None)
    os.environ['TOFU_PERSONAL_STORAGE_BACKEND'] = 'tofudb'
    os.environ['TOFU_TEST_TOFUDB_BIN'] = engine
    landing = _import_from(checkout, 'lib.project_mod.landing_verification')
    environment = landing._test_environment()
    # This argument is the gate's candidate, not an inherited launcher value.
    # Add it only after sanitization so pytest can source-match and pin it.
    if engine:
        environment['TOFU_TEST_TOFUDB_BIN'] = engine
    environment['PYTHONPATH'] = str(checkout)
    argv = [str(checkout / '.venv/bin/python3'), '-m', 'pytest', '-p', 'no:cacheprovider', '-rfEs',
            '--continue-on-collection-errors', f'--junitxml={junit}']
    if workers != '0':
        argv += ['-n', workers]
    return subprocess.call([*argv, *pytest_args], cwd=str(checkout), env=environment,
                           start_new_session=True)


if __name__ == '__main__':
    task, checkout, *rest = sys.argv[1:]
    if task == 'build':
        raise SystemExit(build(Path(checkout).resolve(), Path(rest[0]), Path(rest[1])))
    raise SystemExit(lane(Path(checkout).resolve(), rest[0], rest[1], rest[2], rest[3:]))
