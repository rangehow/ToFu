#!/usr/bin/env python3
"""Unified offline status, build, verification, and explicit install tool for Tofu's native Python extensions.

Authority: docs/MONOREPO.md ("Owned artifacts" and "Workspace and verification")
and .github/workflows/native-python-extensions.yml.

This script owns the single registry of all ten native Python extension crates
(`tofu-memory`, `tofu-conversation-sync`, `tofu-model-routing`, `tofu-llm-dispatch`,
`tofu-scheduler`, `tofu-turn-lifecycle`, `tofu-event-log`, `tofu-repo-kernel`,
`tofu-search`, `tofu-storage-client`). It reports whether the active interpreter runs native code or
falls back to Python, compiles offline into an isolated output directory via
Cargo or maturin/uv without mutating `.venv`, verifies staged imports and
dual-path bindings, and installs into a target site-packages directory only when
`--install-into` is explicitly supplied.
"""

from __future__ import annotations

import argparse
from dataclasses import asdict, dataclass
import hashlib
import importlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import tomllib
import zipfile


ROOT = Path(__file__).resolve().parents[1]
if __name__ == '__main__' and not __package__:
    sys.path.insert(0, str(ROOT))

MANIFEST_FILENAME = 'native_extensions_manifest.json'
MANIFEST_FORMAT = 'tofu.native-python-extensions/v1'
CARGO_BUILD_TIMEOUT_SECONDS = 1800
VERIFY_TIMEOUT_SECONDS = 120
PARITY_TIMEOUT_SECONDS = 600


@dataclass(frozen=True)
class ExtensionSpec:
    """Authoritative declaration for one native Python extension crate."""

    name: str
    kind: str  # 'pyo3_module' | 'pyo3_subpackage' | 'ctypes_package'
    package_dir: str
    cargo_manifest: str
    cargo_lib_name: str
    import_name: str
    abi3: bool
    cargo_features: tuple[str, ...]
    dual_path_modules: tuple[str, ...]
    parity_tests: tuple[str, ...]
    binding_probe_module: str | None = None


