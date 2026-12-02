"""Failures before commit preserve the selected interpreter and configuration."""
import hashlib
import errno
import json
import os
from pathlib import Path
import zipfile

import pytest

from bootstrap_pkg import install_artifacts as artifacts
from bootstrap_pkg import install_transaction as transaction

pytestmark = pytest.mark.unit

RUNTIME = {'python': 'cpython-312', 'platform': 'linux', 'machine': 'x86_64',
           'tags': ['py3-none-any', 'cp312-cp312-manylinux_2_34_x86_64',
                    'cp310-abi3-manylinux_2_34_x86_64']}
MACOS_RUNTIME = {'python': 'cpython-312', 'platform': 'darwin', 'machine': 'aarch64',
                 'tags': ['py3-none-any', 'cp312-cp312-macosx_14_0_arm64',
                          'cp310-abi3-macosx_14_0_arm64']}


def wheel(path, version='0.10.4'):
    path.parent.mkdir(parents=True, exist_ok=True)
    with zipfile.ZipFile(path, 'w') as archive:
        archive.writestr(f'tofu_search-{version}.dist-info/METADATA',
                         f'Name: tofu-search\nVersion: {version}\n')
    return path


def test_required_artifact_absence_is_a_consistency_error(tmp_path):
    (tmp_path / 'requirements.txt').write_text('tofu-search>=0.10.4\n')
    (tmp_path / '.tofu_env.json').write_text('old environment')
    with pytest.raises(ValueError, match='RELEASE CONSISTENCY ERROR'):
        artifacts.prepare_search_wheel(tmp_path, 'unused-python', runtime=RUNTIME)
    assert (tmp_path / '.tofu_env.json').read_text() == 'old environment'


def test_bundled_artifact_is_cached_exactly_and_corruption_fails_closed(tmp_path):
    (tmp_path / 'requirements.txt').write_text('tofu-search>=0.10.4\n')
    original = wheel(tmp_path / 'vendor/tofu_search-0.10.4-py3-none-any.whl')
    cached = artifacts.prepare_search_wheel(tmp_path, 'unused-python', runtime=RUNTIME)
    assert cached.read_bytes() == original.read_bytes()
    receipt = json.loads((cached.parent / 'manifest.json').read_text())
    assert receipt['version'] == '0.10.4'
    assert receipt['sha256'] == hashlib.sha256(cached.read_bytes()).hexdigest()
    assert artifacts.prepare_search_wheel(tmp_path, 'unused-python', runtime=RUNTIME) == cached
    cached.write_bytes(b'corrupt')
    with pytest.raises(ValueError, match='hash mismatch'):
        artifacts.prepare_search_wheel(tmp_path, 'unused-python', runtime=RUNTIME)


def candidate(root):
    prefix = root / '.tofu-envs/new'
    prefix.mkdir(parents=True)
    python = prefix / 'python'
    python.write_text('interpreter')
    (root / '.env').write_text('TOFU_PERSONAL_STORAGE_BACKEND=tofudb\n')
    (root / '.tofu_env.json').write_text('old environment')
    (root / '.tofu-env.pending').write_text('TOFU_PERSONAL_STORAGE_BACKEND=tofudb\nPORT=15000\n')
    (root / '.tofu_env.pending.json').write_text(json.dumps({'env_prefix': str(prefix), 'python': str(python)}))
    return prefix


def test_commit_changes_pointer_only_after_candidate_exists(tmp_path):
    prefix = candidate(tmp_path)
    transaction.commit(tmp_path)
    assert json.loads((tmp_path / '.tofu_env.json').read_text())['env_prefix'] == str(prefix)
    assert 'tofudb' in (tmp_path / '.env').read_text()
    assert not (tmp_path / '.tofu_env.pending.json').exists()


def test_pointer_publication_failure_restores_old_configuration(tmp_path):
    candidate(tmp_path)
    previous = (tmp_path / '.env').read_bytes()
    # Replace .tofu_env.json with a directory so atomic rename over it fails.
    (tmp_path / '.tofu_env.json').unlink()
    (tmp_path / '.tofu_env.json').mkdir()
    with pytest.raises(ValueError):
        transaction.commit(tmp_path)
    assert (tmp_path / '.tofu_env.json').is_dir()
    assert (tmp_path / '.env').read_bytes() == previous
    assert not list(tmp_path.glob('.install-commit-*'))


def test_failed_configuration_commit_cleans_staging_files(tmp_path):
    candidate(tmp_path)
    previous = (tmp_path / '.env').read_bytes()
    # Replace .env with a directory so replacing configuration fails cleanly.
    (tmp_path / '.env').unlink()
    (tmp_path / '.env').mkdir()
    with pytest.raises(ValueError):
        transaction.commit(tmp_path)
    assert not list(tmp_path.glob('.install-commit-*'))
    assert (tmp_path / '.tofu_env.json').read_text() == 'old environment'
    (tmp_path / '.env').rmdir()
    (tmp_path / '.env').write_bytes(previous)


