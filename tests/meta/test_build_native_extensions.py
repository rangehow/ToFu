"""Unit and contract tests for scripts/build_native_extensions.py."""

from __future__ import annotations

import json
from pathlib import Path
import re
import subprocess
import sys
import types

import pytest

from scripts import build_native_extensions as bne

pytestmark = pytest.mark.unit
ROOT = Path(__file__).resolve().parents[2]

EXPECTED_CRATES = (
    'tofu-memory',
    'tofu-conversation-sync',
    'tofu-model-routing',
    'tofu-llm-dispatch',
    'tofu-scheduler',
    'tofu-turn-lifecycle',
    'tofu-event-log',
    'tofu-repo-kernel',
    'tofu-search',
    'tofu-storage-client',
)


def test_registry_contains_all_native_extension_crates():
    names = tuple(spec.name for spec in bne.NATIVE_EXTENSIONS)
    assert names == EXPECTED_CRATES
    assert len({spec.import_name for spec in bne.NATIVE_EXTENSIONS}) == len(EXPECTED_CRATES)
    for spec in bne.NATIVE_EXTENSIONS:
        assert (ROOT / spec.package_dir / 'pyproject.toml').is_file(), spec.name
        manifest = ROOT / spec.cargo_manifest
        assert manifest.is_file(), spec.name
        assert (manifest.parent / 'Cargo.lock').is_file(), f'missing Cargo.lock for {spec.name}'
        for rel in spec.dual_path_modules:
            assert (ROOT / rel).is_file(), f'{spec.name}: missing dual-path module {rel}'
        for rel in spec.parity_tests:
            assert (ROOT / rel).is_file(), f'{spec.name}: missing parity test {rel}'


def test_registry_dual_path_modules_cover_all_lib_native_imports():
    """Drift guard: every lib/ module importing one of the 8 host native crates is registered."""
    host_import_to_crate = {
        spec.import_name: spec.name
        for spec in bne.NATIVE_EXTENSIONS
        if spec.kind in {'pyo3_module', 'ctypes_package'}
    }
    discovered: dict[str, set[str]] = {crate: set() for crate in host_import_to_crate.values()}
    pattern = re.compile(
        r'^\s*(?:import|from)\s+(' + '|'.join(sorted(host_import_to_crate)) + r')\b',
        re.MULTILINE,
    )
    for path in sorted((ROOT / 'lib').rglob('*.py')):
        rel = path.relative_to(ROOT).as_posix()
        text = path.read_text(encoding='utf-8')
        for match in pattern.finditer(text):
            discovered[host_import_to_crate[match.group(1)]].add(rel)

    for crate, files in discovered.items():
        registered = set(bne.EXTENSIONS_BY_NAME[crate].dual_path_modules)
        assert registered == files, f'{crate} dual_path_modules drifted: registered={registered}, discovered={files}'


def test_registry_parity_tests_cover_all_pyo3_native_parity_files():
    """Drift guard: every tests/*/test_*native_parity.py for the 8 PyO3 crates is registered."""
    roots = (
        'tests/memory',
        'tests/conversation_sync',
        'tests/model_routing',
        'tests/llm_dispatch',
        'tests/scheduler',
        'tests/turn_lifecycle',
        'tests/tasks_pkg',
        'tests/storage',
    )
    discovered = {
        path.relative_to(ROOT).as_posix()
        for folder in roots
        for path in (ROOT / folder).glob('test_*native_parity.py')
    }
    registered = {
        rel
        for spec in bne.NATIVE_EXTENSIONS
        if spec.kind == 'pyo3_module'
        for rel in spec.parity_tests
    }
    assert registered == discovered


def test_select_extensions_filters_deduplicates_and_rejects_unknown():
    assert bne.select_extensions(None) == bne.NATIVE_EXTENSIONS
    picked = bne.select_extensions(['tofu-memory,tofu-search', 'tofu-memory'])
    assert [spec.name for spec in picked] == ['tofu-memory', 'tofu-search']
    with pytest.raises(ValueError, match='unknown native extension crate'):
        bne.select_extensions(['tofu-nonexistent'])


def test_probe_pyo3_module_status_distinguishes_loaded_absent_and_error(monkeypatch):
    spec = bne.EXTENSIONS_BY_NAME['tofu-memory']
    fake_mod = types.SimpleNamespace(__file__='/ext/tofu_memory.abi3.so')

    monkeypatch.setattr(bne.importlib, 'import_module', lambda name: fake_mod)
    loaded = bne._probe_single_extension(spec)
    assert loaded['backend'] == 'native'
    assert loaded['reason'] == 'loaded'
    assert loaded['origin'] == '/ext/tofu_memory.abi3.so'

    def _missing(name):
        raise ModuleNotFoundError(f"No module named '{name}'", name=name)

    monkeypatch.setattr(bne.importlib, 'import_module', _missing)
    absent = bne._probe_single_extension(spec)
    assert absent['backend'] == 'python_fallback'
    assert absent['reason'] == 'extension-absent'
    assert absent['origin'] is None

    def _broken(_name):
        raise OSError('GLIBC mismatch')

    monkeypatch.setattr(bne.importlib, 'import_module', _broken)
    failed = bne._probe_single_extension(spec)
    assert failed['backend'] == 'error'
    assert failed['reason'].startswith('load-error:OSError:')