NATIVE_EXTENSIONS: tuple[ExtensionSpec, ...] = (
    ExtensionSpec(
        name='tofu-memory',
        kind='pyo3_module',
        package_dir='packages/tofu-memory',
        cargo_manifest='packages/tofu-memory/Cargo.toml',
        cargo_lib_name='tofu_memory',
        import_name='tofu_memory',
        abi3=True,
        cargo_features=('python',),
        dual_path_modules=(
            'lib/memory/relevance/_score.py',
            'lib/memory/relevance/_search.py',
            'lib/memory/relevance/_tokenize.py',
        ),
        parity_tests=(
            'tests/memory/test_relevance_native_parity.py',
        ),
        binding_probe_module='lib.memory.relevance._tokenize',
    ),
    ExtensionSpec(
        name='tofu-conversation-sync',
        kind='pyo3_module',
        package_dir='packages/tofu-conversation-sync',
        cargo_manifest='packages/tofu-conversation-sync/Cargo.toml',
        cargo_lib_name='tofu_conversation_sync',
        import_name='tofu_conversation_sync',
        abi3=True,
        cargo_features=('python',),
        dual_path_modules=(
            'lib/conversation_sync/attempt_identity.py',
            'lib/conversation_sync/cursor.py',
            'lib/conversation_sync/execution_identity.py',
            'lib/conversation_sync/settings_policy.py',
            'lib/conversation_sync/settled_rows.py',
            'lib/conversation_sync/turn_images.py',
            'lib/conversation_sync/worker_control.py',
        ),
        parity_tests=(
            'tests/conversation_sync/test_attempt_identity_native_parity.py',
            'tests/conversation_sync/test_cursor_native_parity.py',
            'tests/conversation_sync/test_derived_rows_native_parity.py',
            'tests/conversation_sync/test_execution_identity_native_parity.py',
            'tests/conversation_sync/test_settings_policy_native_parity.py',
            'tests/conversation_sync/test_turn_images_native_parity.py',
            'tests/conversation_sync/test_worker_control_native_parity.py',
        ),
        binding_probe_module='lib.conversation_sync.cursor',
    ),
    ExtensionSpec(
        name='tofu-model-routing',
        kind='pyo3_module',
        package_dir='packages/tofu-model-routing',
        cargo_manifest='packages/tofu-model-routing/Cargo.toml',
        cargo_lib_name='tofu_model_routing',
        import_name='tofu_model_routing',
        abi3=True,
        cargo_features=('python',),
        dual_path_modules=(
            'lib/model_routing/authorization_diff.py',
            'lib/model_routing/candidate_compiler.py',
            'lib/model_routing/display_names.py',
            'lib/model_routing/offering_metadata.py',
            'lib/model_routing/subscription_accounts.py',
            'lib/model_routing/wire_grants.py',
            'lib/oauth/subscriptions.py',
        ),
        parity_tests=(
            'tests/model_routing/test_authorization_diff_native_parity.py',
            'tests/model_routing/test_candidate_helpers_native_parity.py',
            'tests/model_routing/test_candidate_traversal_native_parity.py',
            'tests/model_routing/test_credential_authorization_native_parity.py',
            'tests/model_routing/test_display_names_native_parity.py',
            'tests/model_routing/test_model_routing_native_parity.py',
        ),
        binding_probe_module='lib.model_routing.wire_grants',
    ),
    ExtensionSpec(
        name='tofu-llm-dispatch',
        kind='pyo3_module',
        package_dir='packages/tofu-llm-dispatch',
        cargo_manifest='packages/tofu-llm-dispatch/Cargo.toml',
        cargo_lib_name='tofu_llm_dispatch',
        import_name='tofu_llm_dispatch',
        abi3=True,
        cargo_features=('python',),
        dual_path_modules=(
            'lib/llm_dispatch/discovery/_url.py',
            'lib/model_routing/serving_locality.py',
        ),
        parity_tests=(
            'tests/llm_dispatch/test_url_native_parity.py',
        ),
        binding_probe_module='lib.llm_dispatch.discovery._url',
    ),
    ExtensionSpec(
        name='tofu-scheduler',
        kind='pyo3_module',
        package_dir='packages/tofu-scheduler',
        cargo_manifest='packages/tofu-scheduler/Cargo.toml',
        cargo_lib_name='tofu_scheduler',
        import_name='tofu_scheduler',
        abi3=True,
        cargo_features=('python',),
        dual_path_modules=(
            'lib/router/proactive/digest.py',
            'lib/router/watchdog/review.py',
            'lib/scheduler/_shared.py',
            'lib/scheduler/authority.py',
            'lib/scheduler/calendar.py',
            'lib/scheduler/cron.py',
            'lib/scheduler/manager.py',
            'lib/scheduler/proactive.py',
            'lib/scheduler/project_wake.py',
        ),
        parity_tests=(
            'tests/scheduler/test_calendar_native_parity.py',
            'tests/scheduler/test_claim_queue_native_parity.py',
            'tests/scheduler/test_code_task_executor_native_parity.py',
            'tests/scheduler/test_cron_native_parity.py',
            'tests/scheduler/test_digest_flow_native_parity.py',
            'tests/scheduler/test_execution_helpers_native_parity.py',
            'tests/scheduler/test_manager_helpers_native_parity.py',
            'tests/scheduler/test_pending_reruns_native_parity.py',
            'tests/scheduler/test_proactive_dispatch_native_parity.py',
            'tests/scheduler/test_proactive_requests_native_parity.py',
            'tests/scheduler/test_project_wake_flow_native_parity.py',
            'tests/scheduler/test_prompt_proactive_state_native_parity.py',
            'tests/scheduler/test_reconcile_native_parity.py',
            'tests/scheduler/test_run_and_record_native_parity.py',
            'tests/scheduler/test_scheduler_authority_native_parity.py',
            'tests/scheduler/test_scheduler_handlers_native_parity.py',
            'tests/scheduler/test_service_dispatch_native_parity.py',
            'tests/scheduler/test_single_flight_loop_native_parity.py',
            'tests/scheduler/test_system_results_native_parity.py',
            'tests/scheduler/test_thread_registry_native_parity.py',
            'tests/scheduler/test_watchdog_review_flow_native_parity.py',
        ),
        binding_probe_module='lib.scheduler.cron',
    ),
    ExtensionSpec(
        name='tofu-turn-lifecycle',
        kind='pyo3_module',
        package_dir='packages/tofu-turn-lifecycle',
        cargo_manifest='packages/tofu-turn-lifecycle/Cargo.toml',
        cargo_lib_name='tofu_turn_lifecycle',
        import_name='tofu_turn_lifecycle',
        abi3=True,
        cargo_features=('python',),
        dual_path_modules=(
            'lib/conversation_sync/file_change_policy.py',
            'lib/turn_lifecycle.py',
        ),
        parity_tests=(
            'tests/turn_lifecycle/test_batch_durable_loop_native_parity.py',
            'tests/turn_lifecycle/test_batch_entry_prep_native_parity.py',
            'tests/turn_lifecycle/test_batch_progress_native_parity.py',
            'tests/turn_lifecycle/test_chunk_state_machine_native_parity.py',
            'tests/turn_lifecycle/test_derive_history_rows_native_parity.py',
            'tests/turn_lifecycle/test_file_changes_native_parity.py',
            'tests/turn_lifecycle/test_frame_failure_native_parity.py',
            'tests/turn_lifecycle/test_frame_projection_native_parity.py',
            'tests/turn_lifecycle/test_projection_helpers_native_parity.py',
            'tests/turn_lifecycle/test_projection_payload_native_parity.py',
            'tests/turn_lifecycle/test_row_folds_native_parity.py',
            'tests/turn_lifecycle/test_steer_records_native_parity.py',
            'tests/turn_lifecycle/test_task_projection_native_parity.py',
            'tests/turn_lifecycle/test_turn_projection_state_native_parity.py',
        ),
        binding_probe_module='lib.conversation_sync.file_change_policy',
    ),
    ExtensionSpec(
        name='tofu-event-log',
        kind='pyo3_module',
        package_dir='packages/tofu-event-log',
        cargo_manifest='packages/tofu-event-log/Cargo.toml',
        cargo_lib_name='tofu_event_log',
        import_name='tofu_event_log',
        abi3=True,
        cargo_features=('python',),
        dual_path_modules=(
            'lib/storage/client.py',
            'lib/storage/event_batcher.py',
            'lib/tasks_pkg/event_log.py',
        ),
        parity_tests=(
            'tests/tasks_pkg/test_event_batcher_native_parity.py',
            'tests/tasks_pkg/test_event_log_append_native_parity.py',
            'tests/tasks_pkg/test_event_log_read_native_parity.py',
            'tests/tasks_pkg/test_storage_frame_commit_native_parity.py',
            'tests/tasks_pkg/test_storage_retry_loop_native_parity.py',
            'tests/tasks_pkg/test_storage_socket_exchange_native_parity.py',
        ),
        binding_probe_module='lib.tasks_pkg.event_log',
    ),
    ExtensionSpec(
        name='tofu-repo-kernel',
        kind='ctypes_package',
        package_dir='packages/tofu-repo-kernel',
        cargo_manifest='packages/tofu-repo-kernel/rust/discovery/Cargo.toml',
        cargo_lib_name='tofu_repo_kernel',
        import_name='tofu_repo_kernel',
        abi3=False,
        cargo_features=(),
        dual_path_modules=(
            'lib/repo_map/_native_owned.py',
            'lib/repo_map/_native_rank.py',
            'lib/repo_map/_native_stream.py',
        ),
        parity_tests=(
            'tests/repo_map/test_native_rank.py',
        ),
        binding_probe_module='lib.repo_map._native_rank',
    ),
    ExtensionSpec(
        name='tofu-search',
        kind='pyo3_subpackage',
        package_dir='packages/tofu-search',
        cargo_manifest='packages/tofu-search/rust/Cargo.toml',
        cargo_lib_name='tofu_search_native',
        import_name='tofu_search._native',
        abi3=True,
        cargo_features=('python',),
        dual_path_modules=(
            'packages/tofu-search/tofu_search/_native_kernels.py',
            'packages/tofu-search/tofu_search/fetch/html_extract.py',
            'packages/tofu-search/tofu_search/lexical.py',
            'packages/tofu-search/tofu_search/passages.py',
            'packages/tofu-search/tofu_search/search/authority.py',
            'packages/tofu-search/tofu_search/search/dedup.py',
            'packages/tofu-search/tofu_search/search/rerank.py',
            'packages/tofu-search/tofu_search/verify/parse.py',
        ),
        parity_tests=(
            'packages/tofu-search/tests/test_native_parity.py',
        ),
        binding_probe_module='tofu_search._native_kernels',
    ),
    ExtensionSpec(
        name='tofu-storage-client',
        kind='pyo3_module',
        package_dir='packages/tofu-storage-client',
        cargo_manifest='packages/tofu-storage-client/Cargo.toml',
        cargo_lib_name='tofu_storage_client',
        import_name='tofu_storage_client',
        abi3=True,
        cargo_features=('python',),
        dual_path_modules=(
            'lib/storage/_v2_native.py',
        ),
        parity_tests=(
            'tests/storage/test_storage_policy_native_parity.py',
            'tests/storage/test_storage_v2_client_native_parity.py',
        ),
        # The boundary imports the extension lazily and fails closed, so the
        # generic module-level `_native` probe cannot run before a client is
        # constructed; the cargo suite and the two parity files are the probe.
        binding_probe_module=None,
    ),
)

EXTENSIONS_BY_NAME: dict[str, ExtensionSpec] = {spec.name: spec for spec in NATIVE_EXTENSIONS}


