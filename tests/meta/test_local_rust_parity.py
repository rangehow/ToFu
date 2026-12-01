"""Local source-bound Rust build-and-parity runner contract tests.

Every test runs against a disposable temporary Git repository and a fake
``cargo`` executable: no test compiles real Rust, accesses the network, or
mutates the host repository, host HOME, or any shared Cargo target directory.
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys

import pytest

from scripts import local_rust_parity as runner

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / 'scripts/local_rust_parity.py'
pytestmark = pytest.mark.unit


def _git(repo: Path, *args: str) -> str:
    result = subprocess.run(
        ['git', *args],
        cwd=repo,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=True,
    )
    return result.stdout.strip()


def _init_fixture_repo(repo: Path, *, crate_rel: str = 'packages/tofu-core-rs',
                       bin_name: str = 'tofu-engine', marker: str = 'v1') -> tuple[str, str]:
    repo.mkdir(parents=True, exist_ok=True)
    _git(repo, 'init')
    _git(repo, 'config', 'user.email', 'test@tofu.local')
    _git(repo, 'config', 'user.name', 'ToFu Test')

    crate_dir = repo / crate_rel
    (crate_dir / 'src').mkdir(parents=True, exist_ok=True)
    (crate_dir / 'Cargo.toml').write_text(
        f'[package]\nname = "{crate_dir.name}"\nversion = "0.1.0"\n',
        encoding='utf-8',
    )
    (crate_dir / 'Cargo.lock').write_text('# lock\n', encoding='utf-8')
    (crate_dir / 'src' / 'main.rs').write_text(f'// marker={marker}\nfn main() {{}}\n', encoding='utf-8')

    (repo / 'lib').mkdir(exist_ok=True)
    (repo / 'lib' / '__init__.py').write_text(f'MARKER = {marker!r}\n', encoding='utf-8')

    oracle_script = repo / 'oracle.py'
    oracle_script.write_text(
        'import hashlib, json, os, pathlib, sys\n'
        'import lib\n'
        'binary = pathlib.Path(sys.argv[1])\n'
        'out_path = pathlib.Path(sys.argv[2])\n'
        'mode = sys.argv[3] if len(sys.argv) > 3 else "ok"\n'
        'binary_sha = hashlib.sha256(binary.read_bytes()).hexdigest()\n'
        'payload = {\n'
        '    "cwd": os.getcwd(),\n'
        '    "lib_file": os.path.realpath(lib.__file__),\n'
        '    "lib_marker": lib.MARKER,\n'
        '    "binary": str(binary),\n'
        '    "binary_sha256": binary_sha,\n'
        '    "env": {\n'
        '        k: os.environ.get(k)\n'
        '        for k in (\n'
        '            "HOME", "TMPDIR", "PYTHONPATH", "PYTHONDONTWRITEBYTECODE",\n'
        '            "TOFU_RUN_SERVER", "TOFU_REMOTE_PYTHON", "TOFU_REMOTE_SOURCE_COMMIT",\n'
        '            "TOFU_REMOTE_SOURCE_TREE", "TOFU_REMOTE_SOURCE_SHA256",\n'
        '            "TOFU_REMOTE_BINARY_SHA256", "TOFU_TEST_SQL_AUTHORITY_BIN",\n'
        '            "TOFU_CORE_RS_BIN", "TOFU_CUSTOM_BIN", "HOST_SECRET_SHOULD_NOT_LEAK",\n'
        '        )\n'
        '    },\n'
        '    "argv": sys.argv[1:],\n'
        '}\n'
        'out_path.write_text(json.dumps(payload, sort_keys=True), encoding="utf-8")\n'
        'if mode == "readonly":\n'
        '    ro = pathlib.Path(os.environ["TMPDIR"]) / "locked-dir"\n'
        '    ro.mkdir()\n'
        '    (ro / "file").write_text("x", encoding="utf-8")\n'
        '    ro.chmod(0o555)\n'
        'elif mode == "tamper":\n'
        '    binary.write_bytes(b"#!/bin/sh\\necho tampered\\n")\n'
        'elif mode.startswith("fail:"):\n'
        '    sys.exit(int(mode.split(":", 1)[1]))\n'
        'sys.exit(0)\n',
        encoding='utf-8',
    )

    _git(repo, 'add', '.')
    _git(repo, 'commit', '-m', f'fixture {marker}')
    return _git(repo, 'rev-parse', 'HEAD'), _git(repo, 'rev-parse', 'HEAD^{tree}')


@pytest.fixture
def harness(tmp_path: Path):
    repo = tmp_path / 'repo'
    commit_sha, tree_sha = _init_fixture_repo(repo)

    # Host-side sentinels that must never be mutated by any runner invocation.
    host_crate_target = repo / 'packages' / 'tofu-core-rs' / 'target'
    host_crate_target.mkdir(parents=True)
    host_target_sentinel = host_crate_target / 'keep'
    host_target_sentinel.write_text('host-crate-target-untouched', encoding='utf-8')
    # Ignore target/ in fixture repo just like the real repo.
    (repo / '.gitignore').write_text('target/\n', encoding='utf-8')
    _git(repo, 'add', '.gitignore')
    _git(repo, 'commit', '-m', 'ignore target/')
    commit_sha = _git(repo, 'rev-parse', 'HEAD')
    tree_sha = _git(repo, 'rev-parse', 'HEAD^{tree}')

    caller_target = tmp_path / 'caller-target'
    caller_target.mkdir()
    (caller_target / 'keep').write_text('caller-target-untouched', encoding='utf-8')

    host_home = tmp_path / 'host-home'
    host_home.mkdir()
    (host_home / 'keep').write_text('host-home-untouched', encoding='utf-8')

    scratch_tmp = tmp_path / 'scratch-tmp'
    scratch_tmp.mkdir()

    fake_bin = tmp_path / 'fake-bin'
    fake_bin.mkdir()
    cargo_log = tmp_path / 'cargo-calls.jsonl'
    fake_cargo = fake_bin / 'cargo'
    fake_cargo.write_text(
        f'#!{sys.executable}\n'
        'import hashlib, json, os, pathlib, sys\n'
        'argv = sys.argv[1:]\n'
        'cwd = pathlib.Path.cwd()\n'
        'target_dir = pathlib.Path(os.environ["CARGO_TARGET_DIR"])\n'
        'src_bytes = (cwd / "src" / "main.rs").read_bytes()\n'
        'with open(os.environ["FAKE_CARGO_LOG"], "a", encoding="utf-8") as log:\n'
        '    log.write(json.dumps({\n'
        '        "argv": argv,\n'
        '        "cwd": str(cwd),\n'
        '        "target_dir": str(target_dir),\n'
        '        "tmpdir": os.environ.get("TMPDIR"),\n'
        '        "src_sha256": hashlib.sha256(src_bytes).hexdigest(),\n'
        '    }) + "\\n")\n'
        'rc = int(os.environ.get("FAKE_CARGO_RC", "0"))\n'
        'if rc != 0:\n'
        '    sys.stderr.write("fake cargo build failed\\n")\n'
        '    sys.exit(rc)\n'
        'profile = "release" if ("--release" in argv or "-r" in argv) else "debug"\n'
        'if "--profile" in argv:\n'
        '    profile = argv[argv.index("--profile") + 1]\n'
        'bin_name = argv[argv.index("--bin") + 1] if "--bin" in argv else "tofu-engine"\n'
        'out_dir = target_dir / profile\n'
        'out_dir.mkdir(parents=True, exist_ok=True)\n'
        'out_file = out_dir / bin_name\n'
        'mode = os.environ.get("FAKE_CARGO_MODE", "ok")\n'
        'if mode == "missing":\n'
        '    sys.exit(0)\n'
        'out_file.write_bytes(b"#!/bin/sh\\n# built:" + src_bytes)\n'
        'out_file.chmod(0o644 if mode == "nonexec" else 0o755)\n'
        'sys.exit(0)\n',
        encoding='utf-8',
    )
    fake_cargo.chmod(0o755)

    base_env = {
        'PATH': f'{fake_bin}{os.pathsep}{os.environ["PATH"]}',
        'HOME': str(host_home),
        'TMPDIR': str(scratch_tmp),
        'CARGO_TARGET_DIR': str(caller_target),
        'FAKE_CARGO_LOG': str(cargo_log),
        'HOST_SECRET_SHOULD_NOT_LEAK': 'top-secret-token',
    }

    def run_cli(cli_args: list[str], **env_updates: str):
        env = {**base_env, **env_updates}
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), *cli_args],
            cwd=repo,
            env=env,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        calls = (
            [json.loads(line) for line in cargo_log.read_text(encoding='utf-8').splitlines()]
            if cargo_log.exists() else []
        )
        # Invariant across every run: host targets and host HOME are never modified.
        assert host_target_sentinel.read_text(encoding='utf-8') == 'host-crate-target-untouched'
        assert (caller_target / 'keep').read_text(encoding='utf-8') == 'caller-target-untouched'
        assert (host_home / 'keep').read_text(encoding='utf-8') == 'host-home-untouched'
        assert set(p.name for p in host_home.iterdir()) == {'keep'}
        return proc, calls

    return {
        'repo': repo,
        'commit_sha': commit_sha,
        'tree_sha': tree_sha,
        'scratch_tmp': scratch_tmp,
        'cargo_log': cargo_log,
        'run_cli': run_cli,
    }


def _assert_receipt_schema(receipt: dict, *, expected_clean: bool) -> None:
    required_keys = {
        'schema',
        'provenance_kind',
        'isolation_claim',
        'commit_sha',
        'tree_sha',
        'archive_sha256',
        'crate_dir',
        'profile',
        'binary_relpath',
        'binary_sha256',
        'clean_tree',
        'cargo_command',
        'build_exit_code',
        'command',
        'exit_code',
        'elapsed_seconds',
        'temp_dir_retained',
    }
    assert required_keys <= set(receipt)
    assert receipt['schema'] == 'tofu.local-rust-parity-receipt/v1'
    assert receipt['provenance_kind'] == 'local-source-bound'
    assert 'no os/container' in receipt['isolation_claim'].lower()
    assert len(receipt['commit_sha']) == 40
    assert len(receipt['tree_sha']) == 40
    assert len(receipt['archive_sha256']) == 64
    assert receipt['clean_tree'] is expected_clean
    assert isinstance(receipt['command'], list) and receipt['command']
    assert isinstance(receipt['exit_code'], int)
    assert isinstance(receipt['elapsed_seconds'], (int, float)) and receipt['elapsed_seconds'] >= 0


def test_clean_tree_source_bound_run_binds_hashes_isolates_env_and_cleans_temp(harness, tmp_path: Path):
    oracle_out = tmp_path / 'oracle-out.json'
    receipt_path = tmp_path / 'receipt.json'
    proc, calls = harness['run_cli']([
        '--crate-dir', 'packages/tofu-core-rs',
        '--bin', 'tofu-engine',
        '--binary-env', 'TOFU_CUSTOM_BIN',
        '--receipt', str(receipt_path),
        '--oracle-cmd', '{python}', 'oracle.py', '{binary}', str(oracle_out), 'readonly',
    ])
    assert proc.returncode == 0, proc.stderr
    assert len(calls) == 1
    assert calls[0]['argv'] == ['build', '--locked', '--offline', '--release', '--bin', 'tofu-engine']
    assert Path(calls[0]['cwd']).is_relative_to(harness['scratch_tmp'])
    assert Path(calls[0]['target_dir']).is_relative_to(harness['scratch_tmp'])
    assert not Path(calls[0]['cwd']).is_relative_to(harness['repo'])

    receipt = json.loads(receipt_path.read_text(encoding='utf-8'))
    _assert_receipt_schema(receipt, expected_clean=True)
    assert receipt['commit_sha'] == harness['commit_sha']
    assert receipt['tree_sha'] == harness['tree_sha']
    assert receipt['binary_relpath'] == 'release/tofu-engine'
    assert receipt['exit_code'] == 0
    assert receipt['build_exit_code'] == 0
    assert receipt['temp_dir_retained'] is False
    assert len(receipt['binary_sha256']) == 64

    observed = json.loads(oracle_out.read_text(encoding='utf-8'))
    assert observed['binary_sha256'] == receipt['binary_sha256']
    assert observed['lib_marker'] == 'v1'
    assert observed['lib_file'].startswith(observed['cwd'] + os.sep)
    assert not observed['lib_file'].startswith(str(harness['repo']))
    assert observed['env']['TOFU_REMOTE_SOURCE_COMMIT'] == harness['commit_sha']
    assert observed['env']['TOFU_REMOTE_SOURCE_TREE'] == harness['tree_sha']
    assert observed['env']['TOFU_REMOTE_SOURCE_SHA256'] == receipt['archive_sha256']
    assert observed['env']['TOFU_REMOTE_BINARY_SHA256'] == receipt['binary_sha256']
    assert observed['env']['TOFU_REMOTE_PYTHON'] == os.path.abspath(sys.executable)
    assert observed['env']['TOFU_CORE_RS_BIN'] == observed['binary']
    assert observed['env']['TOFU_CUSTOM_BIN'] == observed['binary']
    assert observed['env']['TOFU_TEST_SQL_AUTHORITY_BIN'] is None
    assert observed['env']['PYTHONPATH'] == observed['cwd']
    assert observed['env']['TOFU_RUN_SERVER'] == '0'
    assert observed['env']['HOST_SECRET_SHOULD_NOT_LEAK'] is None
    assert Path(observed['env']['HOME']).is_relative_to(harness['scratch_tmp'])
    assert Path(observed['env']['TMPDIR']).is_relative_to(harness['scratch_tmp'])

    # Temp directory must be removed completely on exit (even with a 0o555 child dir).
    assert list(harness['scratch_tmp'].iterdir()) == []


@pytest.mark.parametrize('dirty_kind', ['modified', 'staged', 'untracked'])
def test_refuses_dirty_working_tree_before_cargo_or_temp_creation(harness, tmp_path: Path, dirty_kind: str):
    repo = harness['repo']
    if dirty_kind == 'modified':
        (repo / 'lib' / '__init__.py').write_text('MARKER = "dirty"\n', encoding='utf-8')
    elif dirty_kind == 'staged':
        (repo / 'lib' / '__init__.py').write_text('MARKER = "staged"\n', encoding='utf-8')
        _git(repo, 'add', 'lib/__init__.py')
    else:
        (repo / 'stray.txt').write_text('untracked\n', encoding='utf-8')

    oracle_out = tmp_path / 'oracle-out.json'
    receipt_path = tmp_path / 'receipt.json'
    proc, calls = harness['run_cli']([
        '--crate-dir', 'packages/tofu-core-rs',
        '--bin', 'tofu-engine',
        '--receipt', str(receipt_path),
        '--oracle-cmd', '{python}', 'oracle.py', '{binary}', str(oracle_out),
    ])
    assert proc.returncode == 125
    assert 'dirty git working tree' in proc.stderr.lower()
    assert '--allow-dirty' in proc.stderr
    assert calls == []
    assert not oracle_out.exists()
    assert not receipt_path.exists()
    assert list(harness['scratch_tmp'].iterdir()) == []


def test_allow_dirty_archives_committed_head_only_and_marks_non_certifying(harness, tmp_path: Path):
    repo = harness['repo']
    (repo / 'lib' / '__init__.py').write_text('MARKER = "uncommitted-edit"\n', encoding='utf-8')
    (repo / 'packages' / 'tofu-core-rs' / 'src' / 'main.rs').write_text(
        '// dirty-edit-must-not-compile\nfn main() {}\n', encoding='utf-8',
    )

    oracle_out = tmp_path / 'oracle-out.json'
    receipt_path = tmp_path / 'receipt.json'
    proc, calls = harness['run_cli']([
        '--allow-dirty',
        '--crate-dir', 'packages/tofu-core-rs',
        '--bin', 'tofu-engine',
        '--receipt', str(receipt_path),
        '--', '{python}', 'oracle.py', '{binary}', str(oracle_out),
    ])
    assert proc.returncode == 0, proc.stderr
    assert len(calls) == 1
    assert 'non-certifying' in proc.stderr.lower()

    receipt = json.loads(receipt_path.read_text(encoding='utf-8'))
    _assert_receipt_schema(receipt, expected_clean=False)

    observed = json.loads(oracle_out.read_text(encoding='utf-8'))
    # Snapshot must still carry committed HEAD ('v1'), NEVER the dirty working tree edit.
    assert observed['lib_marker'] == 'v1'
    # Binary and archive digests remain bound, but clean commit/tree vars are withheld so
    # require_clean=True gates refuse to certify a dirty run.
    assert observed['env']['TOFU_REMOTE_BINARY_SHA256'] == receipt['binary_sha256']
    assert observed['env']['TOFU_REMOTE_SOURCE_SHA256'] == receipt['archive_sha256']
    assert observed['env']['TOFU_REMOTE_SOURCE_COMMIT'] is None
    assert observed['env']['TOFU_REMOTE_SOURCE_TREE'] is None
    # Host dirty files remain untouched in the working tree.
    assert 'uncommitted-edit' in (repo / 'lib' / '__init__.py').read_text(encoding='utf-8')


def test_git_archive_sha256_is_deterministic_across_runs_and_changes_on_new_commit(harness, tmp_path: Path):
    out1, r1 = tmp_path / 'o1.json', tmp_path / 'r1.json'
    out2, r2 = tmp_path / 'o2.json', tmp_path / 'r2.json'
    for out_path, receipt_path in ((out1, r1), (out2, r2)):
        proc, _ = harness['run_cli']([
            '--crate-dir', 'packages/tofu-core-rs',
            '--bin', 'tofu-engine',
            '--receipt', str(receipt_path),
            '--oracle-cmd', f'{{python}} oracle.py {{binary}} {out_path}',
        ])
        assert proc.returncode == 0, proc.stderr

    first = json.loads(r1.read_text(encoding='utf-8'))
    second = json.loads(r2.read_text(encoding='utf-8'))
    assert first['commit_sha'] == second['commit_sha']
    assert first['tree_sha'] == second['tree_sha']
    assert first['archive_sha256'] == second['archive_sha256']
    assert first['binary_sha256'] == second['binary_sha256']

    # Verify archive_sha256 matches raw `git archive --format=tar HEAD`.
    raw_archive = subprocess.run(
        ['git', 'archive', '--format=tar', first['commit_sha']],
        cwd=harness['repo'],
        stdout=subprocess.PIPE,
        check=True,
    ).stdout
    assert first['archive_sha256'] == hashlib.sha256(raw_archive).hexdigest()

    # Make a second commit and confirm commit, tree, archive, and binary hashes all update.
    repo = harness['repo']
    (repo / 'packages' / 'tofu-core-rs' / 'src' / 'main.rs').write_text(
        '// marker=v2\nfn main() {}\n', encoding='utf-8',
    )
    _git(repo, 'add', 'packages/tofu-core-rs/src/main.rs')
    _git(repo, 'commit', '-m', 'bump to v2')

    out3, r3 = tmp_path / 'o3.json', tmp_path / 'r3.json'
    proc3, _ = harness['run_cli']([
        '--crate-dir', 'packages/tofu-core-rs',
        '--bin', 'tofu-engine',
        '--receipt', str(r3),
        '--oracle-cmd', '{python}', 'oracle.py', '{binary}', str(out3),
    ])
    assert proc3.returncode == 0, proc3.stderr
    third = json.loads(r3.read_text(encoding='utf-8'))
    assert third['commit_sha'] != first['commit_sha']
    assert third['tree_sha'] != first['tree_sha']
    assert third['archive_sha256'] != first['archive_sha256']
    assert third['binary_sha256'] != first['binary_sha256']


def test_failing_oracle_exit_code_propagates_with_receipt_and_temp_cleanup(harness, tmp_path: Path):
    oracle_out = tmp_path / 'oracle-out.json'
    receipt_path = tmp_path / 'receipt.json'
    proc, _ = harness['run_cli']([
        '--crate-dir', 'packages/tofu-core-rs',
        '--bin', 'tofu-engine',
        '--receipt', str(receipt_path),
        '--oracle-cmd', '{python}', 'oracle.py', '{binary}', str(oracle_out), 'fail:42',
    ])
    assert proc.returncode == 42
    receipt = json.loads(receipt_path.read_text(encoding='utf-8'))
    _assert_receipt_schema(receipt, expected_clean=True)
    assert receipt['build_exit_code'] == 0
    assert receipt['exit_code'] == 42
    assert list(harness['scratch_tmp'].iterdir()) == []


def test_failing_cargo_build_skips_oracle_writes_receipt_and_cleans_temp(harness, tmp_path: Path):
    oracle_out = tmp_path / 'oracle-out.json'
    receipt_path = tmp_path / 'receipt.json'
    proc, calls = harness['run_cli']([
        '--crate-dir', 'packages/tofu-core-rs',
        '--bin', 'tofu-engine',
        '--receipt', str(receipt_path),
        '--oracle-cmd', '{python}', 'oracle.py', '{binary}', str(oracle_out),
    ], FAKE_CARGO_RC='101')
    assert proc.returncode == 101
    assert len(calls) == 1
    assert not oracle_out.exists()
    receipt = json.loads(receipt_path.read_text(encoding='utf-8'))
    assert receipt['build_exit_code'] == 101
    assert receipt['exit_code'] == 101
    assert receipt['binary_sha256'] is None
    assert list(harness['scratch_tmp'].iterdir()) == []


def test_binary_tampering_during_oracle_fails_closed(harness, tmp_path: Path):
    oracle_out = tmp_path / 'oracle-out.json'
    proc, _ = harness['run_cli']([
        '--crate-dir', 'packages/tofu-core-rs',
        '--bin', 'tofu-engine',
        '--oracle-cmd', '{python}', 'oracle.py', '{binary}', str(oracle_out), 'tamper',
    ])
    assert proc.returncode == 125
    assert 'changed or disappeared' in proc.stderr.lower()
    assert list(harness['scratch_tmp'].iterdir()) == []


@pytest.mark.parametrize('cargo_mode', ['missing', 'nonexec'])
def test_missing_or_non_executable_binary_fails_closed(harness, tmp_path: Path, cargo_mode: str):
    oracle_out = tmp_path / 'oracle-out.json'
    proc, _ = harness['run_cli']([
        '--crate-dir', 'packages/tofu-core-rs',
        '--bin', 'tofu-engine',
        '--oracle-cmd', '{python}', 'oracle.py', '{binary}', str(oracle_out),
    ], FAKE_CARGO_MODE=cargo_mode)
    assert proc.returncode == 125
    assert not oracle_out.exists()
    assert list(harness['scratch_tmp'].iterdir()) == []


def test_stdout_receipt_and_keep_temp_and_sql_authority_env_binding(tmp_path: Path):
    repo = tmp_path / 'sql-repo'
    commit_sha, tree_sha = _init_fixture_repo(
        repo, crate_rel='packages/tofu-sql-authority', bin_name='tofu-sql-authority', marker='sql-v1',
    )
    scratch = tmp_path / 'scratch'
    scratch.mkdir()
    fake_bin = tmp_path / 'bin'
    fake_bin.mkdir()
    fake_cargo = fake_bin / 'cargo'
    fake_cargo.write_text(
        f'#!{sys.executable}\n'
        'import os, pathlib, sys\n'
        'target = pathlib.Path(os.environ["CARGO_TARGET_DIR"]) / "debug"\n'
        'target.mkdir(parents=True, exist_ok=True)\n'
        'out = target / "tofu-sql-authority"\n'
        'out.write_bytes(b"#!/bin/sh\\necho sql\\n")\n'
        'out.chmod(0o755)\n',
        encoding='utf-8',
    )
    fake_cargo.chmod(0o755)
    oracle_out = tmp_path / 'sql-oracle.json'

    proc = subprocess.run(
        [
            sys.executable, str(SCRIPT),
            '--repo', str(repo),
            '--crate-dir', 'packages/tofu-sql-authority',
            '--bin', 'tofu-sql-authority',
            '--profile', 'dev',
            '--cargo-arg', '--features',
            '--cargo-arg', 'extra',
            '--keep-temp',
            '--oracle-cmd', '{python}', 'oracle.py', '{binary}', str(oracle_out),
        ],
        cwd=tmp_path,
        env={
            'PATH': f'{fake_bin}{os.pathsep}{os.environ["PATH"]}',
            'HOME': str(tmp_path),
            'TMPDIR': str(scratch),
        },
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    assert proc.returncode == 0, proc.stderr
    receipt = json.loads(proc.stdout)
    _assert_receipt_schema(receipt, expected_clean=True)
    assert receipt['commit_sha'] == commit_sha
    assert receipt['tree_sha'] == tree_sha
    assert receipt['binary_relpath'] == 'debug/tofu-sql-authority'
    assert receipt['cargo_command'] == [
        'cargo', 'build', '--locked', '--offline', '--bin', 'tofu-sql-authority', '--features', 'extra',
    ]
    assert receipt['temp_dir_retained'] is True
    kept = Path(receipt['temp_dir'])
    assert kept.is_dir() and kept.is_relative_to(scratch)
    assert (kept / 'snapshot.tar').is_file()

    observed = json.loads(oracle_out.read_text(encoding='utf-8'))
    assert observed['env']['TOFU_TEST_SQL_AUTHORITY_BIN'] == observed['binary']
    assert observed['env']['TOFU_CORE_RS_BIN'] is None


@pytest.mark.parametrize('bad_argv,fragment', [
    (['--crate-dir', '../escape', '--bin', 'x', '--oracle-cmd', 'true'], '..'),
    (['--crate-dir', 'packages/a', '--binary-relpath', '../escape', '--oracle-cmd', 'true'], '..'),
    (['--crate-dir', 'packages/a', '--bin', 'x', '--oracle-cmd', 'true', '--', 'true'], 'not both'),
    (['--crate-dir', 'packages/a', '--bin', 'x'], 'oracle command is required'),
    (['--crate-dir', 'packages/a', '--oracle-cmd', 'true'], 'either --bin or --binary-relpath'),
])
def test_parse_args_rejects_invalid_invocations(bad_argv: list[str], fragment: str):
    with pytest.raises(runner.ParityRunnerError, match=fragment.replace('..', r'\.\.')):
        runner.parse_args(bad_argv)