def test_missing_candidate_never_changes_live_configuration(tmp_path):
    prefix = candidate(tmp_path)
    (prefix / 'python').unlink()
    with pytest.raises(ValueError, match='missing'):
        transaction.commit(tmp_path)
    assert (tmp_path / '.tofu_env.json').read_text() == 'old environment'
    assert 'PORT' not in (tmp_path / '.env').read_text()


@pytest.mark.parametrize('escape', ['foreign-python', 'prefix-root', 'prefix-link'])
def test_commit_rejects_candidate_outside_its_environment(tmp_path, escape):
    prefix = candidate(tmp_path)
    marker_path = tmp_path / '.tofu_env.pending.json'
    marker = json.loads(marker_path.read_text())
    if escape == 'foreign-python':
        foreign = tmp_path / 'unrelated-python'
        foreign.write_text('unrelated interpreter')
        marker['python'] = str(foreign)
    elif escape == 'prefix-root':
        marker['env_prefix'] = str(prefix.parent)
    else:
        outside = tmp_path / 'outside'
        prefix.rename(outside)
        prefix.symlink_to(outside, target_is_directory=True)
    marker_path.write_text(json.dumps(marker))
    previous = (tmp_path / '.env').read_bytes()
    with pytest.raises(ValueError, match='Candidate environment'):
        transaction.commit(tmp_path)
    assert (tmp_path / '.tofu_env.json').read_text() == 'old environment'
    assert (tmp_path / '.env').read_bytes() == previous


def test_commit_accepts_venv_interpreter_symlink(tmp_path):
    prefix = candidate(tmp_path)
    base = tmp_path / 'base-python'
    base.write_text('base interpreter')
    (prefix / 'python').unlink()
    (prefix / 'python').symlink_to(base)
    transaction.commit(tmp_path)
    assert json.loads((tmp_path / '.tofu_env.json').read_text())['env_prefix'] == str(prefix)


def test_candidate_cleanup_preserves_selected_and_unlisted_environments(tmp_path):
    selected = candidate(tmp_path)
    transaction.commit(tmp_path)
    failed = selected.parent / 'uv.failed'
    failed.mkdir()
    (failed / 'partial-wheel').write_bytes(b'x' * 1024)
    unlisted = selected.parent / 'uv.previous'
    unlisted.mkdir()
    transaction.discard_candidates(tmp_path, [failed, selected])
    assert not failed.exists()
    assert selected.is_dir() and unlisted.is_dir()
    transaction.discard_candidates(tmp_path, [failed, selected])  # Idempotent.


def test_candidate_cleanup_normalizes_selected_and_candidate_paths(tmp_path):
    selected = candidate(tmp_path)
    transaction.commit(tmp_path)
    alias = tmp_path / 'selected-env'
    alias.symlink_to(selected, target_is_directory=True)
    (tmp_path / '.tofu_env.json').write_text(json.dumps({'env_prefix': str(alias)}))
    candidate_alias = selected.parent / '..' / '.tofu-envs' / selected.name
    transaction.discard_candidates(tmp_path, [candidate_alias])
    assert selected.is_dir()


@pytest.mark.parametrize('unsafe', ['outside', 'symlink', 'invalid-pointer'])
def test_candidate_cleanup_refuses_unproven_ownership(tmp_path, unsafe):
    selected = candidate(tmp_path)
    transaction.commit(tmp_path)
    outside = tmp_path / 'user-environment'
    outside.mkdir()
    target = outside
    if unsafe == 'symlink':
        target = selected.parent / 'uv.link'
        target.symlink_to(outside, target_is_directory=True)
    elif unsafe == 'invalid-pointer':
        target = selected.parent / 'uv.unpublished'
        target.mkdir()
        (tmp_path / '.tofu_env.json').write_text('interrupted marker')
    with pytest.raises(ValueError):
        transaction.discard_candidates(tmp_path, [target])
    assert target.exists() and outside.is_dir() and selected.is_dir()