def select_extensions(names: list[str] | None = None) -> tuple[ExtensionSpec, ...]:
    """Resolve an optional list of crate names against the authoritative registry."""
    if not names:
        return NATIVE_EXTENSIONS
    resolved: list[ExtensionSpec] = []
    seen: set[str] = set()
    for raw in names:
        for item in raw.split(','):
            name = item.strip()
            if not name:
                continue
            spec = EXTENSIONS_BY_NAME.get(name)
            if spec is None:
                valid = ', '.join(EXTENSIONS_BY_NAME)
                raise ValueError(f'unknown native extension crate {name!r}; expected one of: {valid}')
            if name not in seen:
                resolved.append(spec)
                seen.add(name)
    if not resolved:
        raise ValueError('no native extension crates selected')
    return tuple(resolved)


def _sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open('rb') as stream:
        while chunk := stream.read(65536):
            digest.update(chunk)
    return digest.hexdigest()


def _cdylib_filename(cargo_lib_name: str, platform_name: str = sys.platform) -> str:
    if platform_name == 'win32':
        return f'{cargo_lib_name}.dll'
    if platform_name == 'darwin':
        return f'lib{cargo_lib_name}.dylib'
    return f'lib{cargo_lib_name}.so'


def _staged_extension_filename(module_leaf: str, *, abi3: bool = True, platform_name: str = sys.platform) -> str:
    if platform_name == 'win32':
        return f'{module_leaf}.pyd'
    if abi3:
        return f'{module_leaf}.abi3.so'
    return f'{module_leaf}.so'


def _package_version(spec: ExtensionSpec, root: Path = ROOT) -> str:
    pyproject = root / spec.package_dir / 'pyproject.toml'
    data = tomllib.loads(pyproject.read_text(encoding='utf-8'))
    return str(data['project']['version'])


def _atomic_copy_file(source: Path, destination: Path, *, mode: int | None = None) -> None:
    destination.parent.mkdir(parents=True, exist_ok=True)
    temporary: Path | None = None
    try:
        with tempfile.NamedTemporaryFile(dir=destination.parent, delete=False) as handle:
            temporary = Path(handle.name)
        shutil.copy2(source, temporary)
        if mode is not None:
            os.chmod(temporary, mode)
        os.replace(temporary, destination)
        temporary = None
    finally:
        if temporary is not None:
            temporary.unlink(missing_ok=True)


def _probe_single_extension(spec: ExtensionSpec) -> dict[str, object]:
    """Inspect whether one extension is active natively in the current interpreter."""
    interpreter = sys.version.split()[0]
    base: dict[str, object] = {
        'name': spec.name,
        'import_name': spec.import_name,
        'kind': spec.kind,
        'interpreter': interpreter,
        'dual_path_file_count': len(spec.dual_path_modules),
        'extension_present_at': None,
    }
    if spec.kind == 'pyo3_subpackage' and spec.name == 'tofu-search':
        return _probe_tofu_search_status(base)
    if spec.kind == 'ctypes_package' and spec.name == 'tofu-repo-kernel':
        return _probe_repo_kernel_status(base)
    return _probe_pyo3_module_status(spec, base)


def _probe_pyo3_module_status(spec: ExtensionSpec, base: dict[str, object]) -> dict[str, object]:
    try:
        module = importlib.import_module(spec.import_name)
    except ModuleNotFoundError as exc:
        if exc.name == spec.import_name:
            return {**base, 'backend': 'python_fallback', 'reason': 'extension-absent', 'origin': None}
        return {**base, 'backend': 'error', 'reason': f'import-error:{exc}', 'origin': None}
    except Exception as exc:
        return {**base, 'backend': 'error', 'reason': f'load-error:{type(exc).__name__}:{exc}', 'origin': None}
    origin = getattr(module, '__file__', None)
    return {
        **base,
        'backend': 'native',
        'reason': 'loaded',
        'origin': origin,
        'extension_present_at': origin,
    }


def _probe_tofu_search_status(base: dict[str, object]) -> dict[str, object]:
    try:
        kernels = importlib.import_module('tofu_search._native_kernels')
    except ModuleNotFoundError as exc:
        return {**base, 'backend': 'python_fallback', 'reason': f'package-absent:{exc.name}', 'origin': None}
    except Exception as exc:
        return {**base, 'backend': 'error', 'reason': f'load-error:{type(exc).__name__}:{exc}', 'origin': None}
    spec_found = importlib.util.find_spec('tofu_search._native')
    present_at = spec_found.origin if spec_found is not None else None
    native_mod = getattr(kernels, 'native', None)
    if native_mod is not None:
        origin = getattr(native_mod, '__file__', present_at)
        return {
            **base,
            'backend': 'native',
            'reason': 'loaded',
            'origin': origin,
            'extension_present_at': present_at or origin,
        }
    reason = getattr(kernels, 'reason', None)
    if not reason:
        supports = getattr(kernels, 'supports_python', None)
        if callable(supports) and not supports(sys.version_info):
            reason = 'unsupported-interpreter'
        else:
            reason = 'extension-absent'
    return {
        **base,
        'backend': 'python_fallback',
        'reason': reason,
        'origin': None,
        'extension_present_at': present_at,
    }


def _probe_repo_kernel_status(base: dict[str, object]) -> dict[str, object]:
    try:
        package = importlib.import_module('tofu_repo_kernel')
    except ModuleNotFoundError as exc:
        if exc.name == 'tofu_repo_kernel':
            return {**base, 'backend': 'python_fallback', 'reason': 'extension-absent', 'origin': None}
        return {**base, 'backend': 'error', 'reason': f'import-error:{exc}', 'origin': None}
    except Exception as exc:
        return {**base, 'backend': 'error', 'reason': f'load-error:{type(exc).__name__}:{exc}', 'origin': None}
    package_origin = getattr(package, '__file__', None)
    try:
        package.load_kernel()
    except FileNotFoundError:
        return {
            **base,
            'backend': 'python_fallback',
            'reason': 'manifest-or-library-absent',
            'origin': None,
            'extension_present_at': package_origin,
        }
    except Exception as exc:
        return {
            **base,
            'backend': 'error',
            'reason': f'artifact-error:{type(exc).__name__}:{exc}',
            'origin': None,
            'extension_present_at': package_origin,
        }
    return {
        **base,
        'backend': 'native',
        'reason': 'loaded',
        'origin': package_origin,
        'extension_present_at': package_origin,
    }


def collect_status(specs: tuple[ExtensionSpec, ...] = NATIVE_EXTENSIONS) -> dict[str, object]:
    """Collect active native vs Python-fallback status in the current interpreter."""
    rows = [_probe_single_extension(spec) for spec in specs]
    native_count = sum(1 for row in rows if row['backend'] == 'native')
    fallback_count = sum(1 for row in rows if row['backend'] == 'python_fallback')
    error_count = sum(1 for row in rows if row['backend'] == 'error')
    return {
        'interpreter': sys.executable,
        'python_version': sys.version.split()[0],
        'total': len(rows),
        'native_active': native_count,
        'python_fallback': fallback_count,
        'errors': error_count,
        'extensions': rows,
    }


