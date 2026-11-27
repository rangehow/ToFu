"""scripts/engine_certify.py: one command runs the engine gate and publishes a write-once record.

The gate's checks run real engines, Cargo and a 4,096-segment fixture; these
specifications cover what decides a certification without them: the pass
criteria GATE-PUBLISH-CARRY confirmed (clean stop, drill legs, flake rerun),
hard-link snapshots that never touch the fixture, publication the restart
preflight's reader accepts exactly once, and refusals before any work.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

import pytest

from scripts.engine_certification import gate
from serverctl_pkg import engine_certification as certification
from serverctl_pkg import native_engine as engines
from tests.server.test_engine_certification_gate import make_engine_tree
from tests.server.test_native_engine_update import binary

pytestmark = pytest.mark.unit

# Junit cases the gate fixtures name under tmp_path, not repository files.
_AUDIT_SYNTHETIC_REPO_PATHS = {'tests/server/test_a.py', 'tests/server/test_b.py', 'tests/storage/test_c.py'}

SHUTDOWN_DONE = ('{"level":"info","message":"step=authority_checkpoint state=done elapsed_ms=809",'
                 '"source":"tofu-db","target":"shutdown_timing"}')
KILLED_STOP = 'Storage stop step=child_exit state=timeout pid=114930 elapsed_s=10.000; killing child'


@pytest.mark.parametrize('log, wal, seed, ok', [
    (f'seed ready\n{SHUTDOWN_DONE}\nloadtest done', {'active-0000000000000015.wal': 0}, True, True),
    (f'seed ready\n{KILLED_STOP}', {'active-0000000000000006.wal': 608668661}, True, False),
    (f'{SHUTDOWN_DONE}\n{KILLED_STOP}', {'active-1.wal': 0}, True, False),
    ('step=authority_checkpoint state=done (not the engine shutdown record)', {'active-1.wal': 0}, True, False),
    (SHUTDOWN_DONE, {'active-1.wal': 4096}, True, False),
    (SHUTDOWN_DONE, {'active-1.wal': 0}, False, False),
])
def test_the_drill_source_must_be_a_demonstrably_clean_stop(log, wal, seed, ok):
    assert gate.clean_stop_verdict(log, wal, seed)[0] is ok


def _drill(**changes):
    probes = {
        'crash': {'rc': 0, 'built_before_kill': False, 'commits': [
            {'label': 'before-first-table'}, {'label': 'during-build-1'}, {'label': 'during-build-2'}]},
        'killstop-candidate': {'rc': 0, 'commits': [{}] * 30,
                               'last_step': 'step=authority_checkpoint state=start'},
        'killstop-deployed': {'rc': 0, 'commits': [{}] * 30,
                              'last_step': 'step=authority_checkpoint state=start'},
    }
    rows = {'clean': ([], 0), 'crash': (['2099-12-01', '2099-12-02', '2099-12-03'], 0),
            'killstop-candidate': ([], 30), 'killstop-deployed': ([], 30)}
    legs = {(source, engine): {
        'serve_rc': 0,
        'serve': {'exit': 0, 'refusal_count': 0, 'write': {'ok': True}, 'sha256': 'f' * 64,
                  'december_2099': december, 'november_2099_rows': november},
        'verify': {'rc': 0, 'verdict': 'ok', 'missing_blocks': 0}}
        for source, (december, november) in rows.items() for engine in ('candidate', 'deployed')}
    for path, value in changes.items():
        target, *keys = path.split('.')
        node = probes[target] if target in probes else legs[tuple(target.split('/'))]
        for key in keys[:-1]:
            node = node[key]
        node[keys[-1]] = value
    return probes, legs


@pytest.mark.parametrize('change', [
    {}, {'crash.built_before_kill': True}, {'crash.rc': 1},
    {'killstop-deployed.last_step': 'step=wal_rotate state=start'},
    {'killstop-candidate.kill_step_never_reached': True},
    {'crash/deployed.serve.sha256': 'e' * 64}, {'clean/candidate.serve.refusal_count': 1},
    {'clean/candidate.serve.write': None}, {'crash/deployed.serve.december_2099': ['2099-12-01']},
    {'killstop-deployed/candidate.serve.november_2099_rows': 29},
    {'killstop-candidate/deployed.verify.missing_blocks': 1}, {'clean/deployed.verify.verdict': 'corrupt'},
    {'clean/deployed.serve_rc': 1},
])
def test_every_drill_leg_shares_one_digest_and_every_acknowledged_write(change):
    ok, summary = gate.drill_verdict(*_drill(**change))
    assert ok is (change == {}), summary


def test_offline_verify_output_is_read_for_its_verdict_and_missing_blocks():
    line = ('format=tofu-db.verify.v1 verdict=ok control_generation=297 payload_segments_ok=4095/4095 '
            'missing_blocks=0 performance=[{"phase":"control"}]')
    assert gate.parse_verify(f'# 2026-11-12 ["tofu-db","verify"]\n{line}') == {'verdict': 'ok', 'missing_blocks': 0}
    assert gate.parse_verify('verify failed before a verdict') == {'verdict': None, 'missing_blocks': None}


def test_only_the_files_owning_failures_or_errors_are_rerun(tmp_path):
    for name in ('tests/server/test_a.py', 'tests/server/test_b.py', 'tests/storage/test_c.py'):
        (tmp_path / name).parent.mkdir(parents=True, exist_ok=True)
        (tmp_path / name).write_text('')
    junit = tmp_path / 'report.xml'
    junit.write_text(
        '<testsuites><testsuite tests="3" failures="1" errors="1" skipped="0">'
        '<testcase classname="tests.server.test_a" name="test_ok"/>'
        '<testcase classname="tests.server.test_b.TestFlow" name="test_x"><failure message="x"/></testcase>'
        '<testcase classname="tests.storage.test_c" name="test_y"><error message="sidecar startup '
        'exceeded its hard timeout"/></testcase>'
        '</testsuite></testsuites>')
    assert gate.failed_test_files(junit, tmp_path) == ['tests/server/test_b.py', 'tests/storage/test_c.py']
    with pytest.raises(ValueError, match='selected test file'):
        gate.failed_test_files(junit, tmp_path, ['tests/server'])
    assert gate.failed_test_files(junit, tmp_path, ['tests/server', 'tests/storage/test_c.py']) == [
        'tests/server/test_b.py', 'tests/storage/test_c.py']


@pytest.mark.parametrize('collection_file, mappable', [('test_b.py', True), ('test_b.broken.py', False)])
def test_real_pytest_junit_maps_or_refuses_a_mixed_collection_error(tmp_path, collection_file, mappable):
    tests = tmp_path / 'tests'
    tests.mkdir()
    (tmp_path / 'pytest.ini').write_text('[pytest]\n')
    (tests / 'test_a.py').write_text('def test_native():\n    assert False\n')
    (tests / collection_file).write_text('raise RuntimeError("synthetic collection error")\n')
    report = tmp_path / 'real-pytest.xml'
    command = [sys.executable, '-m', 'pytest', '-p', 'no:cacheprovider', '--continue-on-collection-errors',
               f'--junitxml={report}', '-q', 'tests']
    result = subprocess.run(command, cwd=tmp_path, env={**os.environ, 'PYTEST_DISABLE_PLUGIN_AUTOLOAD': '1'},
                            capture_output=True, text=True, check=False)
    assert result.returncode == 1, result.stdout + result.stderr
    if mappable:
        assert gate.failed_test_files(report, tmp_path, ['tests']) == ['tests/test_a.py', 'tests/test_b.py']
    else:
        # pytest represents this existing dotted filename as tests.test_b.broken,
        # which the JUnit-to-file mapping cannot distinguish from directories.
        with pytest.raises(ValueError, match='selected test file'):
            gate.failed_test_files(report, tmp_path, ['tests'])


def test_real_pytest_flaky_failure_and_collection_error_recover_on_serial_retry(tmp_path):
    tests = tmp_path / 'tests'
    tests.mkdir()
    (tmp_path / 'pytest.ini').write_text('[pytest]\n')
    (tests / 'test_a.py').write_text(
        'from pathlib import Path\n'
        'def test_native():\n'
        '    marker = Path("flaky-marker")\n'
        '    if not marker.exists():\n'
        '        marker.touch()\n'
        '        assert False\n')
    (tests / 'test_b.py').write_text(
        'from pathlib import Path\n'
        'marker = Path("collection-marker")\n'
        'if not marker.exists():\n'
        '    marker.touch()\n'
        '    raise RuntimeError("synthetic transient collection error")\n'
        'def test_native():\n    pass\n')
    selection = ['tests/test_a.py', 'tests/test_b.py']
    reports = [tmp_path / 'first.xml', tmp_path / 'retry.xml']
    for report, expected in zip(reports, (1, 0)):
        command = [sys.executable, '-m', 'pytest', '-p', 'no:cacheprovider', '--continue-on-collection-errors',
                   f'--junitxml={report}', '-q', *selection]
        result = subprocess.run(command, cwd=tmp_path, env={**os.environ, 'PYTEST_DISABLE_PLUGIN_AUTOLOAD': '1'},
                                capture_output=True, text=True, check=False)
        assert result.returncode == expected, result.stdout + result.stderr
    assert gate.failed_test_files(reports[0], tmp_path, selection) == selection
    gate.require_recovered_testcases(*reports, tmp_path, selection)


@pytest.mark.parametrize('parallel', [False, True], ids=['serial', 'xdist'])
def test_real_pytest_junit_counts_failed_teardown_skips_and_xfails(tmp_path, parallel):
    tests = tmp_path / 'tests'
    tests.mkdir()
    (tmp_path / 'pytest.ini').write_text('[pytest]\n')
    (tests / 'test_counts.py').write_text(
        'import pytest\n'
        '@pytest.fixture\ndef bad_teardown():\n    yield\n    raise RuntimeError("synthetic teardown")\n'
        'def test_failure_and_error(bad_teardown):\n    assert False\n'
        'def test_pass_and_error(bad_teardown):\n    pass\n'
        '@pytest.mark.skip(reason="synthetic")\ndef test_skipped():\n    pass\n'
        '@pytest.mark.xfail(reason="synthetic")\ndef test_xfail():\n    assert False\n')
    report = tmp_path / 'real-pytest.xml'
    workers = ['-p', 'xdist.plugin', '-n', '2'] if parallel else []
    command = [sys.executable, '-m', 'pytest', '-p', 'no:cacheprovider', *workers,
               '--continue-on-collection-errors', f'--junitxml={report}', '-q', 'tests']
    result = subprocess.run(command, cwd=tmp_path, env={**os.environ, 'PYTEST_DISABLE_PLUGIN_AUTOLOAD': '1'},
                            capture_output=True, text=True, check=False)
    assert result.returncode == 1, result.stdout + result.stderr
    assert gate.failed_test_files(report, tmp_path, ['tests']) == ['tests/test_counts.py']


def test_snapshots_hard_link_immutable_files_and_never_touch_the_fixture(tmp_path):
    fixture = tmp_path / 'fixture'
    (fixture / 'payload-segments/00').mkdir(parents=True)
    (fixture / 'blocks').mkdir()
    (fixture / 'payload-segments/00/segment-1').write_bytes(b'segment')
    (fixture / 'blocks/block-1').write_bytes(b'block')
    for name in ('CONTROL', 'LOCK', 'active-0000000000000001.wal'):
        (fixture / name).write_bytes(name.encode())
    copy = tmp_path / 'copy'
    gate.snapshot_authority(fixture, copy)
    assert (copy / 'payload-segments/00/segment-1').stat().st_ino == (fixture / 'payload-segments/00/segment-1').stat().st_ino
    assert (copy / 'blocks/block-1').stat().st_ino == (fixture / 'blocks/block-1').stat().st_ino
    for name in ('CONTROL', 'LOCK', 'active-0000000000000001.wal'):
        assert (copy / name).stat().st_ino != (fixture / name).stat().st_ino
        (copy / name).write_bytes(b'rewritten by the engine')
        assert (fixture / name).read_bytes() == name.encode()


@pytest.fixture
def run(tmp_path, monkeypatch):
    """A certification of a synthetic checkout whose checks are stood in."""
    repo = make_engine_tree(tmp_path / 'repo')
    fixture = tmp_path / 'fixture'
    (fixture / 'payload-segments').mkdir(parents=True)
    (fixture / 'CONTROL').write_bytes(b'control')
    certification_run = gate.Certification(repo, 'c' * 40, fixture, tmp_path / 'work', [], 'spec', ['--fixture', 'x'])
    certification_run.checkout = repo
    certification_run.work.mkdir(parents=True)
    certification_run.evidence.mkdir(parents=True)
    source = engines.source_fingerprint(repo)
    candidate = binary(tmp_path / 'build/tofu-db', source)

    def record(check_id, ok=True):
        certification_run._record(check_id, time.monotonic(), gate._utc(), ok)
        return ok

    def certify(check_id, built, output, _extra):
        output.mkdir()
        shutil.copy2(built, output / 'tofu-db')
        return record(check_id)
    monkeypatch.setattr(certification_run, 'build', lambda: record('build') and candidate)
    monkeypatch.setattr(certification_run, 'certify', certify)
    monkeypatch.setattr(certification_run, 'cargo', lambda: record('cargo-lib') and record('cargo-fastpath'))
    monkeypatch.setattr(certification_run, 'ff_native', lambda engine: record('ff-native'))
    monkeypatch.setattr(certification_run, 'load', lambda engine: record('load') and tmp_path / 'load')
    monkeypatch.setattr(certification_run, 'rollback', lambda *args: record('rollback'))
    certification_run.stand_in = record
    return certification_run, source


def test_a_passing_gate_publishes_exactly_one_record_the_preflight_accepts(run):
    certification_run, source = run
    contract = engines.storage_contract_sha256(certification_run.repo)
    published = certification_run.run(source)
    assert published == certification.record_directory(certification_run.repo, source, contract)
    record, problem = certification.passing_record(certification_run.repo, source, contract)
    assert record is not None, problem
    assert record.commit == 'c' * 40 and record.operator
    assert {check['id'] for check in json.loads(record.certification_file.read_text())['checks']} \
        == set(certification.REQUIRED_CHECKS)
    assert not list(certification.certifications_root(certification_run.repo).glob('.staging-*'))
    with pytest.raises(gate.CertificationError, match='never replaced'):
        gate.publish_record(certification_run.repo, certification_run.work / 'engine',
                            json.loads(record.certification_file.read_text()), 'again')


def test_a_failed_check_records_nothing_and_keeps_its_evidence(run, monkeypatch):
    certification_run, source = run
    monkeypatch.setattr(certification_run, 'load', lambda engine: certification_run.stand_in('load', False) or None)
    monkeypatch.setattr(certification_run, 'rollback', lambda *args: pytest.fail('no drill without a clean source'))
    assert certification_run.run(source) is None
    contract = engines.storage_contract_sha256(certification_run.repo)
    assert not certification.record_directory(certification_run.repo, source, contract).exists()
    result = json.loads((certification_run.evidence / 'result.json').read_text())
    assert result['verdict'] == 'fail'
    assert {check['id']: check['verdict'] for check in result['checks']}['load'] == 'fail'


@pytest.mark.parametrize('inherited_tmpdir', [False, True])
def test_cargo_specs_keep_their_temporary_files_on_the_work_root_never_tmpfs(
        run, tmp_path, monkeypatch, inherited_tmpdir):
    # In a cgroup without swap tmpfs pages cannot be reclaimed: the gate must not fill /dev/shm on the
    # production host while it runs the engine's fsync-heavy library specifications.
    certification_run, _ = run
    tool = tmp_path / 'bin/cargo'
    tool.parent.mkdir()
    tool.write_text('#!/bin/sh\nexit 0\n')
    tool.chmod(0o755)
    certification_run.environment['PATH'] = str(tool.parent)
    # Fastpath keeps the caller's temporary-directory policy; the test must
    # cover both policies without depending on the test runner's environment.
    expected_tmpdir = str(tmp_path) if inherited_tmpdir else None
    certification_run.environment.pop('TMPDIR', None)
    if expected_tmpdir is not None:
        certification_run.environment['TMPDIR'] = expected_tmpdir
    seen = {}

    def run_check(check_id, argv, *, environment=None, **_kwargs):
        temporary = (environment or {}).get('TMPDIR')
        seen[check_id] = temporary
        assert temporary is None or Path(temporary).is_dir()
        log = certification_run.evidence / f'{check_id}.log'
        log.write_text('ok')
        return 0, log
    monkeypatch.setattr(certification_run, '_run', run_check)
    assert gate.Certification.cargo(certification_run)
    assert set(seen) == {'cargo-lib', 'cargo-fastpath'}
    assert Path(seen['cargo-lib']).is_relative_to(certification_run.work)
    assert not Path(seen['cargo-lib']).is_relative_to('/dev/shm')
    assert not Path(seen['cargo-lib']).exists(), 'the private temporary directory is removed afterwards'
    assert seen['cargo-fastpath'] == expected_tmpdir


def test_the_fixture_is_required_and_must_be_a_settled_authority(tmp_path, capsys):
    with pytest.raises(SystemExit):
        gate.main([])
    assert '--fixture' in capsys.readouterr().err
    assert gate.main(['--fixture', str(tmp_path)]) == 2
    assert 'not a settled TofuDB authority' in capsys.readouterr().err


@pytest.mark.skipif(not Path('/dev/shm').is_dir(), reason='needs a second filesystem')
def test_a_work_root_off_the_fixtures_filesystem_is_refused_before_any_copy(tmp_path, capsys):
    fixture = tmp_path / 'fixture'
    (fixture / 'payload-segments').mkdir(parents=True)
    (fixture / 'CONTROL').write_bytes(b'control')
    work_root = Path('/dev/shm') / f'engine-certify-spec-{os.getpid()}'
    if work_root.stat().st_dev == fixture.stat().st_dev if work_root.exists() else (
            Path('/dev/shm').stat().st_dev == fixture.stat().st_dev):
        pytest.skip('/dev/shm shares the test filesystem')
    try:
        assert gate.main(['--fixture', str(fixture), '--work-root', str(work_root)]) == 2
        assert 'different filesystems' in capsys.readouterr().err
    finally:
        shutil.rmtree(work_root, ignore_errors=True)


def test_certification_inherits_declared_toolchain_without_project_secrets(tmp_path, monkeypatch):
    repo = tmp_path / 'repo'
    repo.mkdir()
    cargo_home, rustup_home = tmp_path / 'cargo', tmp_path / 'rustup'
    (cargo_home / 'bin').mkdir(parents=True)
    rustup_home.mkdir()
    cargo = cargo_home / 'bin/cargo'
    cargo.write_text('#!/bin/sh\nexit 0\n')
    cargo.chmod(0o755)
    (repo / '.env').write_text(
        f'CARGO_HOME={cargo_home}\nRUSTUP_HOME={rustup_home}\nAPI_KEY=project-secret\n')
    monkeypatch.setattr(os, 'environ', {'PATH': '/usr/bin:/bin', 'HOME': str(tmp_path)})
    run = gate.Certification(repo, 'c' * 40, tmp_path / 'fixture', tmp_path / 'work', [], '', [])
    assert run.environment['CARGO_HOME'] == str(cargo_home)
    assert run.environment['RUSTUP_HOME'] == str(rustup_home)
    assert shutil.which('cargo', path=run.environment['PATH']) == str(cargo)
    assert 'API_KEY' not in run.environment
    assert not (run.checkout / '.env').exists()


@pytest.mark.parametrize('local_available', [True, False])
def test_compiler_cache_survives_changing_fixture_work_roots(tmp_path, monkeypatch, local_available):
    from argparse import Namespace
    from types import SimpleNamespace
    from lib.project_mod import lanes

    repo = tmp_path / 'repo'
    repo.mkdir()
    fixture = tmp_path / 'fixture'
    (fixture / 'payload-segments').mkdir(parents=True)
    (fixture / 'CONTROL').write_bytes(b'control')
    local = tmp_path / 'local' if local_available else None
    monkeypatch.setattr(lanes, 'repository', lambda _: SimpleNamespace(top=repo))
    monkeypatch.setattr(lanes, 'local_root', lambda _: local)
    monkeypatch.setattr(gate.subprocess, 'run', lambda *a, **k: SimpleNamespace(
        returncode=0, stdout='a' * 40, stderr=''))
    runs = [gate._prepare(Namespace(commit='HEAD', fixture=fixture,
                                   work_root=tmp_path / name, previous_engine=[], note=''), [])
            for name in ('first', 'second')]
    first, second = runs
    first.cache.mkdir(parents=True)
    artifact = first.cache / 'warm-build'
    artifact.write_bytes(b'compiled dependency')
    shutil.rmtree(first.work.parent, ignore_errors=True)
    if local_available:
        assert second.cache == first.cache
        assert (second.cache / artifact.name).read_bytes() == b'compiled dependency'
        assert second.cache.is_relative_to(local)
    else:
        assert second.cache == tmp_path / 'second/cache'
    assert first.work.parent != second.work.parent


def test_shared_compiler_output_is_copied_under_lock_before_certification(tmp_path, monkeypatch):
    from contextlib import contextmanager, nullcontext
    from types import SimpleNamespace
    from scripts.engine_certification import checkout_tasks

    held = []

    @contextmanager
    def lock(path):
        held.append(path)
        yield
        held.pop()

    def build(_checkout, root, _environment, **_kwargs):
        assert held == [root / '.build.lock']
        binary = root / 'tofu-db'
        binary.write_bytes(b'engine')
        (root / 'libtofu_db.so').write_bytes(b'library')
        return binary

    def identity(path):
        assert not held
        return {'source_sha256': 'a' * 64}

    engines = SimpleNamespace(_preparation_budget=lambda _: nullcontext(),
                              PREPARATION_TOTAL_TIMEOUT_SECONDS=1200,
                              _prepare_lock=lock, _build=build, build_identity=identity,
                              source_fingerprint=lambda _: 'a' * 64)
    monkeypatch.setattr(checkout_tasks, '_import_from', lambda *_: engines)
    output = tmp_path / 'run/build.json'
    output.parent.mkdir()
    cache = tmp_path / 'cache'
    assert checkout_tasks.build(tmp_path / 'checkout', cache, output) == 0
    candidate = Path(json.loads(output.read_text())['binary'])
    (cache / 'tofu-db').write_bytes(b'next engine')
    (cache / 'libtofu_db.so').write_bytes(b'next library')
    assert candidate.read_bytes() == b'engine'
    assert (candidate.parent / 'libtofu_db.so').read_bytes() == b'library'
    assert candidate.is_relative_to(output.parent)


@pytest.mark.parametrize('rc, report, rerun, ok, rerun_count', [
    (101, 'complete', 'pass', True, 2),
    (101, 'complete', 'fail', False, 2),
    (101, 'complete', 'empty', False, 2),
    (101, 'incomplete', 'pass', False, 0),
    (1, 'complete', 'pass', False, 0),
    (101, 'count-mismatch', 'pass', False, 0),
])
def test_cargo_rechecks_only_complete_named_failures_and_requires_each_exact_case(
        run, monkeypatch, rc, report, rerun, ok, rerun_count):
    certification_run, _ = run
    original = certification_run.evidence / 'cargo-lib.log'
    failures = '    background_pack::tests::first\n    backup_copy::tests::second\n'
    count = 3 if report == 'count-mismatch' else 2
    original.write_text('build failed' if report == 'incomplete' else (
        f'failures:\n{failures}\ntest result: FAILED. 10 passed; {count} failed; 0 ignored;'
        ' 0 measured; 0 filtered out; finished in 1.00s\n'))
    calls = []

    def execute(check_id, argv, *, log_name, environment):
        assert Path(environment['TMPDIR']).is_dir()
        assert argv[-3:] == ['--', '--exact', '--test-threads=1']
        calls.append(argv)
        log = certification_run.evidence / log_name
        passed = rerun == 'pass'
        log.write_text('test result: ok. 1 passed; 0 failed; 0 ignored;' if passed else (
            'test result: ok. 0 passed; 0 failed; 0 ignored;' if rerun == 'empty' else
            'test result: FAILED. 0 passed; 1 failed; 0 ignored;'))
        return (101 if rerun == 'fail' else 0), log

    monkeypatch.setattr(certification_run, '_run', execute)
    scratch = certification_run.work / 'scratch'
    scratch.mkdir()
    result, summary = certification_run._cargo_serial_recheck(
        'cargo-lib', 'cargo', ['--lib'], rc, original, {'TMPDIR': str(scratch)})
    assert result is ok
    assert len(calls) == rerun_count
    assert original.exists()
    for item in summary.get('serial_reruns', []):
        assert item['log']['sha256'] == certification.sha256_file(Path(item['log']['path']))
    if calls:
        assert [argv[3] for argv in calls] == ['background_pack::tests::first', 'backup_copy::tests::second']


def test_cargo_gate_keeps_original_failure_and_serial_evidence_before_passing(run, monkeypatch):
    from types import SimpleNamespace
    certification_run, _ = run
    monkeypatch.setattr(gate.native_engine, 'resolve_cargo_source',
                        lambda _: SimpleNamespace(cargo='cargo'))

    def execute(check_id, argv, *, environment, log_name=None):
        if check_id == 'cargo-lib':
            assert Path(environment['TMPDIR']).is_dir()
        log = certification_run.evidence / (log_name or f'{check_id}.log')
        first_failure = check_id == 'cargo-lib' and log_name is None
        log.write_text('failures:\n    pack::tests::slow\n\n'
                       'test result: FAILED. 20 passed; 1 failed;' if first_failure else
                       'test result: ok. 1 passed; 0 failed;')
        return (101 if first_failure else 0), log

    monkeypatch.setattr(certification_run, '_run', execute)
    assert gate.Certification.cargo(certification_run)
    first, second = certification_run.checks
    assert [first.id, second.id] == ['cargo-lib', 'cargo-fastpath']
    assert first.verdict == 'pass' and first.rc == 101
    assert first.summary['serial_reruns'][0]['test'] == 'pack::tests::slow'
    assert first.summary['serial_reruns'][0]['rc'] == 0
    assert first.log['sha256'] == certification.sha256_file(Path(first.log['path']))
    assert not (certification_run.work / 'tmp-cargo-lib').exists()


_CASE_FAILURE = '<testcase classname="tests.server.test_a" name="test_native"><failure/></testcase>'
_CASE_TEARDOWN_ERROR = '<testcase classname="tests.server.test_a" name="test_native"><error/></testcase>'
_COLLECTION_ERROR = '<testcase classname="" name="collection"><error message="collection failure"/></testcase>'
_COLLIDING_COLLECTION_ERROR = (
    '<testcase classname="" name="tests.server.test_b.broken"><error message="collection failure"/></testcase>')
_MAPPED_COLLECTION_ERROR = (
    '<testcase classname="" name="tests.server.test_b"><error message="collection failure"/></testcase>')
_OUTSIDE_FAILURE = '<testcase classname="tests.storage.test_c" name="test_other"><failure/></testcase>'
_PASSING_CASE = '<testcase classname="tests.server.test_a" name="test_native"/>'
_SKIPPED_CASES = ('<testcase classname="tests.server.test_b" name="test_skipped"><skipped/></testcase>'
                  '<testcase classname="tests.server.test_b" name="test_xfail">'
                  '<skipped type="pytest.xfail"/></testcase>')


def _junit(body, *, failures, errors, tests=None, skipped=0):
    count = failures + errors if tests is None else tests
    return (f'<testsuites><testsuite tests="{count}" failures="{failures}" errors="{errors}" skipped="{skipped}">'
            f'{body}</testsuite></testsuites>')


def _fake_lane_checkout(certification_run, tmp_path, first_xml, rerun_xml, first_rc, rerun_rc):
    """Run real gate/checkout_tasks subprocess plumbing, with only pytest faked in a synthetic checkout."""
    checkout = certification_run.checkout
    for name in ('tests/server/test_a.py', 'tests/server/test_b.py', 'tests/storage/test_c.py'):
        path = checkout / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text('')
    package = checkout / 'lib/project_mod'
    package.mkdir(parents=True)
    (checkout / 'lib/__init__.py').write_text('')
    (package / '__init__.py').write_text('')
    # This temporary test environment preserves only the inputs for the fake
    # runner. checkout_tasks.py and the gate themselves are not replaced.
    (package / 'landing_verification.py').write_text(
        'import os\n'
        'def _test_environment():\n'
        '    return {key: value for key, value in os.environ.items()\n'
        '            if key.startswith("TOFU_TEST_SCENARIO_") or key in '
        '("PATH", "TOFU_PERSONAL_STORAGE_BACKEND")}\n')
    executable = checkout / '.venv/bin/python3'
    executable.parent.mkdir(parents=True)
    executable.write_text(
        f'#!{sys.executable}\n'
        'import json, os, pathlib, shutil, sys\n'
        f'python = {sys.executable!r}\n'
        'if sys.argv[1:3] != ["-m", "pytest"]:\n'
        '    os.execv(python, [python, *sys.argv[1:]])\n'
        'first = "-n" in sys.argv\n'
        'prefix = "TOFU_TEST_SCENARIO_"\n'
        'with open(os.environ[prefix + "TRACE"], "a") as trace:\n'
        '    trace.write(json.dumps({"argv": sys.argv[1:], "cwd": os.getcwd()}) + "\\n")\n'
        'report = pathlib.Path(os.environ[prefix + ("FIRST_XML" if first else "RERUN_XML")])\n'
        'destination = next(arg.split("=", 1)[1] for arg in sys.argv if arg.startswith("--junitxml="))\n'
        'if report.exists():\n'
        '    shutil.copyfile(report, destination)\n'
        'sys.exit(int(os.environ[prefix + ("FIRST_RC" if first else "RERUN_RC")]))\n')
    executable.chmod(0o755)
    first_report, rerun_report, trace = (tmp_path / name for name in ('first.xml', 'rerun.xml', 'trace.jsonl'))
    if first_xml is not None:
        first_report.write_text(first_xml)
    if rerun_xml is not None:
        rerun_report.write_text(rerun_xml)
    certification_run.environment.update({
        'TOFU_TEST_SCENARIO_FIRST_XML': str(first_report), 'TOFU_TEST_SCENARIO_RERUN_XML': str(rerun_report),
        'TOFU_TEST_SCENARIO_TRACE': str(trace), 'TOFU_TEST_SCENARIO_FIRST_RC': str(first_rc),
        'TOFU_TEST_SCENARIO_RERUN_RC': str(rerun_rc),
    })
    return trace


@pytest.mark.parametrize('scenario, first_xml, first_rc, rerun_rc, expected_retry, expected_pass', [
    ('ordinary-flake', _junit(_CASE_FAILURE, failures=1, errors=0), 1, 0, ['tests/server/test_a.py'], True),
    ('two-failures-one-file', _junit(_CASE_FAILURE + _CASE_FAILURE, failures=2, errors=0),
     1, 0, ['tests/server/test_a.py'], True),
    ('failed-call-and-teardown', _junit(_CASE_FAILURE + _CASE_TEARDOWN_ERROR, failures=1, errors=1),
     1, 0, ['tests/server/test_a.py'], True),
    ('flaky-with-skip-xfail', _junit(_CASE_FAILURE + _SKIPPED_CASES, failures=1, errors=0, tests=3, skipped=2),
     1, 0, ['tests/server/test_a.py'], True),
    ('persistent', _junit(_CASE_FAILURE, failures=1, errors=0), 1, 1, ['tests/server/test_a.py'], False),
    ('collection-only', _junit(_COLLECTION_ERROR, failures=0, errors=1), 1, 0, [], False),
    ('mixed-unmapped', _junit(_CASE_FAILURE + _COLLECTION_ERROR, failures=1, errors=1), 1, 0, [], False),
    ('colliding-collection-name', _junit(_CASE_FAILURE + _COLLIDING_COLLECTION_ERROR, failures=1, errors=1),
     1, 0, [], False),
    ('ambiguous-test-class', _junit(_CASE_FAILURE, failures=1, errors=0), 1, 0, [], False),
    ('symlink-selection', _junit(_CASE_FAILURE, failures=1, errors=0), 1, 0, [], False),
    ('mapped-mixed-flake', _junit(_CASE_FAILURE + _MAPPED_COLLECTION_ERROR, failures=1, errors=1),
     1, 0, ['tests/server/test_a.py', 'tests/server/test_b.py'], True),
    ('suite-level-error', _junit(_CASE_FAILURE + '<error message="module failure"/>', failures=1, errors=1),
     1, 0, [], False),
    ('outside-selection', _junit(_CASE_FAILURE + _OUTSIDE_FAILURE, failures=2, errors=0), 1, 0, [], False),
    ('unaccounted-count', _junit(_CASE_FAILURE, failures=1, errors=1), 1, 0, [], False),
    ('missing-testcase', _junit(_CASE_FAILURE, failures=1, errors=0, tests=2), 1, 0, [], False),
    ('missing-counters', '<testsuites><testsuite>' + _CASE_FAILURE + '</testsuite></testsuites>',
     1, 0, [], False),
    ('unnamed-testcase', _junit('<testcase classname="tests.server.test_a"><failure/></testcase>',
                                failures=1, errors=0), 1, 0, [], False),
    ('malformed', '<testsuites><testsuite>', 1, 0, [], False),
    ('missing', None, 1, 0, [], False),
    ('interrupted', _junit(_CASE_FAILURE, failures=1, errors=0), 2, 0, [], False),
])
def test_ff_native_rechecks_only_a_complete_in_scope_failure_report(
        run, tmp_path, monkeypatch, scenario, first_xml, first_rc, rerun_rc, expected_retry, expected_pass):
    certification_run, source = run
    selected = ['tests/server/test_a.py', 'tests/server/test_b.py']
    monkeypatch.setattr(gate, 'FF_NATIVE_TESTS', tuple(selected))
    monkeypatch.setattr(certification_run, 'previous_engines', lambda _: {})
    monkeypatch.setattr(certification_run, 'ff_native',
                        lambda engine: gate.Certification.ff_native(certification_run, engine))
    rerun_body = _PASSING_CASE if rerun_rc == 0 else _CASE_FAILURE
    if scenario == 'mapped-mixed-flake':
        rerun_body += '<testcase classname="tests.server.test_b" name="test_native"/>'
    rerun_xml = _junit(rerun_body, failures=0 if rerun_rc == 0 else 1, errors=0,
                       tests=2 if scenario == 'mapped-mixed-flake' else 1)
    trace = _fake_lane_checkout(certification_run, tmp_path, first_xml, rerun_xml, first_rc, rerun_rc)
    if scenario == 'ambiguous-test-class':
        # The same classname can identify either this file or the ordinary
        # test_a.py with a class suffix, and the report cannot distinguish them.
        (certification_run.checkout / 'tests/server/test_a.native.py').write_text('')
        first_xml = _junit('<testcase classname="tests.server.test_a.native" name="test_x"><failure/>'
                           '</testcase>', failures=1, errors=0)
        (tmp_path / 'first.xml').write_text(first_xml)
    elif scenario == 'symlink-selection':
        selected_file = certification_run.checkout / 'tests/server/test_a.py'
        selected_file.unlink()
        selected_file.symlink_to(certification_run.checkout / 'tests/storage/test_c.py')

    published = certification_run.run(source)
    commands = [json.loads(line) for line in trace.read_text().splitlines()]
    assert len(commands) == (2 if expected_retry else 1), scenario
    assert all(command['cwd'] == str(certification_run.checkout) for command in commands)
    assert [arg for arg in commands[0]['argv'] if arg in selected] == selected
    if expected_retry:
        assert [arg for arg in commands[1]['argv'] if arg.endswith('.py')] == expected_retry
    check = next(item for item in certification_run.checks if item.id == 'ff-native')
    assert check.rc == first_rc
    assert check.verdict == ('pass' if expected_pass else 'fail')
    assert (published is not None) is expected_pass
    result = json.loads((certification_run.evidence / 'result.json').read_text())
    assert result['verdict'] == ('pass' if expected_pass else 'fail')
    assert result['source_sha256'] == source
    contract = engines.storage_contract_sha256(certification_run.checkout)
    record, _ = certification.passing_record(certification_run.repo, source, contract)
    assert (record is not None) is expected_pass


@pytest.mark.parametrize('first_xml, expected_rc, expected_calls', [
    (_junit(_CASE_FAILURE + _COLLECTION_ERROR, failures=1, errors=1), 1, 1),
    (_junit(_CASE_FAILURE, failures=1, errors=0), 0, 2),
], ids=['unmapped-mixed-fails', 'ordinary-flake-passes'])
def test_synthetic_gate_main_keeps_the_first_failure_or_publishes_after_complete_retry(
        run, tmp_path, monkeypatch, first_xml, expected_rc, expected_calls):
    certification_run, source = run
    monkeypatch.setattr(gate, 'FF_NATIVE_TESTS', ('tests/server/test_a.py', 'tests/server/test_b.py'))
    monkeypatch.setattr(gate, '_prepare', lambda *_: certification_run)
    monkeypatch.setattr(certification_run, 'prepare_checkout', lambda: None)
    monkeypatch.setattr(certification_run, 'remove_checkout', lambda: None)
    monkeypatch.setattr(certification_run, 'previous_engines', lambda _: {})
    monkeypatch.setattr(certification_run, 'ff_native',
                        lambda engine: gate.Certification.ff_native(certification_run, engine))
    trace = _fake_lane_checkout(certification_run, tmp_path, first_xml,
                                _junit(_PASSING_CASE, failures=0, errors=0, tests=1), 1, 0)

    assert gate.main(['--fixture', str(certification_run.fixture)]) == expected_rc
    assert len(trace.read_text().splitlines()) == expected_calls
    contract = engines.storage_contract_sha256(certification_run.checkout)
    record, _ = certification.passing_record(certification_run.repo, source, contract)
    assert (record is not None) is (expected_rc == 0)


@pytest.mark.parametrize('rerun_xml', [
    None,
    '<testsuites><testsuite>',
    _junit('<testcase classname="tests.server.test_a" name="test_other"/>', failures=0, errors=0, tests=1),
    _junit('<testcase classname="tests.server.test_a" name="test_native"><skipped/></testcase>',
           failures=0, errors=0, tests=1, skipped=1),
    _junit('<testcase classname="tests.server.test_a" name="test_native">'
           '<skipped type="pytest.xfail"/></testcase>', failures=0, errors=0, tests=1, skipped=1),
    _junit(_CASE_FAILURE, failures=1, errors=0, tests=1),
], ids=['missing', 'malformed', 'different-case', 'skipped', 'xfail', 'failure-with-zero-rc'])
def test_a_successful_retry_must_prove_each_original_failure_recovered(run, tmp_path, monkeypatch, rerun_xml):
    certification_run, source = run
    monkeypatch.setattr(gate, 'FF_NATIVE_TESTS', ('tests/server/test_a.py', 'tests/server/test_b.py'))
    monkeypatch.setattr(certification_run, 'previous_engines', lambda _: {})
    monkeypatch.setattr(certification_run, 'ff_native',
                        lambda engine: gate.Certification.ff_native(certification_run, engine))
    trace = _fake_lane_checkout(certification_run, tmp_path, _junit(_CASE_FAILURE, failures=1, errors=0),
                                rerun_xml, 1, 0)
    assert certification_run.run(source) is None
    assert len(trace.read_text().splitlines()) == 2
    check = next(item for item in certification_run.checks if item.id == 'ff-native')
    assert check.rc == 1 and check.summary['rerun_rc'] == 0 and check.verdict == 'fail'
    contract = engines.storage_contract_sha256(certification_run.checkout)
    assert certification.passing_record(certification_run.repo, source, contract)[0] is None


def test_retry_must_prove_a_mapped_collection_error_was_recovered(run, tmp_path, monkeypatch):
    certification_run, source = run
    monkeypatch.setattr(gate, 'FF_NATIVE_TESTS', ('tests/server/test_a.py', 'tests/server/test_b.py'))
    monkeypatch.setattr(certification_run, 'previous_engines', lambda _: {})
    monkeypatch.setattr(certification_run, 'ff_native',
                        lambda engine: gate.Certification.ff_native(certification_run, engine))
    trace = _fake_lane_checkout(
        certification_run, tmp_path, _junit(_CASE_FAILURE + _MAPPED_COLLECTION_ERROR, failures=1, errors=1),
        _junit(_PASSING_CASE, failures=0, errors=0, tests=1), 1, 0)
    assert certification_run.run(source) is None
    assert len(trace.read_text().splitlines()) == 2
    check = next(item for item in certification_run.checks if item.id == 'ff-native')
    assert check.rc == 1 and check.summary['rerun_rc'] == 0 and check.verdict == 'fail'