def test_wheel_prefetch_locks_downloaded_artifacts_without_installing(tmp_path, monkeypatch):
    requirements = tmp_path / 'requirements.txt'
    requirements.write_text('tofu-search==0.10.4\n')
    house = tmp_path / 'wheelhouse'
    calls_log = tmp_path / 'calls.jsonl'
    fake_py = tmp_path / 'fake_python'
    fake_py.write_text(
        '#!/usr/bin/env python3\n'
        'import json, sys, zipfile\n'
        'from pathlib import Path\n'
        f'with open({str(calls_log)!r}, "a", encoding="utf-8") as fh:\n'
        '    fh.write(json.dumps(sys.argv[1:]) + "\\n")\n'
        'args = sys.argv[1:]\n'
        'if "--dry-run" in args:\n'
        '    report = Path(args[args.index("--report") + 1])\n'
        '    report.write_text(json.dumps({"install": [{\n'
        '        "metadata": {"name": "tofu-search", "version": "0.10.4"},\n'
        '        "download_info": {"url": "https://example.invalid/search.whl",\n'
        '                          "archive_info": {"hashes": {"sha256": "a" * 64}}}}]}))\n'
        'elif "wheel" in args:\n'
        '    assert "--require-hashes" in args and "--no-deps" in args\n'
        '    wdir = Path(args[args.index("--wheel-dir") + 1])\n'
        '    with zipfile.ZipFile(wdir / "tofu_search-0.10.4-py3-none-any.whl", "w") as zf:\n'
        '        zf.writestr("tofu_search-0.10.4.dist-info/METADATA", "Name: tofu-search\\nVersion: 0.10.4\\n")\n',
        encoding='utf-8',
    )
    fake_py.chmod(0o755)
    from bootstrap_pkg import python_wheels
    monkeypatch.setattr(python_wheels, 'identity', lambda python: {
        'python': 'cpython-312', 'platform': 'linux', 'machine': 'x86_64',
        'tags': ['py3-none-any']})
    # Hide uv on PATH while keeping tofu resolvable
    tofu_dir = str(Path(artifacts.run_tofu.__globals__['resolve_tofu_binary']()).parent)
    monkeypatch.setenv('PATH', f'{tofu_dir}:/usr/bin:/bin')
    monkeypatch.setenv('TOFU_PYTHON_BUNDLE_NO_DOWNLOAD', '1')
    lock = artifacts.prepare_python_wheels(str(fake_py), requirements, house)
    assert 'tofu-search==0.10.4 --hash=sha256:' in lock.read_text()
    calls = [json.loads(line) for line in calls_log.read_text().splitlines()]
    assert len(calls) == 2 and '--dry-run' in calls[0]


def test_release_manifest_requires_exact_version_and_hash(tmp_path):
    (tmp_path / 'requirements.txt').write_text('tofu-search>=0.10.4\n')
    artifact = wheel(tmp_path / 'vendor/tofu_search-0.10.4-py3-none-any.whl')
    manifest = {'schema': 1, 'artifacts': {'tofu_search': {
        'filename': artifact.name, 'version': '0.10.4', 'sha256': 'a' * 64}}}
    (artifact.parent / 'install-manifest.json').write_text(json.dumps(manifest))
    with pytest.raises(ValueError, match='hash/version mismatch'):
        artifacts.prepare_search_wheel(tmp_path, 'unused-python', runtime=RUNTIME)
    manifest['artifacts']['tofu_search']['sha256'] = hashlib.sha256(artifact.read_bytes()).hexdigest()
    (artifact.parent / 'install-manifest.json').write_text(json.dumps(manifest))
    assert artifacts.prepare_search_wheel(tmp_path, 'unused-python', runtime=RUNTIME).name == artifact.name


def test_manifest_wheel_is_rejected_for_a_foreign_target(tmp_path):
    (tmp_path / 'requirements.txt').write_text('tofu-search>=0.12.28\n')
    artifact = wheel(tmp_path / 'vendor/tofu_search-0.12.28-cp310-abi3-manylinux_2_34_x86_64.whl',
                     version='0.12.28')
    manifest = {'schema': 1, 'artifacts': {'tofu_search': {
        'filename': artifact.name, 'version': '0.12.28',
        'sha256': hashlib.sha256(artifact.read_bytes()).hexdigest()}}}
    (artifact.parent / 'install-manifest.json').write_text(json.dumps(manifest))
    with pytest.raises(ValueError, match='incompatible with target'):
        artifacts.prepare_search_wheel(tmp_path, 'unused-python', runtime=MACOS_RUNTIME)
    assert not (tmp_path / '.tofu-install-cache').exists()
    assert artifacts.prepare_search_wheel(
        tmp_path, 'unused-python', runtime=RUNTIME).name == artifact.name


def test_bundled_selection_skips_foreign_platform_wheels(tmp_path):
    (tmp_path / 'requirements.txt').write_text('tofu-search>=0.12.28\n')
    pure = wheel(tmp_path / 'vendor/tofu_search-0.12.28-py3-none-any.whl', version='0.12.28')
    native = wheel(tmp_path / 'vendor/tofu_search-0.12.29-cp310-abi3-manylinux_2_34_x86_64.whl',
                   version='0.12.29')
    assert artifacts.prepare_search_wheel(
        tmp_path, 'unused-python', runtime=MACOS_RUNTIME).name == pure.name
    assert artifacts.prepare_search_wheel(
        tmp_path, 'unused-python', runtime=RUNTIME).name == native.name


def test_search_cache_is_scoped_by_target(tmp_path):
    (tmp_path / 'requirements.txt').write_text('tofu-search>=0.12.28\n')
    wheel(tmp_path / 'vendor/tofu_search-0.12.28-py3-none-any.whl', version='0.12.28')
    linux = artifacts.prepare_search_wheel(tmp_path, 'unused-python', runtime=RUNTIME)
    macos = artifacts.prepare_search_wheel(tmp_path, 'unused-python', runtime=MACOS_RUNTIME)
    assert linux.name == macos.name
    assert linux.parent != macos.parent