def collect_status_in_ext_dir(
    ext_dir: Path,
    specs: tuple[ExtensionSpec, ...] = NATIVE_EXTENSIONS,
    *,
    root: Path = ROOT,
    python_executable: str = sys.executable,
) -> dict[str, object]:
    """Probe status in a clean child interpreter with `ext_dir` prepended to PYTHONPATH."""
    env = _isolated_python_env(ext_dir, root)
    names = ','.join(spec.name for spec in specs)
    cmd = [
        python_executable,
        str(Path(__file__).resolve()),
        '--status',
        '--json',
        '--crates',
        names,
    ]
    result = subprocess.run(cmd, cwd=root, env=env, capture_output=True, text=True, timeout=VERIFY_TIMEOUT_SECONDS)
    if result.returncode != 0:
        raise RuntimeError(f'status probe failed (rc={result.returncode}): {result.stderr.strip() or result.stdout.strip()}')
    return json.loads(result.stdout)


def _isolated_python_env(ext_dir: Path, root: Path) -> dict[str, str]:
    env = dict(os.environ)
    env['PYTHONPATH'] = os.pathsep.join([str(ext_dir.resolve()), str(root.resolve())])
    return env


def _cargo_env(python_executable: str, *, offline: bool) -> dict[str, str]:
    env = dict(os.environ)
    env['PYO3_PYTHON'] = str(Path(python_executable).resolve())
    if offline:
        env['CARGO_NET_OFFLINE'] = 'true'
    return env


def _run_cargo_build(
    manifest_path: Path,
    target_dir: Path,
    *,
    features: tuple[str, ...] = (),
    bin_name: str | None = None,
    offline: bool = True,
    extra_env: dict[str, str] | None = None,
    python_executable: str = sys.executable,
) -> None:
    cargo = os.environ.get('CARGO', 'cargo')
    cmd = [cargo, 'build', '--locked', '--release', '--manifest-path', str(manifest_path), '--target-dir', str(target_dir)]
    if offline:
        cmd.append('--offline')
    if features:
        cmd.extend(['--features', ','.join(features)])
    if bin_name is not None:
        cmd.extend(['--bin', bin_name])
    env = _cargo_env(python_executable, offline=offline)
    if extra_env:
        env.update(extra_env)
    subprocess.run(cmd, check=True, env=env, timeout=CARGO_BUILD_TIMEOUT_SECONDS)


def _build_pyo3_via_cargo(
    spec: ExtensionSpec,
    out_dir: Path,
    target_dir: Path,
    *,
    root: Path,
    offline: bool,
    python_executable: str,
) -> dict[str, object]:
    manifest = root / spec.cargo_manifest
    _run_cargo_build(
        manifest,
        target_dir,
        features=spec.cargo_features,
        offline=offline,
        python_executable=python_executable,
    )
    built_lib = target_dir / 'release' / _cdylib_filename(spec.cargo_lib_name)
    if not built_lib.is_file():
        raise FileNotFoundError(f'expected compiled library at {built_lib}')

    if spec.kind == 'pyo3_subpackage' and spec.name == 'tofu-search':
        pkg_src = root / spec.package_dir / 'tofu_search'
        pkg_dst = out_dir / 'tofu_search'
        _copy_python_package(pkg_src, pkg_dst)
        staged_path = pkg_dst / _staged_extension_filename('_native', abi3=spec.abi3)
        _atomic_copy_file(built_lib, staged_path)
    else:
        staged_path = out_dir / _staged_extension_filename(spec.import_name, abi3=spec.abi3)
        _atomic_copy_file(built_lib, staged_path)

    lock_path = manifest.parent / 'Cargo.lock'
    return {
        'name': spec.name,
        'version': _package_version(spec, root),
        'import_name': spec.import_name,
        'kind': spec.kind,
        'builder': 'cargo',
        'staged_path': str(staged_path.relative_to(out_dir).as_posix()),
        'sha256': _sha256_file(staged_path),
        'cargo_lock_sha256': _sha256_file(lock_path) if lock_path.is_file() else None,
    }


def _copy_python_package(source_dir: Path, destination_dir: Path) -> None:
    """Copy a package's Python source files cleanly without copying __pycache__ or build binaries."""
    destination_dir.mkdir(parents=True, exist_ok=True)
    for src in sorted(source_dir.rglob('*')):
        rel = src.relative_to(source_dir)
        if '__pycache__' in rel.parts or src.suffix in {'.pyc', '.pyo', '.so', '.dylib', '.dll', '.pyd'}:
            continue
        dst = destination_dir / rel
        if src.is_dir():
            dst.mkdir(parents=True, exist_ok=True)
        elif src.is_file():
            _atomic_copy_file(src, dst)