def test_probe_tofu_search_status_reports_unsupported_interpreter_and_present_binary(monkeypatch):
    spec = bne.EXTENSIONS_BY_NAME['tofu-search']
    fake_kernels = types.SimpleNamespace(
        native=None,
        reason='unsupported-interpreter',
        supports_python=lambda _ver: False,
    )
    fake_spec = types.SimpleNamespace(origin='/staged/tofu_search/_native.abi3.so')
    monkeypatch.setattr(bne.importlib, 'import_module', lambda _name: fake_kernels)
    monkeypatch.setattr(bne.importlib.util, 'find_spec', lambda _name: fake_spec)

    row = bne._probe_single_extension(spec)
    assert row['backend'] == 'python_fallback'
    assert row['reason'] == 'unsupported-interpreter'
    assert row['origin'] is None
    assert row['extension_present_at'] == '/staged/tofu_search/_native.abi3.so'


def test_probe_repo_kernel_status_distinguishes_loaded_and_missing_manifest(monkeypatch):
    spec = bne.EXTENSIONS_BY_NAME['tofu-repo-kernel']
    fake_pkg = types.SimpleNamespace(
        __file__='/ext/tofu_repo_kernel/__init__.py',
        load_kernel=lambda: object(),
    )
    monkeypatch.setattr(bne.importlib, 'import_module', lambda _name: fake_pkg)
    row = bne._probe_single_extension(spec)
    assert row['backend'] == 'native'
    assert row['reason'] == 'loaded'

    fake_unbuilt = types.SimpleNamespace(
        __file__='/src/tofu_repo_kernel/__init__.py',
        load_kernel=lambda: (_ for _ in ()).throw(FileNotFoundError('build.json')),
    )
    monkeypatch.setattr(bne.importlib, 'import_module', lambda _name: fake_unbuilt)
    row_unbuilt = bne._probe_single_extension(spec)
    assert row_unbuilt['backend'] == 'python_fallback'
    assert row_unbuilt['reason'] == 'manifest-or-library-absent'


def test_cli_status_json_reports_all_native_crates():
    proc = subprocess.run(
        [sys.executable, str(ROOT / 'scripts/build_native_extensions.py'), '--status', '--json'],
        cwd=ROOT,
        capture_output=True,
        text=True,
        timeout=30,
        check=True,
    )
    payload = json.loads(proc.stdout)
    assert payload['total'] == 10
    assert payload['native_active'] + payload['python_fallback'] + payload['errors'] == 10
    assert [row['name'] for row in payload['extensions']] == list(EXPECTED_CRATES)


def test_build_extensions_stages_pyo3_cdylib_offline_without_mutating_venv(tmp_path, monkeypatch):
    out_dir = tmp_path / 'out'
    target_dir = tmp_path / 'target'
    captured_cmds: list[tuple[list[str], dict[str, str]]] = []

    def _fake_run(cmd, *, check=False, env=None, timeout=None, **_kwargs):
        captured_cmds.append((list(cmd), dict(env or {})))
        lib_path = target_dir / 'release' / bne._cdylib_filename('tofu_memory')
        lib_path.parent.mkdir(parents=True, exist_ok=True)
        lib_path.write_bytes(b'\x7fELFfake-tofu-memory')
        return subprocess.CompletedProcess(cmd, 0)

    monkeypatch.setattr(bne.subprocess, 'run', _fake_run)
    monkeypatch.setattr(bne.subprocess, 'check_output', lambda *_a, **_kw: 'rustc 1.100.0\n')

    manifest = bne.build_extensions(
        out_dir,
        bne.select_extensions(['tofu-memory']),
        root=ROOT,
        target_dir=target_dir,
        builder='cargo',
        offline=True,
    )
    assert manifest['format'] == bne.MANIFEST_FORMAT
    assert manifest['offline'] is True
    assert manifest['builder'] == 'cargo'
    assert len(manifest['artifacts']) == 1
    staged = out_dir / bne._staged_extension_filename('tofu_memory', abi3=True)
    assert staged.is_file()
    assert staged.read_bytes() == b'\x7fELFfake-tofu-memory'
    assert (out_dir / bne.MANIFEST_FILENAME).is_file()

    assert len(captured_cmds) == 1
    cmd, env = captured_cmds[0]
    assert '--locked' in cmd
    assert '--offline' in cmd
    assert '--release' in cmd
    assert '--features' in cmd
    assert 'python' in cmd
    assert env['CARGO_NET_OFFLINE'] == 'true'
    assert 'PYO3_PYTHON' in env


