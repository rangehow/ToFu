"""Executable specification of ``scripts/remote_cargo.py``.

The remote path needs the production pod's Hope queue and DolphinFS. A host
without them must learn exactly what is missing before anything is snapshotted
or submitted; these tests pin that boundary and the pure helpers that prepare
a remote job.
"""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'scripts'))

import remote_cargo  # noqa: E402

pytestmark = pytest.mark.unit


def make_repo(tmp_path: Path) -> Path:
    repo = tmp_path / 'repo'
    (repo / 'packages' / 'demo' / 'src').mkdir(parents=True)
    (repo / 'packages' / 'demo' / 'Cargo.toml').write_text('[workspace]\n')
    (repo / 'packages' / 'demo' / 'src' / 'lib.rs').write_text('')
    subprocess.run(['git', 'init', '-q', str(repo)], check=True)
    return repo


def offline_environment(tmp_path: Path) -> dict[str, str]:
    return {'PATH': str(tmp_path / 'no-tools'), 'HOPE_HOME_DIR': str(tmp_path / 'home')}


def test_remote_prerequisites_report_every_missing_dependency(tmp_path: Path):
    repo = make_repo(tmp_path)

    missing = remote_cargo.remote_prerequisites(repo / '.git', offline_environment(tmp_path))

    assert len(missing) == 4
    assert any('Hope CLI is not on PATH' in item for item in missing)
    assert any('no Hope token' in item for item in missing)
    assert any('is not on DolphinFS' in item for item in missing)
    assert any('zstd' in item and 'DolphinFS' in item for item in missing)


def test_run_refuses_before_snapshotting_and_names_the_local_fallback(tmp_path: Path):
    repo = make_repo(tmp_path)

    with pytest.raises(remote_cargo.RemoteCargoError) as caught:
        remote_cargo.run(repo / 'packages' / 'demo', ['test', '--offline'],
                         offline_environment(tmp_path))

    message = str(caught.value)
    assert 'remote cargo is unavailable on this host' in message
    assert 'No cargo command ran' in message
    assert 'direct local run in one crate directory' in message
    assert 'docs/RUST_BUILDS.md, "When remote builds are unavailable"' in message
    assert not (repo / '.git' / remote_cargo.STATE_DIRECTORY).exists()


def test_main_returns_125_for_a_refusal(monkeypatch: pytest.MonkeyPatch, capsys):
    def refuse(*_args, **_kwargs):
        raise remote_cargo.RemoteCargoError('remote cargo is unavailable on this host')

    monkeypatch.setattr(remote_cargo, 'run', refuse)

    assert remote_cargo.main(['-C', '.', 'test', '--offline']) == 125
    assert 'remote-cargo: remote cargo is unavailable on this host' in capsys.readouterr().err


def test_snapshot_lists_tracked_and_untracked_but_not_ignored_or_deleted(tmp_path: Path):
    repo = make_repo(tmp_path)
    (repo / 'tracked.txt').write_text('tracked')
    (repo / 'deleted.txt').write_text('deleted')
    subprocess.run(['git', '-C', str(repo), 'add', 'tracked.txt', 'deleted.txt'], check=True)
    (repo / 'untracked.txt').write_text('untracked')
    (repo / '.gitignore').write_text('ignored.txt\n')
    (repo / 'ignored.txt').write_text('ignored')
    (repo / 'deleted.txt').unlink()

    names = remote_cargo.snapshot_paths(repo)

    assert 'tracked.txt' in names
    assert 'untracked.txt' in names
    assert 'ignored.txt' not in names
    assert 'deleted.txt' not in names


def test_forwarded_environment_keeps_cargo_values_but_not_job_owned_keys():
    forwarded = remote_cargo.forwarded_environment({
        'CARGO_INCREMENTAL': '0', 'CARGO_HOME': '/caller/cargo',
        'CARGO_TARGET_DIR': '/caller/target', 'RUSTFLAGS': '-D warnings',
        'RUSTUP_HOME': '/caller/rustup', 'RUSTC': '/caller/rustc',
        'PATH': '/bin', 'TOFU_DB_PATH': '/owner/data',
    })

    assert forwarded == {'CARGO_INCREMENTAL': '0', 'RUSTFLAGS': '-D warnings'}


@pytest.mark.parametrize('value', ['/absolute/tool', '../escape', 'release/../../tool', 'bad\nname'])
def test_post_build_paths_must_be_normalized_and_relative(value: str):
    with pytest.raises(argparse.ArgumentTypeError):
        remote_cargo.post_build_path(value)


def test_post_build_path_accepts_a_normalized_relative_path():
    assert remote_cargo.post_build_path('release/tool') == 'release/tool'


def test_seed_identity_covers_the_lockfile_toolchain_and_environment(tmp_path: Path):
    repo = make_repo(tmp_path)
    crate = repo / 'packages' / 'demo'
    (repo / 'Cargo.lock').write_text('version = 4\n')
    forwarded = {'RUSTFLAGS': '-D warnings'}

    family, baseline = remote_cargo.seed_identity(
        'packages/demo', ['test', '--offline'], crate, repo, 'tool-a', forwarded)

    assert family == 'packages_demo--test--dev'
    assert remote_cargo.seed_identity(
        'packages/demo', ['test', '--offline'], crate, repo, 'tool-a', forwarded)[1] == baseline
    assert remote_cargo.seed_identity(
        'packages/demo', ['test', '--offline'], crate, repo, 'tool-b', forwarded)[1] != baseline
    assert remote_cargo.seed_identity(
        'packages/demo', ['test', '--offline'], crate, repo, 'tool-a',
        {'RUSTFLAGS': '-D warnings', 'CARGO_INCREMENTAL': '0'})[1] != baseline
    (repo / 'Cargo.lock').write_text('version = 4\n# changed\n')
    assert remote_cargo.seed_identity(
        'packages/demo', ['test', '--offline'], crate, repo, 'tool-a', forwarded)[1] != baseline