def _build_repo_kernel_via_cargo(
    spec: ExtensionSpec,
    out_dir: Path,
    target_dir: Path,
    *,
    root: Path,
    offline: bool,
    python_executable: str,
) -> dict[str, object]:
    """Build all tofu-repo-kernel native artifacts and emit its validated build.json."""
    pkg_root = root / spec.package_dir
    dest = out_dir / 'tofu_repo_kernel'
    _copy_python_package(pkg_root / 'tofu_repo_kernel', dest)

    compiler = os.environ.get('RUSTC', 'rustc')
    cargo = os.environ.get('CARGO', 'cargo')
    kernel_filename = _cdylib_filename('tofu_repo_kernel')
    kernel_src = pkg_root / 'rust' / 'kernel.rs'
    subprocess.run(
        [
            compiler,
            '--edition=2021',
            '--crate-type',
            'cdylib',
            '-C',
            'opt-level=3',
            '-C',
            'strip=symbols',
            str(kernel_src),
            '-o',
            str(dest / kernel_filename),
        ],
        check=True,
        timeout=120,
    )
    compiler_version = subprocess.check_output([compiler, '--version'], text=True, timeout=10).strip()
    cargo_version = subprocess.check_output([cargo, '--version'], text=True, timeout=10).strip()

    discovery_dir = pkg_root / 'rust' / 'discovery'
    _run_cargo_build(
        discovery_dir / 'Cargo.toml',
        target_dir,
        offline=offline,
        python_executable=python_executable,
    )
    discovery_lib_name = _cdylib_filename('tofu_repository_discovery')
    _atomic_copy_file(target_dir / 'release' / discovery_lib_name, dest / discovery_lib_name)
    discovery_exe = 'tofu-repository-discovery' + ('.exe' if sys.platform == 'win32' else '')
    _atomic_copy_file(target_dir / 'release' / discovery_exe, dest / discovery_exe, mode=0o755)

    extraction_dir = pkg_root / 'rust' / 'extraction'
    extraction_env = {'TSLP_OFFLINE': '1'}
    _run_cargo_build(
        extraction_dir / 'Cargo.toml',
        target_dir,
        bin_name='tofu-repository-stream',
        offline=offline,
        extra_env=extraction_env,
        python_executable=python_executable,
    )
    stream_exe = 'tofu-repository-stream' + ('.exe' if sys.platform == 'win32' else '')
    _atomic_copy_file(target_dir / 'release' / stream_exe, dest / stream_exe, mode=0o755)

    license_name = 'LICENSE.grep-ast.txt'
    _atomic_copy_file(extraction_dir / license_name, dest / license_name)

    record = {
        'format': 'tofu.repo-kernel-build/v1',
        'abi_version': 1,
        'library': kernel_filename,
        'library_sha256': _sha256_file(dest / kernel_filename),
        'source_sha256': _sha256_file(kernel_src),
        'compiler': compiler_version,
        'edition': '2021',
        'optimization_level': 3,
        'strip': 'symbols',
        'discovery': {
            'abi_version': 1,
            'library': discovery_lib_name,
            'library_sha256': _sha256_file(dest / discovery_lib_name),
            'sources': {
                name: _sha256_file(discovery_dir / name)
                for name in ('Cargo.toml', 'Cargo.lock', 'lib.rs', 'main.rs')
            },
            'cargo': cargo_version,
            'worker': {
                'abi_version': 1,
                'executable': discovery_exe,
                'sha256': _sha256_file(dest / discovery_exe),
            },
        },
        'stream': {
            'catalog_license': license_name,
            'catalog_license_sha256': _sha256_file(dest / license_name),
            'grammar_contract_sha256': _sha256_file(pkg_root / 'tofu_repo_kernel' / 'grammar_bundle.schema.json'),
            'protocol_version': 3,
            'executable': stream_exe,
            'sha256': _sha256_file(dest / stream_exe),
            'sources': {
                str(path.relative_to(extraction_dir).as_posix()): _sha256_file(path)
                for path in sorted(extraction_dir.rglob('*'))
                if path.is_file() and (path.suffix == '.rs' or path.name in ('Cargo.toml', 'Cargo.lock'))
            },
            'grammar_registry': {
                'name': 'tree-sitter-language-pack',
                'version': '1.20.0',
                'runtime_downloads': False,
                'grammars_bundled': False,
            },
        },
    }
    build_json = dest / 'build.json'
    build_json.write_text(json.dumps(record, indent=2) + '\n', encoding='utf-8')
    return {
        'name': spec.name,
        'version': _package_version(spec, root),
        'import_name': spec.import_name,
        'kind': spec.kind,
        'builder': 'cargo',
        'staged_path': 'tofu_repo_kernel',
        'sha256': _sha256_file(build_json),
        'cargo_lock_sha256': _sha256_file(discovery_dir / 'Cargo.lock'),
    }


def _extract_wheel_into(wheel_path: Path, destination: Path) -> list[str]:
    """Unpack importable modules/extensions from a built wheel, omitting .dist-info metadata."""
    extracted: list[str] = []
    with zipfile.ZipFile(wheel_path, 'r') as archive:
        for member in archive.infolist():
            if member.is_dir():
                continue
            parts = Path(member.filename).parts
            if not parts or parts[0].endswith('.dist-info') or parts[0].endswith('.data'):
                continue
            target = destination / Path(*parts)
            target.parent.mkdir(parents=True, exist_ok=True)
            with archive.open(member, 'r') as src, tempfile.NamedTemporaryFile(dir=target.parent, delete=False) as tmp:
                tmp_path = Path(tmp.name)
                shutil.copyfileobj(src, tmp)
            mode = (member.external_attr >> 16) & 0o777
            if mode:
                os.chmod(tmp_path, mode)
            os.replace(tmp_path, target)
            extracted.append(Path(*parts).as_posix())
    return extracted


def _find_extracted_binary(extracted: list[str], spec: ExtensionSpec) -> str:
    leaf = '_native' if spec.kind == 'pyo3_subpackage' else spec.import_name
    expected = _staged_extension_filename(leaf, abi3=spec.abi3)
    for rel in extracted:
        if Path(rel).name == expected:
            return rel
    for rel in extracted:
        if Path(rel).suffix in {'.so', '.pyd', '.dylib'}:
            return rel
    raise FileNotFoundError(f'wheel for {spec.name} contained no compiled extension binary: {extracted}')


def _build_via_maturin_or_uv(
    spec: ExtensionSpec,
    out_dir: Path,
    target_dir: Path,
    *,
    root: Path,
    offline: bool,
    python_executable: str,
) -> dict[str, object]:
    """Build a wheel with maturin (or uv build --wheel) and unpack importable files into out_dir."""
    if spec.kind == 'ctypes_package':
        return _build_repo_kernel_via_cargo(
            spec, out_dir, target_dir, root=root, offline=offline, python_executable=python_executable
        )
    wheels_dir = out_dir / 'wheels'
    wheels_dir.mkdir(parents=True, exist_ok=True)
    env = _cargo_env(python_executable, offline=offline)
    env['CARGO_TARGET_DIR'] = str(target_dir.resolve())

    before = set(wheels_dir.glob('*.whl'))
    maturin = shutil.which('maturin')
    uv = shutil.which('uv')

    if spec.name == 'tofu-search':
        if maturin is None and uv is None:
            raise RuntimeError('maturin or uv is required for --builder maturin')
        script = root / 'packages' / 'tofu-search' / 'rust' / 'scripts' / 'build_wheel.py'
        with tempfile.TemporaryDirectory(prefix='tofu-search-stage-') as staging:
            stage_root = Path(staging)
            mod_spec = importlib.util.spec_from_file_location('_tofu_search_wheel_stage', script)
            if mod_spec is None or mod_spec.loader is None:
                raise RuntimeError(f'unable to load {script}')
            helper = importlib.util.module_from_spec(mod_spec)
            mod_spec.loader.exec_module(helper)
            helper.stage(stage_root)
            if maturin is not None:
                cmd = [maturin, 'build', '--release', '--locked', '--interpreter', str(Path(python_executable).resolve()), '--out', str(wheels_dir)]
                if offline:
                    cmd.append('--offline')
                subprocess.run(cmd, cwd=stage_root, env=env, check=True, timeout=CARGO_BUILD_TIMEOUT_SECONDS)
                builder_used = 'maturin'
            else:
                cmd = [uv, 'build', '--wheel', '--out-dir', str(wheels_dir), str(stage_root)]
                if offline:
                    cmd.insert(3, '--offline')
                subprocess.run(cmd, cwd=root, env=env, check=True, timeout=CARGO_BUILD_TIMEOUT_SECONDS)
                builder_used = 'uv+maturin'
    else:
        pkg_dir = root / spec.package_dir
        if maturin is not None:
            cmd = [maturin, 'build', '--release', '--locked', '--interpreter', str(Path(python_executable).resolve()), '--out', str(wheels_dir)]
            if offline:
                cmd.append('--offline')
            subprocess.run(cmd, cwd=pkg_dir, env=env, check=True, timeout=CARGO_BUILD_TIMEOUT_SECONDS)
            builder_used = 'maturin'
        elif uv is not None:
            cmd = [uv, 'build', '--wheel', '--out-dir', str(wheels_dir), str(pkg_dir)]
            if offline:
                cmd.insert(3, '--offline')
            subprocess.run(cmd, cwd=root, env=env, check=True, timeout=CARGO_BUILD_TIMEOUT_SECONDS)
            builder_used = 'uv+maturin'
        else:
            raise RuntimeError('neither maturin nor uv found on PATH; use --builder cargo')

    after = sorted(set(wheels_dir.glob('*.whl')) - before)
    if not after:
        prefix = spec.name.replace('-', '_') + '-'
        after = sorted(wheels_dir.glob(f'{prefix}*.whl'))
    if not after:
        raise FileNotFoundError(f'no wheel produced for {spec.name} in {wheels_dir}')
    wheel_path = after[-1]
    extracted = _extract_wheel_into(wheel_path, out_dir)
    staged_rel = _find_extracted_binary(extracted, spec)
    lock_path = (root / spec.cargo_manifest).parent / 'Cargo.lock'
    return {
        'name': spec.name,
        'version': _package_version(spec, root),
        'import_name': spec.import_name,
        'kind': spec.kind,
        'builder': builder_used,
        'wheel_path': str(wheel_path.relative_to(out_dir).as_posix()),
        'wheel_sha256': _sha256_file(wheel_path),
        'staged_path': staged_rel,
        'sha256': _sha256_file(out_dir / staged_rel),
        'cargo_lock_sha256': _sha256_file(lock_path) if lock_path.is_file() else None,
    }