def test_smoke_probe_rejects_extension_resolved_outside_ext_dir(tmp_path, monkeypatch):
    ext_dir = tmp_path / 'ext'
    ext_dir.mkdir()
    outside = tmp_path / 'other' / 'tofu_memory.abi3.so'
    outside.parent.mkdir()
    outside.write_bytes(b'x')

    fake_mod = types.SimpleNamespace(__file__=str(outside), tokenize=lambda _s: ['rust', 'memory', '中文'])
    monkeypatch.setattr(bne.importlib, 'import_module', lambda _name: fake_mod)
    with pytest.raises(RuntimeError, match='resolved outside ext_dir'):
        bne._run_smoke_probe_in_process(bne.EXTENSIONS_BY_NAME['tofu-memory'], ext_dir)


def test_install_extensions_requires_explicit_existing_dirs_and_copies_atomically(tmp_path):
    ext_dir = tmp_path / 'staged'
    site_dir = tmp_path / 'site-packages'
    ext_dir.mkdir()
    site_dir.mkdir()

    mem_name = bne._staged_extension_filename('tofu_memory', abi3=True)
    (ext_dir / mem_name).write_bytes(b'mem-so')

    search_leaf = bne._staged_extension_filename('_native', abi3=True)
    (ext_dir / 'tofu_search').mkdir()
    (ext_dir / 'tofu_search' / '__init__.py').write_text('# pkg\n', encoding='utf-8')
    (ext_dir / 'tofu_search' / search_leaf).write_bytes(b'search-so')

    (ext_dir / 'tofu_repo_kernel').mkdir()
    (ext_dir / 'tofu_repo_kernel' / '__init__.py').write_text('# rk\n', encoding='utf-8')
    (ext_dir / 'tofu_repo_kernel' / 'build.json').write_text('{"format":"tofu.repo-kernel-build/v1"}\n', encoding='utf-8')

    with pytest.raises(FileNotFoundError, match='target site-packages'):
        bne.install_extensions(ext_dir, tmp_path / 'does-not-exist', bne.select_extensions(['tofu-memory']))

    result = bne.install_extensions(
        ext_dir,
        site_dir,
        bne.select_extensions(['tofu-memory', 'tofu-search', 'tofu-repo-kernel']),
    )
    assert len(result['installed']) == 3
    assert (site_dir / mem_name).read_bytes() == b'mem-so'
    assert (site_dir / 'tofu_search' / search_leaf).read_bytes() == b'search-so'
    assert (site_dir / 'tofu_repo_kernel' / 'build.json').is_file()


def test_maturin_wheel_extract_and_package_layout_install(tmp_path):
    import zipfile

    wheel = tmp_path / 'tofu_memory-0.1.0-cp310-abi3-linux_x86_64.whl'
    binary_name = bne._staged_extension_filename('tofu_memory', abi3=True)
    with zipfile.ZipFile(wheel, 'w') as archive:
        archive.writestr('tofu_memory/__init__.py', 'from .tofu_memory import *\n')
        archive.writestr(f'tofu_memory/{binary_name}', b'\x7fELFwheel')
        archive.writestr('tofu_memory-0.1.0.dist-info/METADATA', 'Name: tofu-memory\n')

    staged = tmp_path / 'staged'
    staged.mkdir()
    extracted = bne._extract_wheel_into(wheel, staged)
    assert f'tofu_memory/{binary_name}' in extracted
    assert not (staged / 'tofu_memory-0.1.0.dist-info').exists()

    spec = bne.EXTENSIONS_BY_NAME['tofu-memory']
    assert bne._find_extracted_binary(extracted, spec) == f'tofu_memory/{binary_name}'

    site_dir = tmp_path / 'site-packages'
    site_dir.mkdir()
    result = bne.install_extensions(staged, site_dir, (spec,))
    assert len(result['installed']) == 1
    assert (site_dir / 'tofu_memory' / binary_name).read_bytes() == b'\x7fELFwheel'


def test_cli_argument_guards_refuse_missing_required_paths():
    with pytest.raises(SystemExit) as exc:
        bne.main(['--build'])
    assert exc.value.code == 2

    with pytest.raises(SystemExit) as exc:
        bne.main(['--verify'])
    assert exc.value.code == 2

    with pytest.raises(SystemExit) as exc:
        bne.main(['--install-into', '/tmp'])
    assert exc.value.code == 2


def test_script_has_no_hardware_caps_and_is_allowlisted_in_gitignore():
    source = (ROOT / 'scripts/build_native_extensions.py').read_text(encoding='utf-8')
    assert 'cpu_count' not in source
    assert 'sched_getaffinity' not in source
    gitignore = (ROOT / '.gitignore').read_text(encoding='utf-8')
    assert '!/scripts/build_native_extensions.py' in gitignore