def build_extensions(
    out_dir: Path,
    specs: tuple[ExtensionSpec, ...] = NATIVE_EXTENSIONS,
    *,
    root: Path = ROOT,
    target_dir: Path | None = None,
    builder: str = 'auto',
    offline: bool = True,
    wheels: bool = False,
    python_executable: str = sys.executable,
) -> dict[str, object]:
    """Build selected native extensions offline and stage importable artifacts in `out_dir`."""
    if builder not in {'auto', 'cargo', 'maturin'}:
        raise ValueError(f'unsupported builder {builder!r}; expected auto, cargo, or maturin')
    resolved_out = out_dir.resolve()
    resolved_out.mkdir(parents=True, exist_ok=True)
    effective_builder = 'maturin' if (builder == 'maturin' or (builder == 'auto' and wheels)) else 'cargo'

    temp_context = tempfile.TemporaryDirectory(prefix='tofu-native-ext-target-') if target_dir is None else None
    try:
        active_target = Path(temp_context.name) if temp_context is not None else target_dir.resolve()
        active_target.mkdir(parents=True, exist_ok=True)
        artifacts = []
        for spec in specs:
            if effective_builder == 'maturin':
                record = _build_via_maturin_or_uv(
                    spec,
                    resolved_out,
                    active_target,
                    root=root,
                    offline=offline,
                    python_executable=python_executable,
                )
            elif spec.kind == 'ctypes_package':
                record = _build_repo_kernel_via_cargo(
                    spec,
                    resolved_out,
                    active_target,
                    root=root,
                    offline=offline,
                    python_executable=python_executable,
                )
            else:
                record = _build_pyo3_via_cargo(
                    spec,
                    resolved_out,
                    active_target,
                    root=root,
                    offline=offline,
                    python_executable=python_executable,
                )
            artifacts.append(record)
    finally:
        if temp_context is not None:
            temp_context.cleanup()

    rustc_version = subprocess.check_output(
        [os.environ.get('RUSTC', 'rustc'), '--version'], text=True, timeout=10
    ).strip()
    manifest = {
        'format': MANIFEST_FORMAT,
        'builder': effective_builder,
        'offline': offline,
        'rustc': rustc_version,
        'python_version': sys.version.split()[0],
        'out_dir': str(resolved_out),
        'artifacts': artifacts,
    }
    (resolved_out / MANIFEST_FILENAME).write_text(json.dumps(manifest, indent=2) + '\n', encoding='utf-8')
    return manifest


def _run_smoke_probe_in_process(spec: ExtensionSpec, ext_dir: Path) -> dict[str, object]:
    """Verify one staged extension imports from `ext_dir` and passes its functional smoke check."""
    resolved_ext = ext_dir.resolve()
    module = importlib.import_module(spec.import_name)
    origin_raw = getattr(module, '__file__', None)
    if not origin_raw:
        raise RuntimeError(f'{spec.import_name} imported without __file__')
    origin = Path(origin_raw).resolve()
    if not origin.is_relative_to(resolved_ext):
        raise RuntimeError(f'{spec.import_name} resolved outside ext_dir: {origin} (expected under {resolved_ext})')

    detail: dict[str, object] = {
        'name': spec.name,
        'import_name': spec.import_name,
        'origin': str(origin),
        'ok': True,
        'binding_verified': False,
        'note': '',
    }

    if spec.name == 'tofu-memory':
        tokens = module.tokenize('Rust memory 中文')
        if tokens != ['rust', 'memory', '中文']:
            raise AssertionError(f'unexpected tofu_memory.tokenize output: {tokens!r}')
    elif spec.name == 'tofu-conversation-sync':
        if module.is_lineage_value('0123456789abcdef') is not True or module.is_lineage_value('short') is not False:
            raise AssertionError('unexpected tofu_conversation_sync.is_lineage_value result')
    elif spec.name == 'tofu-model-routing':
        label = module.canonical_display_name('gpt-4o')
        if not isinstance(label, str) or not label:
            raise AssertionError(f'unexpected tofu_model_routing.canonical_display_name output: {label!r}')
    elif spec.name == 'tofu-llm-dispatch':
        normalized = module.normalize_base_url('https://api.example.com/v1/chat/completions')
        if normalized != 'https://api.example.com/v1':
            raise AssertionError(f'unexpected tofu_llm_dispatch.normalize_base_url output: {normalized!r}')
    elif spec.name == 'tofu-scheduler':
        desc = module.describe_cron('0 9 * * *')
        if not isinstance(desc, str) or not desc:
            raise AssertionError(f'unexpected tofu_scheduler.describe_cron output: {desc!r}')
    elif spec.name == 'tofu-turn-lifecycle':
        if module.local_undo_available([], False) is not False:
            raise AssertionError('unexpected tofu_turn_lifecycle.local_undo_available result')
    elif spec.name == 'tofu-event-log':
        if module.append_input_error('task-1', 1, {'type': 'delta'}) is not None:
            raise AssertionError('unexpected tofu_event_log.append_input_error result')
    elif spec.name == 'tofu-repo-kernel':
        if module.load_kernel().solve([0, 1], [0], [1.0], [1.0]) != [1.0]:
            raise AssertionError('unexpected tofu_repo_kernel.load_kernel().solve result')
        if module.load_discovery() is None:
            raise AssertionError('tofu_repo_kernel.load_discovery() returned None')
        if sys.platform == 'linux':
            cert = importlib.import_module('tofu_repo_kernel.__main__')
            cert.check_stream()
    elif spec.name == 'tofu-storage-client':
        client = module.StorageV2Client(
            '127.0.0.1', 1, b'x' * 32, owner_id=1, tenant_id=None, timeout=0.1)
        if client.endpoint != ('127.0.0.1', 1):
            raise AssertionError(
                f'unexpected tofu_storage_client endpoint: {client.endpoint!r}')
        client.close()
    elif spec.name == 'tofu-search':
        tokens = module.tokenize('Rust search 中文')
        if tokens != ['rust', 'search', '中文', '中', '文']:
            raise AssertionError(f'unexpected tofu_search._native.tokenize output: {tokens!r}')
        if not isinstance(getattr(module, 'UNIDATA_VERSION', None), str):
            raise AssertionError('tofu_search._native missing UNIDATA_VERSION')

    if spec.binding_probe_module:
        owner = importlib.import_module(spec.binding_probe_module)
        if spec.name == 'tofu-repo-kernel':
            kernel = owner.available_kernel()
            if kernel is None:
                raise AssertionError('lib.repo_map._native_rank.available_kernel() returned None')
            detail['binding_verified'] = True
        elif spec.name == 'tofu-search':
            supports = getattr(owner, 'supports_python', lambda _v: False)(sys.version_info)
            if supports:
                if getattr(owner, 'native', None) is None:
                    raise AssertionError('tofu_search._native_kernels.native is None on supported interpreter')
                detail['binding_verified'] = True
                detail['note'] = 'active via _native_kernels'
            else:
                detail['binding_verified'] = False
                detail['note'] = (
                    f'direct _native smoke passed; _native_kernels intentionally gates on '
                    f'CPython 3.12.13-3.12.x (current: {sys.version.split()[0]})'
                )
        else:
            bound = getattr(owner, '_native', None)
            if bound is None:
                raise AssertionError(f'{spec.binding_probe_module}._native is None')
            bound_origin = Path(getattr(bound, '__file__', '')).resolve()
            if not bound_origin.is_relative_to(resolved_ext):
                raise AssertionError(
                    f'{spec.binding_probe_module}._native resolved to {bound_origin}, outside {resolved_ext}'
                )
            detail['binding_verified'] = True
    return detail


def verify_extensions(
    ext_dir: Path,
    specs: tuple[ExtensionSpec, ...] = NATIVE_EXTENSIONS,
    *,
    root: Path = ROOT,
    run_parity: bool = False,
    python_executable: str = sys.executable,
) -> dict[str, object]:
    """Verify staged extensions in a clean child interpreter and optionally run parity suites."""
    resolved_ext = ext_dir.resolve()
    if not resolved_ext.is_dir():
        raise FileNotFoundError(f'extension directory does not exist: {resolved_ext}')
    env = _isolated_python_env(resolved_ext, root)
    names = ','.join(spec.name for spec in specs)
    cmd = [
        python_executable,
        str(Path(__file__).resolve()),
        '--internal-verify-child',
        '--ext-dir',
        str(resolved_ext),
        '--crates',
        names,
    ]
    proc = subprocess.run(cmd, cwd=root, env=env, capture_output=True, text=True, timeout=VERIFY_TIMEOUT_SECONDS)
    if proc.returncode != 0 and not proc.stdout.strip():
        raise RuntimeError(f'verification child failed (rc={proc.returncode}): {proc.stderr.strip()}')
    report = json.loads(proc.stdout)
    report['parity'] = []
    if run_parity:
        for spec in specs:
            tests = [test for test in spec.parity_tests if (root / test).is_file()]
            if not tests:
                continue
            p_cmd = [python_executable, '-m', 'pytest', '-q', *tests]
            p_res = subprocess.run(
                p_cmd, cwd=root, env=env, capture_output=True, text=True, timeout=PARITY_TIMEOUT_SECONDS
            )
            summary_line = ''
            for line in reversed((p_res.stdout or '').splitlines()):
                if line.strip():
                    summary_line = line.strip()
                    break
            passed = p_res.returncode == 0
            report['parity'].append({
                'name': spec.name,
                'ok': passed,
                'returncode': p_res.returncode,
                'summary': summary_line,
                'tests': tests,
            })
            if not passed:
                report['ok'] = False
    return report


def _copy_tree_atomic(source_dir: Path, destination_dir: Path) -> None:
    destination_dir.mkdir(parents=True, exist_ok=True)
    for item in sorted(source_dir.rglob('*')):
        rel = item.relative_to(source_dir)
        if '__pycache__' in rel.parts:
            continue
        target_item = destination_dir / rel
        if item.is_dir():
            target_item.mkdir(parents=True, exist_ok=True)
        elif item.is_file():
            _atomic_copy_file(item, target_item)


def install_extensions(
    ext_dir: Path,
    site_packages: Path,
    specs: tuple[ExtensionSpec, ...] = NATIVE_EXTENSIONS,
) -> dict[str, object]:
    """Explicitly copy staged native extensions from `ext_dir` into `site_packages`."""
    resolved_ext = ext_dir.resolve()
    resolved_target = site_packages.resolve()
    if not resolved_ext.is_dir():
        raise FileNotFoundError(f'staged extension directory does not exist: {resolved_ext}')
    if not resolved_target.is_dir():
        raise FileNotFoundError(f'target site-packages directory does not exist: {resolved_target}')

    installed: list[dict[str, str]] = []
    for spec in specs:
        if spec.kind == 'pyo3_module':
            filename = _staged_extension_filename(spec.import_name, abi3=spec.abi3)
            src_file = resolved_ext / filename
            src_pkg = resolved_ext / spec.import_name
            if src_file.is_file():
                dst = resolved_target / filename
                _atomic_copy_file(src_file, dst)
                installed.append({'name': spec.name, 'source': str(src_file), 'destination': str(dst)})
            elif src_pkg.is_dir() and (src_pkg / filename).is_file():
                dst_pkg = resolved_target / spec.import_name
                _copy_tree_atomic(src_pkg, dst_pkg)
                installed.append({'name': spec.name, 'source': str(src_pkg), 'destination': str(dst_pkg)})
            else:
                raise FileNotFoundError(f'missing staged extension for {spec.name}: {src_file} or {src_pkg / filename}')
        elif spec.kind == 'pyo3_subpackage' and spec.name == 'tofu-search':
            leaf = _staged_extension_filename('_native', abi3=spec.abi3)
            src_ext = resolved_ext / 'tofu_search' / leaf
            if not src_ext.is_file():
                raise FileNotFoundError(f'missing staged extension for {spec.name}: {src_ext}')
            target_pkg = resolved_target / 'tofu_search'
            if not target_pkg.is_dir():
                _copy_python_package(resolved_ext / 'tofu_search', target_pkg)
            dst_ext = target_pkg / leaf
            _atomic_copy_file(src_ext, dst_ext)
            installed.append({'name': spec.name, 'source': str(src_ext), 'destination': str(dst_ext)})
        elif spec.kind == 'ctypes_package' and spec.name == 'tofu-repo-kernel':
            src_pkg = resolved_ext / 'tofu_repo_kernel'
            if not (src_pkg / 'build.json').is_file():
                raise FileNotFoundError(f'missing staged build.json for {spec.name}: {src_pkg}')
            dst_pkg = resolved_target / 'tofu_repo_kernel'
            _copy_tree_atomic(src_pkg, dst_pkg)
            installed.append({'name': spec.name, 'source': str(src_pkg), 'destination': str(dst_pkg)})
    return {
        'ext_dir': str(resolved_ext),
        'site_packages': str(resolved_target),
        'installed': installed,
    }


def _format_status_table(report: dict[str, object]) -> str:
    lines = [
        f"Native Python extensions status (Python {report['python_version']} @ {report['interpreter']})",
        f"{'Crate':<24} {'Import':<24} {'Backend':<16} {'Reason':<28} {'Origin'}",
        '-' * 116,
    ]
    for row in report['extensions']:
        origin = row['origin'] or (f"(present: {row['extension_present_at']})" if row.get('extension_present_at') else 'None')
        lines.append(
            f"{row['name']:<24} {row['import_name']:<24} {row['backend']:<16} {row['reason']:<28} {origin}"
        )
    lines.append('-' * 116)
    lines.append(
        f"Summary: {report['native_active']}/{report['total']} active native, "
        f"{report['python_fallback']} python_fallback, {report['errors']} errors"
    )
    return '\n'.join(lines)


def _format_verify_report(report: dict[str, object]) -> str:
    lines = [f"Native extension verification (ext_dir={report['ext_dir']}, ok={report['ok']})"]
    for item in report['results']:
        status = 'PASS' if item['ok'] else 'FAIL'
        extra = f" [{item['note']}]" if item.get('note') else ''
        if item.get('error'):
            extra += f" ERROR: {item['error']}"
        lines.append(f"  [{status}] {item['name']:<24} {item['import_name']:<24} {item.get('origin') or 'None'}{extra}")
    for parity in report.get('parity', []):
        status = 'PASS' if parity['ok'] else 'FAIL'
        lines.append(f"  [PARITY {status}] {parity['name']:<24} {parity['summary']}")
    return '\n'.join(lines)


def _run_internal_verify_child(ext_dir: Path, specs: tuple[ExtensionSpec, ...]) -> int:
    results = []
    all_ok = True
    for spec in specs:
        try:
            results.append(_run_smoke_probe_in_process(spec, ext_dir))
        except Exception as exc:
            all_ok = False
            results.append({
                'name': spec.name,
                'import_name': spec.import_name,
                'origin': None,
                'ok': False,
                'binding_verified': False,
                'error': f'{type(exc).__name__}: {exc}',
            })
    payload = {
        'ok': all_ok,
        'ext_dir': str(ext_dir.resolve()),
        'python_version': sys.version.split()[0],
        'results': results,
    }
    print(json.dumps(payload, sort_keys=True))
    return 0 if all_ok else 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--status', action='store_true', help='report active native vs Python fallback status')
    parser.add_argument('--build', action='store_true', help='build extensions offline into --out-dir')
    parser.add_argument('--verify', action='store_true', help='verify staged extensions in --ext-dir')
    parser.add_argument('--list-registry', action='store_true', help='print the authoritative crate registry as JSON')
    parser.add_argument('--out-dir', type=Path, help='output directory for staged extensions / wheels (--build)')
    parser.add_argument('--ext-dir', type=Path, help='staged extension directory (--verify, --status, --install-into)')
    parser.add_argument('--target-dir', type=Path, help='optional Cargo target dir (defaults to an isolated temp dir)')
    parser.add_argument('--builder', choices=('auto', 'cargo', 'maturin'), default='auto',
                        help='build backend: cargo (default) stages .so directly; maturin/uv builds wheels')
    parser.add_argument('--wheels', action='store_true', help='with --builder auto, build .whl archives via maturin/uv')
    parser.add_argument('--offline', action='store_true', default=True,
                        help='build offline using committed Cargo.lock files (default)')
    parser.add_argument('--allow-network', action='store_true',
                        help='explicitly disable Cargo --offline')
    parser.add_argument('--run-parity', action='store_true',
                        help='with --verify, also execute each crate native parity pytest suite')
    parser.add_argument('--install-into', type=Path,
                        help='explicitly install staged extensions into this existing site-packages directory')
    parser.add_argument('--crates', action='append',
                        help='comma-separated or repeated subset of extension crate names')
    parser.add_argument('--json', action='store_true', help='emit machine-readable JSON output')
    parser.add_argument('--internal-verify-child', action='store_true', help=argparse.SUPPRESS)
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        specs = select_extensions(args.crates)
    except ValueError as exc:
        parser.error(str(exc))

    if args.internal_verify_child:
        if args.ext_dir is None:
            parser.error('--internal-verify-child requires --ext-dir')
        return _run_internal_verify_child(args.ext_dir, specs)

    if args.list_registry:
        print(json.dumps([asdict(spec) for spec in specs], indent=2))
        return 0

    if not any((args.status, args.build, args.verify, args.install_into)):
        parser.error('specify at least one action: --status, --build, --verify, --install-into, or --list-registry')

    if args.build and args.out_dir is None:
        parser.error('--build requires --out-dir DIR')

    offline = not args.allow_network
    staged_dir = args.ext_dir or args.out_dir
    exit_code = 0

    if args.build:
        manifest = build_extensions(
            args.out_dir,
            specs,
            root=ROOT,
            target_dir=args.target_dir,
            builder=args.builder,
            offline=offline,
            wheels=args.wheels,
        )
        if args.json:
            print(json.dumps(manifest, indent=2))
        else:
            print(f"Built {len(manifest['artifacts'])} native extension(s) via {manifest['builder']} into {manifest['out_dir']}")

    if args.verify:
        if staged_dir is None:
            parser.error('--verify requires --ext-dir DIR (or --build --out-dir DIR)')
        report = verify_extensions(staged_dir, specs, root=ROOT, run_parity=args.run_parity)
        print(json.dumps(report, indent=2) if args.json else _format_verify_report(report))
        if not report['ok']:
            exit_code = 1

    if args.install_into is not None:
        if staged_dir is None:
            parser.error('--install-into requires --ext-dir DIR (or --build --out-dir DIR)')
        result = install_extensions(staged_dir, args.install_into, specs)
        if args.json:
            print(json.dumps(result, indent=2))
        else:
            print(f"Installed {len(result['installed'])} native extension(s) into {result['site_packages']}")

    if args.status:
        report = (
            collect_status_in_ext_dir(staged_dir, specs, root=ROOT)
            if staged_dir is not None and not args.verify
            else collect_status(specs)
        )
        print(json.dumps(report, indent=2) if args.json else _format_status_table(report))

    return exit_code


if __name__ == '__main__':
    sys.exit(main())
