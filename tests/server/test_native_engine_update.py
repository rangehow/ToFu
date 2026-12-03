"""Engine updates must prepare before shutdown and attest actual build inputs."""
import hashlib
import json
from pathlib import Path
import shlex
import shutil
import signal
import sys
import os
import time

from types import SimpleNamespace
import pytest

from serverctl_pkg import native_engine as engines
from tests.support.owned_processes import wait_until_exited

pytestmark = pytest.mark.unit

# These specifications exercise the engine build/download/publish pipeline,
# which only an operator's audited override runs (restarts otherwise deploy
# certified engines only: tests/server/test_engine_certification_gate.py).
OVERRIDE = engines.UncertifiedEngineOverride(
    decision_id='e' * 32, operator='test-operator', reason='exercise the operator build path')

# Stand-in children whose deadline is not under test get the whole preparation
# budget, leaving a hang to the suite timeout; a deadline under test expires the
# owner clock once its precondition is observable.


@pytest.fixture
def project(tmp_path, monkeypatch):
    monkeypatch.setattr(engines, '_validate_candidate', lambda *_: None)
    crate = tmp_path / 'packages/tofu-db'
    (crate / 'src').mkdir(parents=True)
    for name in ('Cargo.toml', 'Cargo.lock', 'build.rs', 'src/lib.rs'):
        (crate / name).write_text(name + '\n')
    (crate / 'Cargo.toml').write_text('[package]\nname = "tofu-db"\nversion = "0.2.0"\n')
    (tmp_path / '.env').write_text('TOFU_PERSONAL_STORAGE_BACKEND=tofudb\nTOFUDB_EXPECTED_SHA256=' + 'a' * 64 + '\n')
    (tmp_path / 'contracts').mkdir()
    for relative in engines.APPLICATION_STORAGE_CONTRACTS:
        (tmp_path / relative).write_text('{}')
    (tmp_path / 'VERSION').write_text('1.2.3')
    return tmp_path


def binary(path, fingerprint):
    path.parent.mkdir(parents=True, exist_ok=True)
    info = {'format': 'tofu-db-build.v1', 'source_sha256': fingerprint, 'version': 'test',
            'embedded_allocator': 'mimalloc' if sys.platform == 'linux' else 'system'}
    # A shell stand-in answers like the engine without an interpreter cold start
    # on every identity check.
    path.write_text('#!/bin/sh\n'
                    'if [ "$#" -eq 1 ] && [ "$1" = --build-info ]; then\n'
                    f"cat <<'TOFU_BUILD_INFO'\n{json.dumps(info)}\nTOFU_BUILD_INFO\n"
                    "else\n  echo 'usage: tofu-db'\nfi\n")
    path.chmod(0o755)
    return path


def test_source_identity_detects_dirty_edits_without_git_and_ignores_docs(project):
    before = engines.source_fingerprint(project)
    (project / 'README.md').write_text('documentation')
    assert engines.source_fingerprint(project) == before
    (project / 'packages/tofu-db/src/new.rs').write_text('new engine behavior')
    assert engines.source_fingerprint(project) != before


def test_launch_refuses_stale_engine_by_default_even_if_provenance_claims_current(project, monkeypatch):
    import lib.storage.supervisor as supervisor
    engine = binary(project / 'old/tofu-db', '0' * 64)
    (engine.parent / 'build.json').write_text(json.dumps({'source_head': 'current', 'source_sha256': engines.source_fingerprint(project)}))
    monkeypatch.setattr(supervisor, '_tofudb_checkout_root', lambda: project)
    monkeypatch.delenv('TOFUDB_REQUIRE_FRESH_ENGINE', raising=False)
    with pytest.raises(engines.EnginePreparationError, match='does not match'):
        supervisor._advise_tofudb_engine_staleness(str(engine))


# A wrapper or the engine itself may write to stderr: a shell's setlocale
# warning in a container without C.UTF-8, a library or allocator notice.
LOCALE_WARNING = '/bin/sh: warning: setlocale: LC_ALL: cannot change locale (C.UTF-8)'
EXIT_NOTICE = 'notice: allocator statistics disabled'


def warning_binary(path, stdout):
    """A stand-in engine that warns on stderr around its --build-info stdout."""
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text('#!/bin/sh\n'
                    f'echo {shlex.quote(LOCALE_WARNING)} >&2\n'
                    f"cat <<'TOFU_BUILD_INFO'\n{stdout}\nTOFU_BUILD_INFO\n"
                    f'echo {shlex.quote(EXIT_NOTICE)} >&2\n')
    path.chmod(0o755)
    return path


def test_a_stderr_warning_does_not_refuse_an_engine_with_a_valid_identity(project, monkeypatch):
    import lib.storage.supervisor as supervisor
    info = {'format': 'tofu-db-build.v1', 'source_sha256': engines.source_fingerprint(project),
            'version': 'test', 'embedded_allocator': 'system'}
    engine = warning_binary(project / 'deployed/tofu-db', json.dumps(info))
    monkeypatch.setattr(supervisor, '_tofudb_checkout_root', lambda: project)
    # tests/conftest.py turns an escaping admission refusal into a skip; here the
    # refusal is the defect under test, so it fails the spec.
    try:
        identity = engines.build_identity(engine)
        supervisor._advise_tofudb_engine_staleness(str(engine))  # storage start admits it
    except engines.EngineAdmissionRefusedError as refused:
        pytest.fail(f'a stderr warning refused an engine with a valid identity: {refused}')
    assert identity == info


def test_an_invalid_identity_is_refused_with_the_engines_stderr(project):
    engine = warning_binary(project / 'deployed/tofu-db', 'tofu-db 0.2.0 (no build identity)')
    with pytest.raises(engines.EngineAdmissionRefusedError, match='no verifiable source identity') as refused:
        engines.build_identity(engine)
    assert LOCALE_WARNING in str(refused.value)
    assert EXIT_NOTICE in str(refused.value)


def test_prepare_downloads_matching_engine_without_cargo_and_reuses_it(project, monkeypatch):
    dest = project / 'packages/tofu-db/target/release/tofu-db'
    binary(dest, '0' * 64)
    old = dest.read_bytes()
    calls = []
    def download(root, staging, env):
        calls.append('download')
        return binary(staging / 'tofu-db', engines.source_fingerprint(root))
    monkeypatch.setattr(engines, '_prebuilt', download)
    monkeypatch.setattr(engines, '_build', lambda *_: pytest.fail('matching release needs no compiler'))
    assert engines.prepare(project, {}, uncertified_override=OVERRIDE)
    engines.verify_current(dest, project)
    digest = hashlib.sha256(dest.read_bytes()).hexdigest()
    assert f'TOFUDB_EXPECTED_SHA256={digest}' in (project / '.env').read_text()
    assert next(dest.parent.glob('tofu-db.bak-*')).read_bytes() == old
    assert not engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert calls == ['download']


def test_stale_release_falls_back_to_build_before_publication(project, monkeypatch):
    calls = []
    monkeypatch.setattr(engines, '_prebuilt', lambda root, staging, env: binary(staging / 'old', '0' * 64))
    def build(root, staging, env):
        calls.append('build')
        return binary(staging / 'new', engines.source_fingerprint(root))
    monkeypatch.setattr(engines, '_build', build)
    assert engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert calls == ['build']


def test_failed_build_preserves_engine_pin_and_project_configuration(project, monkeypatch):
    dest = binary(project / 'packages/tofu-db/target/release/tofu-db', '0' * 64)
    old, config = dest.read_bytes(), (project / '.env').read_bytes()
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    def fail(*_):
        raise engines.EnginePreparationError('compiler failed')
    monkeypatch.setattr(engines, '_build', fail)
    with pytest.raises(engines.EnginePreparationError, match='compiler failed'):
        engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert dest.read_bytes() == old
    assert (project / '.env').read_bytes() == config


def test_source_change_during_build_recovers_without_publishing_stale_candidate(project, monkeypatch):
    dest = binary(project / 'packages/tofu-db/target/release/tofu-db', '0' * 64)
    old, config = dest.read_bytes(), (project / '.env').read_bytes()
    builds, frames, stages = [], [], []
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    def build(root, staging, env):
        assert dest.read_bytes() == old
        assert (project / '.env').read_bytes() == config
        builds.append(engines.source_fingerprint(root))
        stages.append(staging)
        candidate = binary(staging / 'new', builds[-1])
        if len(builds) == 1:
            (root / 'packages/tofu-db/src/lib.rs').write_text('concurrent source edit')
        return candidate
    monkeypatch.setattr(engines, '_build', build)
    with engines.observe_preparation(frames.append):
        assert engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert len(builds) == 2 and builds[0] != builds[1]
    assert 'retrying' in [frame['phase'] for frame in frames]
    assert frames[-1]['phase'] == 'prepared'
    assert all(not stage.exists() for stage in stages)

    assert frames[-1]['recovering'] is True
    fresh_frames = []
    with engines.observe_preparation(fresh_frames.append):
        assert engines.prepare(project, {}, uncertified_override=OVERRIDE) is False
    assert all(not frame.get('recovering') for frame in fresh_frames)
    engines.verify_current(dest, project)
    assert next(dest.parent.glob('tofu-db.bak-*')).read_bytes() == old


def test_explicit_process_pin_is_not_silently_rewritten(project, monkeypatch):
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: pytest.fail('explicit pin must be respected'))
    with pytest.raises(engines.EnginePreparationError, match='external.*pin'):
        engines.prepare(project, {'TOFUDB_EXPECTED_SHA256': 'b' * 64}, uncertified_override=OVERRIDE)


def test_old_worker_pin_advances_only_with_verified_deployment_receipt(project):
    dest = binary(project / 'packages/tofu-db/target/release/tofu-db', engines.source_fingerprint(project))
    current = hashlib.sha256(dest.read_bytes()).hexdigest()
    prior = 'c' * 64
    config = {'TOFUDB_EXPECTED_SHA256': current}
    inherited = {'TOFUDB_EXPECTED_SHA256': prior}
    receipt = {'previous_binary_sha256': prior, 'binary_sha256': current}
    (dest.parent / 'build.json').write_text(json.dumps(receipt))
    assert engines.reconcile_project_pin(project, config, inherited)
    assert inherited['TOFUDB_EXPECTED_SHA256'] == current
    inherited['TOFUDB_EXPECTED_SHA256'] = 'd' * 64
    assert not engines.reconcile_project_pin(project, config, inherited)
    inherited['TOFUDB_EXPECTED_SHA256'] = prior
    dest.write_text('corrupted candidate')
    assert not engines.reconcile_project_pin(project, config, inherited)
    assert inherited['TOFUDB_EXPECTED_SHA256'] == prior


def test_external_override_is_never_overwritten(project, tmp_path, monkeypatch):
    external = binary(tmp_path / 'external/tofu-db', '0' * 64)
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: pytest.fail('external override is not managed'))
    with pytest.raises(engines.EnginePreparationError, match='external'):
        engines.prepare(project, {'TOFUDB_BIN': str(external)}, uncertified_override=OVERRIDE)


def test_gui_update_cannot_report_success_when_engine_preparation_fails(monkeypatch):
    import lib.server.tofu_prepare as prepare
    from lib.self_update._apply import _prepare_updated_engine
    monkeypatch.setattr(prepare, 'prepare_native_engine_artifact', lambda *_a, **_kw: 'engine unavailable')
    events = []
    result = _prepare_updated_engine({'ok': True, 'changed': True, 'needs_restart': True}, lambda *args: events.append(args))
    assert not result['ok'] and not result['needs_restart']
    assert result['detail'] == 'engine unavailable'
    assert events[-1][1] == 'error'


def test_in_place_restart_engine_stage_refuses_before_any_frontend_work(monkeypatch):
    """Only the in-place re-exec prepares its engine, in its own stage; a refusal
    there ends that stage without frontend work. A managed restart's ``prepare``
    stage leaves the engine to the manager (test_application_restart_control.py,
    docs/NATIVE_STORAGE_LIFECYCLE.md "Application restarts never depend on the
    storage engine build")."""
    import lib.server.tofu_prepare as prepare
    from serverctl_pkg.application_restart import main
    monkeypatch.setattr(prepare, 'prepare_native_engine_artifact', lambda *_, **__: 'engine unavailable')
    monkeypatch.setattr(prepare, 'prepare_source_frontend_artifact',
                        lambda *_, **__: pytest.fail('must stop at engine refusal'))
    assert main(['--stage', 'prepare-storage-engine']) == 1


def test_sql_backend_never_downloads_or_builds_native_engine(project, monkeypatch):
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: pytest.fail('SQL must not prepare native engine'))
    assert not engines.prepare(project, {'TOFU_PERSONAL_STORAGE_BACKEND': 'sqlite'}, uncertified_override=OVERRIDE)


def test_unconfigured_personal_backend_defaults_to_native_and_refuses_uncertified(
        project, monkeypatch, tmp_path):
    (project / '.env').write_text('')
    monkeypatch.setenv('TOFU_DATA_DIR', str(tmp_path))
    monkeypatch.setattr(
        engines, '_prebuilt',
        lambda *_: pytest.fail('the default must not download an uncertified engine'))
    monkeypatch.setattr(
        engines, '_build',
        lambda *a, **k: pytest.fail('the default must not compile an uncertified engine'))
    with pytest.raises(engines.UncertifiedEngineRefusedError):
        engines.prepare(project, {})


def test_unconfigured_personal_backend_keeps_existing_sqlite_authority(
        project, monkeypatch, tmp_path):
    (project / '.env').write_text('')
    monkeypatch.setenv('TOFU_DATA_DIR', str(tmp_path))
    (tmp_path / 'data').mkdir()
    (tmp_path / 'data' / 'tofu.db').write_bytes(b'SQLite format 3\x00')
    monkeypatch.setattr(
        engines, '_prebuilt',
        lambda *_: pytest.fail('an existing SQLite authority must not prepare an engine'))
    monkeypatch.setattr(
        engines, '_build',
        lambda *a, **k: pytest.fail('an existing SQLite authority must not build an engine'))
    assert not engines.prepare(project, {})


def test_engine_preparation_glue_calls_the_rust_cli(project, monkeypatch):
    import subprocess
    import lib.server.tofu_prepare as prepare
    monkeypatch.setattr(prepare, 'resolve_tofu_binary', lambda *_a, **_k: '/opt/tofu')
    calls = []
    def run(argv, **kwargs):
        calls.append((argv, kwargs))
        return subprocess.CompletedProcess(argv, 0, stdout='engine ready\n', stderr='')
    monkeypatch.setattr(prepare.subprocess, 'run', run)
    assert prepare.prepare_native_engine_artifact('test', project=str(project)) == ''
    assert len(calls) == 1
    argv = calls[0][0]
    assert argv[:4] == ['/opt/tofu', 'ctl', '--project', str(project)]
    assert argv[4:8] == ['prepare-frontend', '--operation', 'test', '--parts']
    assert argv[8] == 'storage-engine'


def test_cold_boot_prepares_before_storage_and_stops_on_failure(monkeypatch):
    import lib.server.tofu_prepare as prepare
    import lib.server.server_assembly as assembly
    import lib.storage as storage
    calls = []
    monkeypatch.setattr(assembly, '_boot', lambda *_: None)
    monkeypatch.setattr(assembly, '_server_log', __import__('logging').getLogger('test'))
    monkeypatch.setattr(prepare, 'prepare_native_engine_artifact',
                        lambda *a, **k: calls.append('prepare') or '')
    monkeypatch.setattr('lib.storage.service.storage_runtime', lambda: SimpleNamespace(start=lambda: calls.append('storage')))
    monkeypatch.setattr(storage, 'storage_status', lambda: {'ready': True})
    assembly._start_storage_authority_sql()
    assert calls == ['prepare', 'storage']
    calls.clear()
    monkeypatch.setattr(prepare, 'prepare_native_engine_artifact', lambda *a, **k: 'engine unavailable')
    with pytest.raises(RuntimeError, match='engine unavailable'):
        assembly._start_storage_authority_sql()
    assert calls == []


def test_failed_semantic_probe_never_publishes_candidate(project, monkeypatch):
    dest = binary(project / 'packages/tofu-db/target/release/tofu-db', '0' * 64)
    old = dest.read_bytes()
    monkeypatch.setattr(engines, '_prebuilt', lambda root, stage, env: binary(stage / 'new', engines.source_fingerprint(root)))
    def reject(*_):
        raise engines.EnginePreparationError('semantic mismatch')
    monkeypatch.setattr(engines, '_validate_candidate', reject)
    with pytest.raises(engines.EnginePreparationError, match='semantic mismatch'):
        engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert dest.read_bytes() == old


@pytest.mark.skipif(os.name == 'nt', reason='POSIX process-group lifecycle')
def test_preparation_timeout_reaps_compiler_group(tmp_path, monkeypatch):
    pid_file = tmp_path / 'child.pid'
    program = ('import os,subprocess,sys,time; from pathlib import Path; '
               'c=subprocess.Popen([sys.executable,"-c","import time;time.sleep(3600)"]); '
               f'p=Path({str(pid_file)!r}); t=p.with_name("child.tmp"); '
               't.write_text(str(c.pid)); os.replace(t, p); time.sleep(3600)')
    monkeypatch.setattr(engines, 'time', SimpleNamespace(
        monotonic=lambda: 1.0 if pid_file.exists() else 0.0))
    try:
        with pytest.raises(engines.EnginePreparationError, match='budget'):
            engines._run([sys.executable, '-c', program], cwd=tmp_path,
                         environment=dict(os.environ), timeout=1)
        wait_until_exited(int(pid_file.read_text()))
    finally:
        if pid_file.exists():
            try:
                os.kill(int(pid_file.read_text()), signal.SIGKILL)
            except ProcessLookupError:
                pass  # The group kill already reached it.


def test_build_uses_owned_source_snapshot_and_stable_profile(project, monkeypatch, tmp_path):
    monkeypatch.setattr(engines.shutil, 'which', lambda *_a, **_kw: '/toolchain/cargo')
    monkeypatch.setattr(engines, '_c_compiler_accepts_date_time', lambda _: True)
    stage = tmp_path / 'stage'; stage.mkdir()
    def compile(command, *, cwd, environment, timeout, progress):
        expected = ['/toolchain/cargo', 'build', '--release', '--locked']
        if sys.platform == 'linux':
            expected.extend(['--features', 'embedded-mimalloc'])
        assert command == expected
        assert 'CARGO_BUILD_JOBS' not in environment
        assert environment['CARGO_PROFILE_RELEASE_CODEGEN_UNITS'] == str(engines.RELEASE_CODEGEN_UNITS)
        assert environment['CARGO_PROFILE_RELEASE_LTO'] == 'false'
        assert environment['CARGO_PROFILE_RELEASE_INCREMENTAL'] == 'true'
        assert cwd == project / 'packages/tofu-db/target/update-source-root/packages/tofu-db'
        assert (cwd / 'src/lib.rs').read_bytes() == (project / 'packages/tofu-db/src/lib.rs').read_bytes()
        assert timeout == engines.PREPARATION_TOTAL_TIMEOUT_SECONDS - engines.BUILD_FINALIZATION_RESERVE_SECONDS
        return ''
    monkeypatch.setattr(engines, '_run', compile)
    engines._build(project, stage, {})


@pytest.mark.skipif(os.name == 'nt', reason='POSIX executable toolchain fixtures')
@pytest.mark.parametrize('location', ['configured_home', 'default_home', 'path'])
def test_offline_restart_builds_with_service_toolchain(project, tmp_path, monkeypatch, location):
    """Real child execution proves both Cargo lookup and sibling rustc lookup."""
    from tofu_dotenv import read_dotenv_values, update_dotenv_file

    service_home = tmp_path / 'service-home'
    cargo_home = (service_home / '.cargo' if location == 'default_home'
                  else tmp_path / 'custom-cargo')
    rustup_home = tmp_path / 'custom-rustup'
    tools = cargo_home / 'bin'
    tools.mkdir(parents=True)
    rustup_home.mkdir()
    # Shell stand-ins keep real Cargo and sibling rustc lookup without an
    # interpreter cold start per tool; the build PATH may hold only the toolchain
    # bin, so file utilities are absolute.
    rustc = tools / 'rustc'
    rustc.write_text('#!/bin/sh\necho local-rustc-ok\n')
    rustc.chmod(0o755)
    candidate = binary(tmp_path / 'fixture-candidate/tofu-db', engines.source_fingerprint(project))
    cargo = tools / 'cargo'
    cargo.write_text(
        '#!/bin/sh\n'
        f'[ "$RUSTUP_HOME" = {shlex.quote(str(rustup_home))} ] || '
        '{ echo "unexpected RUSTUP_HOME: $RUSTUP_HOME" >&2; exit 1; }\n'
        '[ "$(rustc)" = local-rustc-ok ] || { echo "sibling rustc was not found" >&2; exit 1; }\n'
        f'{shutil.which("mkdir")} -p "$CARGO_TARGET_DIR/release" && '
        f'{shutil.which("cp")} {shlex.quote(str(candidate))} "$CARGO_TARGET_DIR/release/tofu-db"\n')
    cargo.chmod(0o755)
    (tools / 'cc').write_text('#!/bin/sh\nexit 0\n')
    (tools / 'cc').chmod(0o755)
    configuration = {'RUSTUP_HOME': str(rustup_home)}
    if location == 'configured_home':
        configuration['CARGO_HOME'] = str(cargo_home)
    update_dotenv_file(project / '.env', configuration, remove=('TOFUDB_EXPECTED_SHA256',))
    environment = {'HOME': str(service_home), 'PATH': str(tools) if location == 'path' else os.defpath}
    before = dict(environment)

    def unavailable(*_):
        raise OSError('synthetic offline release download')

    monkeypatch.setattr(engines, '_prebuilt', unavailable)
    assert engines.prepare(project, environment, uncertified_override=OVERRIDE)
    assert environment == before  # Build-only PATH must not mutate the service.
    dest = project / 'packages/tofu-db/target/release/tofu-db'
    engines.verify_current(dest, project)
    saved = read_dotenv_values(project / '.env')
    assert saved['RUSTUP_HOME'] == str(rustup_home)
    if location == 'configured_home':
        assert saved['CARGO_HOME'] == str(cargo_home)
    assert not engines.prepare(project, environment, uncertified_override=OVERRIDE)  # Published artifact reused.


def test_missing_service_toolchain_reports_deployment_repair(project, tmp_path):
    environment = {'HOME': str(tmp_path / 'home'), 'CARGO_HOME': str(tmp_path / 'cargo'),
                   'PATH': str(tmp_path / 'empty-path')}
    with pytest.raises(engines.EnginePreparationError, match='CARGO_HOME.*RUSTUP_HOME.*project .env'):
        engines._build(project, tmp_path, environment)


@pytest.mark.skipif(os.name == 'nt', reason='POSIX executable permission')
def test_nonexecutable_cargo_is_not_selected(project, tmp_path):
    cargo_home = tmp_path / 'cargo'
    (cargo_home / 'bin').mkdir(parents=True)
    (cargo_home / 'bin/cargo').write_text('not executable')
    with pytest.raises(engines.EnginePreparationError, match='Cargo was not found'):
        # An omitted HOME would fall back to the host user's ~/.cargo, whose
        # executable cargo this case must not search.
        engines._build(project, tmp_path,
                       {'HOME': str(tmp_path / 'home'),
                        'CARGO_HOME': str(cargo_home),
                        'PATH': str(tmp_path / 'empty-path')})


@pytest.mark.skipif(os.name == 'nt', reason='POSIX executable permission')
def test_resolve_cargo_prefers_declared_toolchain_roots(tmp_path):
    def cargo_in(directory):
        directory.mkdir(parents=True)
        (directory / 'cargo').write_text('#!/bin/sh\n')
        (directory / 'cargo').chmod(0o755)
        return str(directory / 'cargo')

    declared = cargo_in(tmp_path / 'declared/bin')
    on_path = cargo_in(tmp_path / 'path')
    home = cargo_in(tmp_path / 'home/.cargo/bin')
    project = tmp_path / 'project'
    project.mkdir()
    (tmp_path / 'rustup').mkdir()
    (tmp_path / 'explicit-rustup').mkdir()
    (project / '.env').write_text(
        f'CARGO_HOME={tmp_path / "declared"}\nRUSTUP_HOME={tmp_path / "rustup"}\n')
    service = {'HOME': str(tmp_path / 'home'), 'PATH': str(tmp_path / 'path')}

    cargo, environment = engines.resolve_cargo(service, root=project)
    assert cargo == declared
    assert environment['RUSTUP_HOME'] == str(tmp_path / 'rustup')
    assert environment['PATH'] == os.pathsep.join((str(tmp_path / 'declared/bin'), service['PATH']))
    assert 'CARGO_HOME' not in service  # the caller's mapping is never rewritten

    explicit = {**service, 'RUSTUP_HOME': str(tmp_path / 'explicit-rustup')}
    assert engines.resolve_cargo(explicit, root=project)[1]['RUSTUP_HOME'] == str(tmp_path / 'explicit-rustup')
    assert engines.resolve_cargo(service)[0] == on_path
    assert engines.resolve_cargo({**service, 'CARGO_HOME': str(tmp_path / 'empty')})[0] == on_path
    assert engines.resolve_cargo({**service, 'PATH': str(tmp_path / 'none')})[0] == home


@pytest.mark.skipif(os.name == 'nt', reason='POSIX executable permission')
def test_stale_process_toolchain_root_falls_through_to_project_env(tmp_path, monkeypatch, capsys):
    """A server started before the toolchain moved still carries the old
    CARGO_HOME/RUSTUP_HOME (2026-11-16: /home/your-user/.cargo, absent on
    the new host); the .env's FMG toolchain is used and the stale path is
    reported once."""
    monkeypatch.setattr(engines, '_REPORTED_IGNORED_TOOLCHAIN_ROOTS', set())
    fmg = tmp_path / 'FMG/your-username'
    (fmg / '.cargo/bin').mkdir(parents=True)
    (fmg / '.rustup').mkdir()
    (fmg / '.cargo/bin/cargo').write_text('#!/bin/sh\n')
    (fmg / '.cargo/bin/cargo').chmod(0o755)
    (tmp_path / 'path').mkdir()
    (tmp_path / 'path/cargo').write_text('#!/bin/sh\n')
    (tmp_path / 'path/cargo').chmod(0o755)
    project = tmp_path / 'project'
    project.mkdir()
    (project / '.env').write_text(f'CARGO_HOME={fmg / ".cargo"}\nRUSTUP_HOME={fmg / ".rustup"}\n')
    stale = tmp_path / 'home/your-user'
    service = {'HOME': str(tmp_path / 'home'), 'PATH': str(tmp_path / 'path'),
               'CARGO_HOME': str(stale / '.cargo'), 'RUSTUP_HOME': str(stale / '.rustup')}

    resolution = engines.resolve_cargo_source(service, root=project)

    assert resolution.cargo == str(fmg / '.cargo/bin/cargo')
    assert resolution.source == f'CARGO_HOME from the project .env ({fmg / ".cargo"})'
    assert (resolution.environment['CARGO_HOME'], resolution.environment['RUSTUP_HOME']) == (
        str(fmg / '.cargo'), str(fmg / '.rustup'))
    assert resolution.ignored == (
        f'RUSTUP_HOME={stale / ".rustup"} from the process environment does not exist',
        f'CARGO_HOME={stale / ".cargo"} from the process environment does not exist')
    reported = capsys.readouterr().err
    assert reported.count(str(stale / '.cargo')) == 1 and str(fmg / '.cargo/bin/cargo') in reported
    assert engines.resolve_cargo(service, root=project)[0] == resolution.cargo
    assert capsys.readouterr().err == ''  # each skipped declaration is reported once
    assert service['CARGO_HOME'] == str(stale / '.cargo')  # the caller's mapping is untouched

    # Without a valid declaration the stale root is dropped and PATH decides.
    on_path = engines.resolve_cargo_source(service)
    assert (on_path.cargo, on_path.source) == (str(tmp_path / 'path/cargo'), 'cargo on PATH')
    assert 'CARGO_HOME' not in on_path.environment and 'RUSTUP_HOME' not in on_path.environment


def test_build_names_the_skipped_stale_toolchain_when_no_cargo_is_found(project, tmp_path):
    stale = tmp_path / 'home/your-user/.cargo'
    environment = {'HOME': str(tmp_path / 'home'), 'CARGO_HOME': str(stale),
                   'PATH': str(tmp_path / 'empty-path')}
    with pytest.raises(engines.EnginePreparationError,
                       match=f'Ignored CARGO_HOME={stale} from the process environment does not exist'):
        engines._build(project, tmp_path, environment)


def test_build_does_not_borrow_ambient_path(project, monkeypatch, tmp_path):
    import runtime_guards
    from types import SimpleNamespace

    monkeypatch.setenv('PATH', '/unrelated/interactive-shell')
    paths = []

    def lookup(_name, *, path):
        paths.append(path)
        return '/service/toolchain/cargo'

    monkeypatch.setattr(engines.shutil, 'which', lookup)
    monkeypatch.setattr(engines, '_c_compiler_accepts_date_time', lambda _: True)
    monkeypatch.setattr(runtime_guards, 'probe_system_resources', lambda _: SimpleNamespace(
        effective_cpu_count=1, effective_memory_available_mb=1024))
    children = []
    monkeypatch.setattr(engines, '_run', lambda *_a, **kw: children.append(kw['environment']))
    engines._build(project, tmp_path, {})
    assert paths[0] == os.defpath
    assert all(path in (os.defpath, "/service/toolchain:" + os.defpath) for path in paths)
    assert children[0]['PATH'] == os.pathsep.join(('/service/toolchain', os.defpath))


def test_retry_reuses_matching_local_build_before_download_or_compile(project, monkeypatch):
    dest = binary(project / 'packages/tofu-db/target/certified/tofu-db', '0' * 64)
    cached = binary(project / 'packages/tofu-db/target/update-build/release/tofu-db', engines.source_fingerprint(project))
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: pytest.fail('matching local build needs no download'))
    monkeypatch.setattr(engines, '_build', lambda *_: pytest.fail('matching local build needs no compile'))
    probes = []
    monkeypatch.setattr(engines, '_validate_candidate', lambda candidate, *_: probes.append(candidate))
    assert engines.prepare(project, {'TOFUDB_BIN': str(dest)}, uncertified_override=OVERRIDE)
    assert probes == [cached]
    engines.verify_current(dest, project)
    assert not engines.prepare(project, {'TOFUDB_BIN': str(dest)}, uncertified_override=OVERRIDE)


def test_cached_engine_semantic_failure_preserves_live_artifact(project, monkeypatch):
    dest = binary(project / 'packages/tofu-db/target/certified/tofu-db', '0' * 64)
    old, configuration = dest.read_bytes(), (project / '.env').read_bytes()
    binary(project / 'packages/tofu-db/target/update-build/release/tofu-db', engines.source_fingerprint(project))
    def refuse(*_):
        raise engines.EnginePreparationError('cached engine semantic mismatch')
    monkeypatch.setattr(engines, '_validate_candidate', refuse)
    with pytest.raises(engines.EnginePreparationError, match='semantic mismatch'):
        engines.prepare(project, {'TOFUDB_BIN': str(dest)}, uncertified_override=OVERRIDE)
    assert dest.read_bytes() == old
    assert (project / '.env').read_bytes() == configuration


def test_stale_cached_engine_is_not_reused(project, monkeypatch):
    dest = binary(project / 'packages/tofu-db/target/certified/tofu-db', '0' * 64)
    binary(project / 'packages/tofu-db/target/update-build/release/tofu-db', '1' * 64)
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    def build(root, staging, _environment):
        return binary(staging / 'fresh/tofu-db', engines.source_fingerprint(root))
    monkeypatch.setattr(engines, '_build', build)
    assert engines.prepare(project, {'TOFUDB_BIN': str(dest)}, uncertified_override=OVERRIDE)
    engines.verify_current(dest, project)


def test_embedded_cache_requires_matching_library_identity(project, monkeypatch):
    dest = binary(project / 'packages/tofu-db/target/certified/tofu-db', '0' * 64)
    cached = binary(project / 'packages/tofu-db/target/update-build/release/tofu-db', engines.source_fingerprint(project))
    (cached.parent / 'libtofu_db.so').write_bytes(b'obsolete library')
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    def attest_library(candidate, expected):
        if (candidate.with_name('libtofu_db.so').read_bytes() != b'fresh library'
                or engines.build_identity(candidate)['source_sha256'] != expected):
            raise engines.EnginePreparationError('synthetic library source differs')
    # The fixture supplies synthetic artifacts at both cache and publish ports;
    # actual cdylib exports are exercised by the deployment pair tests.
    monkeypatch.setattr(engines, '_verify_library_source', attest_library)
    built = []
    def build(root, staging, _environment):
        built.append(True)
        candidate = binary(staging / 'fresh/tofu-db', engines.source_fingerprint(root))
        (candidate.parent / 'libtofu_db.so').write_bytes(b'fresh library')
        return candidate
    monkeypatch.setattr(engines, '_build', build)
    assert engines.prepare(project, {'TOFUDB_BIN': str(dest), 'TOFUDB_TRANSPORT': 'embedded'}, uncertified_override=OVERRIDE)
    assert built == [True]
    assert (dest.parent / 'libtofu_db.so').read_bytes() == b'fresh library'


def test_source_snapshot_preserves_unchanged_inputs_and_removes_deleted_sources(project):
    crate = project / 'packages/tofu-db'
    snapshot = crate / 'target/update-source'
    removed = crate / 'src/old/module.rs'
    removed.parent.mkdir()
    removed.write_text('old source')
    engines._sync_build_snapshot(project, crate, snapshot)
    unchanged = snapshot / 'Cargo.toml'
    os.utime(unchanged, ns=(1_000_000_000, 1_000_000_000))
    modified = crate / 'src/lib.rs'
    modified.write_text('new source')
    removed.unlink()
    engines._sync_build_snapshot(project, crate, snapshot)
    assert unchanged.stat().st_mtime_ns == 1_000_000_000
    assert (snapshot / 'src/lib.rs').read_bytes() == modified.read_bytes()
    assert not (snapshot / 'src/old').exists()
    # The stable path and source bytes agree across repeated preparation.
    assert engines.source_fingerprint(project) is not None
    before = (snapshot / 'src/lib.rs').stat().st_mtime_ns
    engines._sync_build_snapshot(project, crate, snapshot)
    assert (snapshot / 'src/lib.rs').stat().st_mtime_ns == before


def test_build_snapshot_refuses_symlink_escape(project, tmp_path):
    snapshot = project / 'packages/tofu-db/target/update-source'
    snapshot.mkdir(parents=True)
    outside = tmp_path / 'outside'
    outside.mkdir()
    (snapshot / 'src').symlink_to(outside, target_is_directory=True)
    with pytest.raises(engines.EnginePreparationError, match='unsafe path'):
        engines._sync_build_snapshot(project, project / 'packages/tofu-db', snapshot)
    assert list(outside.iterdir()) == []


def _write_path_dependency_chain(project):
    """Give the fixture crate the production shape: tofu-db -> tofu-runtime -> vendored crate."""
    crate = project / 'packages/tofu-db'
    (crate / 'Cargo.toml').write_text(
        '[package]\nname = "tofu-db"\nversion = "0.2.0"\n'
        '[dependencies]\ntofu-runtime = { path = "../tofu-runtime" }\n')
    runtime = project / 'packages/tofu-runtime'
    (runtime / 'src').mkdir(parents=True)
    (runtime / 'Cargo.toml').write_text(
        '[package]\nname = "tofu-runtime"\nversion = "0.1.0"\n'
        '[dependencies]\ntofu-rayon-core = { path = "vendor/rayon-core" }\n')
    (runtime / 'src/lib.rs').write_text('runtime source\n')
    rayon = runtime / 'vendor/rayon-core'
    (rayon / 'src').mkdir(parents=True)
    (rayon / 'Cargo.toml').write_text('[package]\nname = "tofu-rayon-core"\nversion = "1.13.0"\n')
    (rayon / 'src/lib.rs').write_text('rayon source\n')
    return runtime, rayon


def test_source_snapshot_mirrors_path_dependencies_as_sibling_crates(project):
    runtime, rayon = _write_path_dependency_chain(project)
    crate = project / 'packages/tofu-db'
    snapshot = crate / 'target/update-source'
    engines._sync_build_snapshot(project, crate, snapshot)
    assert (snapshot / 'Cargo.toml').is_file()
    runtime_snapshot = snapshot.parent / 'tofu-runtime'
    assert (runtime_snapshot / 'Cargo.toml').read_bytes() == (runtime / 'Cargo.toml').read_bytes()
    assert (runtime_snapshot / 'src/lib.rs').read_bytes() == (runtime / 'src/lib.rs').read_bytes()
    # Vendored path dependencies keep their Cargo-relative location below their
    # declaring crate so the compiler resolves the same relative path.
    rayon_snapshot = runtime_snapshot / 'vendor/rayon-core'
    assert (rayon_snapshot / 'Cargo.toml').read_bytes() == (rayon / 'Cargo.toml').read_bytes()
    assert (rayon_snapshot / 'src/lib.rs').is_file()
    # A synthetic workspace root materializes workspace inheritance for mirrored crates.
    assert (snapshot.parent / 'Cargo.toml').is_file()


def test_source_fingerprint_tracks_path_dependency_edits(project):
    runtime, rayon = _write_path_dependency_chain(project)
    before = engines.source_fingerprint(project)
    (runtime / 'src/lib.rs').write_text('changed runtime source\n')
    assert engines.source_fingerprint(project) != before
    after = engines.source_fingerprint(project)
    (rayon / 'src/lib.rs').write_text('changed rayon source\n')
    assert engines.source_fingerprint(project) != after


def test_source_snapshot_removes_deleted_path_dependencies(project):
    runtime, _rayon = _write_path_dependency_chain(project)
    crate = project / 'packages/tofu-db'
    snapshot = crate / 'target/update-source'
    engines._sync_build_snapshot(project, crate, snapshot)
    assert (snapshot.parent / 'tofu-runtime/Cargo.toml').is_file()
    (crate / 'Cargo.toml').write_text('[package]\nname = "tofu-db"\nversion = "0.2.0"\n')
    engines._sync_build_snapshot(project, crate, snapshot)
    assert not (snapshot.parent / 'tofu-runtime').exists()


@pytest.mark.parametrize("reported,accepted", [("0",False),("1",True),("2",False)])
def test_cached_library_attests_allocator_in_addition_to_source(project,monkeypatch,reported,accepted):
    monkeypatch.setattr(engines.sys,"platform","linux")
    path=project/"paired/tofu-db";path.parent.mkdir();path.write_bytes(b"paired")
    path.with_name("libtofu_db.so").write_bytes(b"candidate")
    expected="a"*64
    monkeypatch.setattr(engines,"_run",lambda *args,**kwargs:expected+":"+reported)
    assert engines._cached_library_matches_source(path,expected) is accepted


def test_cached_library_missing_allocator_metadata_fails_closed(project,monkeypatch):
    monkeypatch.setattr(engines.sys,"platform","linux")
    path=project/"paired/tofu-db";path.parent.mkdir();path.write_bytes(b"paired")
    path.with_name("libtofu_db.so").write_bytes(b"candidate")
    def absent(*args,**kwargs):raise engines.EnginePreparationError("missing allocator symbol")
    monkeypatch.setattr(engines,"_run",absent)
    assert not engines._cached_library_matches_source(path,"a"*64)


@pytest.mark.parametrize("allocator",[None,"system"])
def test_embedded_pair_rejects_missing_or_wrong_linux_allocator(project,monkeypatch,allocator):
    monkeypatch.setattr(engines.sys,"platform","linux")
    path=project/"paired/tofu-db";path.parent.mkdir();path.write_bytes(b"engine")
    library=path.with_name("libtofu_db.so");library.write_bytes(b"library")
    source="a"*64
    path.with_name("build.json").write_text(json.dumps({"source_sha256":source,"library_sha256":hashlib.sha256(library.read_bytes()).hexdigest()}))
    monkeypatch.setattr(engines,"build_identity",lambda _: {"source_sha256":source,"embedded_allocator":allocator})
    with pytest.raises(engines.EnginePreparationError,match="mismatched"):
        engines.verify_library(path)


def test_build_repairs_missing_compiler_only_in_child(project, tmp_path, monkeypatch):
    environment = {'CC': str(tmp_path / 'missing-gcc'), 'CXX': str(tmp_path / 'missing-g++'),
                   'PATH': os.defpath}
    original = dict(environment)
    children = []
    monkeypatch.setattr(engines.shutil, 'which', lambda name, **kw: '/tools/' + name)
    monkeypatch.setattr(engines, '_c_compiler_accepts_date_time', lambda _: True)
    monkeypatch.setattr(engines, '_run', lambda *a, **kw: children.append(kw['environment']))
    engines._build(project, tmp_path, environment)
    assert environment == original
    assert children[0]['CC'] == '/tools/cc'
    assert 'CXX' not in children[0]


def test_build_honors_the_crates_declared_compiler_pin(project, tmp_path, monkeypatch):
    # Cargo applies [env] only where the variable is absent, so a synthesized
    # CC would silently outrank the tree's own toolchain pin (an image can ship
    # gcc 4.8 beside the pinned devtoolset).
    pinned = '/opt/rh/devtoolset-9/root/usr/bin/gcc'
    config = project / 'packages/tofu-db/.cargo/config.toml'
    config.parent.mkdir(parents=True)
    config.write_text(f'[env]\nCC = "{pinned}"\nCXX = "/opt/rh/g++"\n')
    children = []
    monkeypatch.setattr(engines.shutil, 'which', lambda name, **kw: '/usr/bin/' + name)
    monkeypatch.setattr(engines, '_c_compiler_accepts_date_time', lambda _: True)
    monkeypatch.setattr(engines, '_run', lambda *a, **kw: children.append(kw['environment']))
    environment = {'PATH': os.defpath}
    engines._build(project, tmp_path, environment)
    assert children[0]['CC'] == pinned
    assert 'CC' not in environment


def test_declared_compiler_pin_is_skipped_when_it_cannot_compile(project, tmp_path, monkeypatch):
    config = project / 'packages/tofu-db/.cargo/config.toml'
    config.parent.mkdir(parents=True)
    config.write_text('[env]\nCC = "/opt/rh/devtoolset-9/root/usr/bin/gcc"\n')
    children = []
    monkeypatch.setattr(engines.shutil, 'which', lambda name, **kw: '/usr/bin/' + name)
    monkeypatch.setattr(engines, '_c_compiler_accepts_date_time',
                        lambda compiler: compiler == '/usr/bin/gcc')
    monkeypatch.setattr(engines, '_run', lambda *a, **kw: children.append(kw['environment']))
    engines._build(project, tmp_path, {'PATH': os.defpath})
    assert children[0]['CC'] == '/usr/bin/gcc'


def test_build_refuses_compilers_that_cannot_compile_libmimalloc(project, tmp_path, monkeypatch):
    monkeypatch.setattr(engines.shutil, 'which', lambda name, **kw: '/usr/bin/' + name)
    monkeypatch.setattr(engines, '_c_compiler_accepts_date_time', lambda _: False)
    monkeypatch.setattr(engines, '_run', lambda *a, **kw: pytest.fail('must preflight the C compiler'))
    with pytest.raises(engines.EnginePreparationError, match='-Wdate-time'):
        engines._build(project, tmp_path, {'PATH': os.defpath})


def test_compiler_capability_probe_reports_a_missing_binary(tmp_path):
    assert engines._c_compiler_accepts_date_time(str(tmp_path / 'absent-cc')) is False


@pytest.mark.skipif(sys.platform != 'linux', reason='Linux native allocator build')
def test_build_without_c_compiler_fails_before_cargo(project, tmp_path, monkeypatch):
    monkeypatch.setattr(engines.shutil, 'which', lambda name, **kw: '/tools/cargo' if name == 'cargo' else None)
    monkeypatch.setattr(engines, '_run', lambda *a, **kw: pytest.fail('must preflight compiler'))
    with pytest.raises(engines.EnginePreparationError, match='C compiler'):
        engines._build(project, tmp_path, {'PATH': str(tmp_path)})


@pytest.mark.parametrize('deadline, elapsed, expected_timeout', [
    (1200, 0, 1170), (1200, 495, 675), (1200, 599, 571),
    (1200, 1180, 0), (1200, 1230, 0),
    (600, 0, 570), (600, 210, 360), (600, 580, 0), (600, 630, 0)])
def test_build_uses_remaining_outer_budget_and_refuses_exhausted_budget(project, monkeypatch, tmp_path, deadline, elapsed, expected_timeout):
    from types import SimpleNamespace
    import runtime_guards

    monkeypatch.setattr(engines.shutil, 'which', lambda *_a, **_kw: '/toolchain/cargo')
    monkeypatch.setattr(engines, '_c_compiler_accepts_date_time', lambda _: True)
    monkeypatch.setattr(runtime_guards, 'probe_system_resources', lambda _: SimpleNamespace(
        effective_cpu_count=12, effective_memory_available_mb=4096))
    monkeypatch.setattr(engines.time, 'monotonic', lambda: elapsed)
    real_run = engines._run
    observed = []

    def compile(command, **kwargs):
        observed.append(kwargs['timeout'])
        if kwargs['timeout'] == 0:
            return real_run(command, **kwargs)
        return ''

    monkeypatch.setattr(engines, '_run', compile)
    token = engines._deadline.set(deadline)
    try:
        if expected_timeout:
            engines._build(project, tmp_path, {})
        else:
            monkeypatch.setattr(engines, '_sync_build_snapshot', lambda *_a, **_kw: None)
            monkeypatch.setattr(engines.subprocess, 'Popen', lambda *_a, **_kw: pytest.fail('expired budget must not spawn'))
            with pytest.raises(engines.EnginePreparationError, match='time budget exhausted'):
                engines._build(project, tmp_path, {})
    finally:
        engines._deadline.reset(token)
    assert observed == [expected_timeout]


def test_retry_reuses_host_cached_engine_before_network_or_compilation(project, monkeypatch):
    cached = binary(project / 'packages/tofu-db/target/update-build-host-key/release/tofu-db',
                    engines.source_fingerprint(project))
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: pytest.fail('verified cached engine needs no network'))
    monkeypatch.setattr(engines, '_build', lambda *_: pytest.fail('verified cached engine needs no compile'))
    assert engines.prepare(project, {}, uncertified_override=OVERRIDE)
    engines.verify_current(project / 'packages/tofu-db/target/release/tofu-db', project)


def test_build_preserves_explicit_profile_overrides(project, tmp_path, monkeypatch):
    monkeypatch.setattr(engines.shutil, 'which', lambda name, **kw: '/tools/' + name)
    monkeypatch.setattr(engines, '_c_compiler_accepts_date_time', lambda _: True)
    children = []
    monkeypatch.setattr(engines, '_run', lambda *a, **kw: children.append(kw['environment']))
    choices = {'CARGO_BUILD_JOBS': '2', 'CARGO_PROFILE_RELEASE_CODEGEN_UNITS': '8',
               'CARGO_PROFILE_RELEASE_LTO': 'true', 'CARGO_PROFILE_RELEASE_INCREMENTAL': 'false'}
    engines._build(project, tmp_path, choices)
    assert all(children[0][key] == value for key, value in choices.items())


def test_staged_path_dependency_closure_is_accepted_by_cargo(project):
    """Exercise Cargo's workspace boundary, not merely the copied file layout."""
    import shutil
    import subprocess

    cargo = shutil.which('cargo')
    if cargo is None:
        pytest.skip('Cargo metadata requires the Cargo executable; no build is performed')
    runtime, _ = _write_path_dependency_chain(project)
    manifest = runtime / 'Cargo.toml'
    manifest.write_text(manifest.read_text().replace(
        'version = "0.1.0"', 'version = "0.1.0"\nedition.workspace = true'))
    crate = project / 'packages/tofu-db'
    # The generic project fixture has a deliberately non-TOML placeholder lock.
    (crate / 'Cargo.lock').unlink()
    snapshot = crate / 'target/update-source'
    engines._sync_build_snapshot(project, crate, snapshot)
    result = subprocess.run(
        [cargo, 'metadata', '--offline', '--no-deps', '--format-version', '1'],
        cwd=snapshot, capture_output=True, text=True)
    assert result.returncode == 0, result.stderr
    packages = json.loads(result.stdout)['packages']
    engine = next(package for package in packages if package['name'] == 'tofu-db')
    dependency = next(item for item in engine['dependencies'] if item['name'] == 'tofu-runtime')
    assert Path(dependency['path']) == snapshot.parent / 'tofu-runtime'


def test_continuous_source_changes_exhaust_bounded_recovery_without_publication(project, monkeypatch):
    dest = binary(project / 'packages/tofu-db/target/release/tofu-db', '0' * 64)
    old, config = dest.read_bytes(), (project / '.env').read_bytes()
    builds = []
    monkeypatch.setattr(engines, 'SOURCE_PREPARATION_SETTLE_SECONDS', 0)
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    def build(root, staging, env):
        builds.append(staging)
        candidate = binary(staging / 'new', engines.source_fingerprint(root))
        (root / 'packages/tofu-db/src/lib.rs').write_text(f'edit {len(builds)}')
        return candidate
    monkeypatch.setattr(engines, '_build', build)
    with pytest.raises(engines.EnginePreparationError, match='Automatic preparation retries were exhausted') as failure:
        engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert 'current server is still running' in str(failure.value)
    assert 'then choose Restart again' in str(failure.value)
    assert len(builds) == engines.SOURCE_PREPARATION_MAX_ATTEMPTS
    assert dest.read_bytes() == old and (project / '.env').read_bytes() == config
    assert all(not stage.exists() for stage in builds)
    assert not list(dest.parent.glob('tofu-db.bak-*'))


def test_source_change_during_semantic_validation_rebuilds_before_publication(project, monkeypatch):
    builds, validations = [], []
    monkeypatch.setattr(engines, 'SOURCE_PREPARATION_SETTLE_SECONDS', 0)
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    def build(root, staging, env):
        builds.append(engines.source_fingerprint(root))
        return binary(staging / 'new', builds[-1])
    def validate(candidate, root, env):
        validations.append(engines.build_identity(candidate)['source_sha256'])
        if len(validations) == 1:
            (root / 'packages/tofu-db/src/lib.rs').write_text('edited during validation')
    monkeypatch.setattr(engines, '_build', build)
    monkeypatch.setattr(engines, '_validate_candidate', validate)
    assert engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert len(builds) == 2 and builds == validations and builds[0] != builds[1]
    engines.verify_current(project / 'packages/tofu-db/target/release/tofu-db', project)


def test_config_change_is_not_automatically_accepted_even_with_source_drift(project, monkeypatch):
    builds = []
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    def build(root, staging, env):
        builds.append(staging)
        candidate = binary(staging / 'new', engines.source_fingerprint(root))
        (root / 'packages/tofu-db/src/lib.rs').write_text('source drift')
        with (root / '.env').open('a') as config:
            config.write('TOFUDB_TRANSPORT=embedded\n')
        return candidate
    monkeypatch.setattr(engines, '_build', build)
    with pytest.raises(engines.EnginePreparationError, match='Storage configuration changed'):
        engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert len(builds) == 1
    assert 'TOFUDB_TRANSPORT=embedded' in (project / '.env').read_text()
    assert not (project / 'packages/tofu-db/target/release/tofu-db').exists()


def test_config_change_cannot_escape_through_cached_success(project, monkeypatch):
    binary(project / 'packages/tofu-db/target/release/tofu-db', engines.source_fingerprint(project))
    def verify_pin(*_):
        with (project / '.env').open('a') as config:
            config.write('TOFUDB_TRANSPORT=embedded\n')
    monkeypatch.setattr(engines, '_verify_pin', verify_pin)
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: pytest.fail('configuration change must not download'))
    monkeypatch.setattr(engines, '_build', lambda *_: pytest.fail('configuration change must not build'))
    with pytest.raises(engines.EnginePreparationError, match='Storage configuration changed'):
        engines.prepare(project, {}, uncertified_override=OVERRIDE)


def test_mismatched_build_without_source_drift_is_not_retried(project, monkeypatch):
    builds = []
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    def build(root, staging, env):
        builds.append(staging)
        return binary(staging / 'wrong', '0' * 64)
    monkeypatch.setattr(engines, '_build', build)
    with pytest.raises(engines.EnginePreparationError, match='does not match'):
        engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert len(builds) == 1
    assert not (project / 'packages/tofu-db/target/release/tofu-db').exists()


def test_retry_cancellation_releases_lock_and_restores_context(project, monkeypatch):
    builds = []
    parent_deadline, parent_phase = engines._deadline.get(), engines._progress_phase.get()
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    def build(root, staging, env):
        builds.append(staging)
        candidate = binary(staging / 'new', engines.source_fingerprint(root))
        (root / 'packages/tofu-db/src/lib.rs').write_text('source drift')
        return candidate
    def interrupt(_):
        raise KeyboardInterrupt()
    monkeypatch.setattr(engines, '_build', build)
    monkeypatch.setattr(engines, 'time', SimpleNamespace(monotonic=time.monotonic, sleep=interrupt))
    with pytest.raises(KeyboardInterrupt):
        engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert len(builds) == 1 and not builds[0].exists()
    assert engines._deadline.get() == parent_deadline
    assert engines._progress_phase.get() == parent_phase
    with engines._prepare_lock(project / 'packages/tofu-db/target/.engine-update.lock'):
        pass


@pytest.mark.parametrize('exhaust_budget', [False, True])
def test_source_recovery_uses_original_deadline(project, monkeypatch, exhaust_budget):
    now, deadlines = [100.0], []
    monkeypatch.setattr(engines, 'time', SimpleNamespace(
        monotonic=lambda: now[0],
        sleep=lambda seconds: now.__setitem__(0, now[0] + seconds)))
    monkeypatch.setattr(engines, 'PREPARATION_TOTAL_TIMEOUT_SECONDS', 30)
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    def build(root, staging, env):
        deadlines.append(engines._deadline.get())
        candidate = binary(staging / 'new', engines.source_fingerprint(root))
        if len(deadlines) == 1:
            now[0] += 31 if exhaust_budget else 4
            (root / 'packages/tofu-db/src/lib.rs').write_text('source drift')
        return candidate
    monkeypatch.setattr(engines, '_build', build)
    if exhaust_budget:
        with pytest.raises(engines.EnginePreparationError, match='timed out'):
            engines.prepare(project, {}, uncertified_override=OVERRIDE)
        assert deadlines == [130.0]
    else:
        assert engines.prepare(project, {}, uncertified_override=OVERRIDE)
        assert deadlines == [130.0, 130.0]
    assert engines._deadline.get() == float('inf')


def test_queued_preparation_hashes_source_after_lock_acquisition(project, monkeypatch):
    from contextlib import contextmanager
    original_lock, builds, frames = engines._prepare_lock, [], []
    @contextmanager
    def changing_queue(path):
        with original_lock(path):
            (project / 'packages/tofu-db/src/lib.rs').write_text('changed while waiting for lock')
            yield
    def build(root, staging, env):
        builds.append(staging)
        return binary(staging / 'new', engines.source_fingerprint(root))
    monkeypatch.setattr(engines, '_prepare_lock', changing_queue)
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    monkeypatch.setattr(engines, '_build', build)
    with engines.observe_preparation(frames.append):
        assert engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert len(builds) == 1
    assert 'retrying' not in [frame['phase'] for frame in frames]


def test_disappearing_source_during_retry_is_not_a_packaged_install(project, monkeypatch):
    monkeypatch.setattr(engines, 'SOURCE_PREPARATION_SETTLE_SECONDS', 0)
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    builds = []
    def build(root, staging, env):
        builds.append(staging)
        candidate = binary(staging / 'new', engines.source_fingerprint(root))
        (root / 'packages/tofu-db/Cargo.toml').unlink()
        return candidate
    monkeypatch.setattr(engines, '_build', build)
    with pytest.raises(engines.EnginePreparationError, match='Automatic preparation retries were exhausted'):
        engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert len(builds) == 1
    assert not (project / 'packages/tofu-db/target/release/tofu-db').exists()


@pytest.mark.parametrize('during_identity', [False, True])
def test_source_change_during_publication_does_not_retry_with_stale_pins(project, monkeypatch, during_identity):
    from scripts import deploy_tofudb_engine
    original_deploy, deployments = deploy_tofudb_engine.deploy, []
    original_identity = engines.build_identity
    def identity(candidate):
        result = original_identity(candidate)
        if deployments and during_identity:
            (project / 'packages/tofu-db/src/lib.rs').write_text('changed during final identity check')
        return result
    monkeypatch.setattr(engines, 'build_identity', identity)
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    monkeypatch.setattr(engines, '_build', lambda root, staging, env:
                        binary(staging / 'new', engines.source_fingerprint(root)))
    def deploy(args, **kwargs):
        result = original_deploy(args, **kwargs)
        deployments.append(result)
        if not during_identity:
            (project / 'packages/tofu-db/src/lib.rs').write_text('changed during publication')
        return result
    monkeypatch.setattr(deploy_tofudb_engine, 'deploy', deploy)
    with pytest.raises(engines.EnginePreparationError, match='engine was published, but activation was cancelled'):
        engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert len(deployments) == 1
    dest = project / 'packages/tofu-db/target/release/tofu-db'
    assert dest.exists()
    assert f'TOFUDB_EXPECTED_SHA256={hashlib.sha256(dest.read_bytes()).hexdigest()}' in (project / '.env').read_text()


@pytest.mark.parametrize('cached', [False, True])
@pytest.mark.parametrize('boundary_change', ['configuration', 'deadline'])
def test_final_source_hash_cannot_hide_config_change_or_expired_budget(
        project, monkeypatch, cached, boundary_change):
    original_fingerprint = engines.source_fingerprint
    expected = original_fingerprint(project)
    dest = project / 'packages/tofu-db/target/release/tofu-db'
    if cached:
        binary(dest, expected)
    config = (project / '.env').read_bytes()
    now, armed = [100.0], [False]
    monkeypatch.setattr(engines, 'time', SimpleNamespace(monotonic=lambda: now[0], sleep=lambda _: None))
    monkeypatch.setattr(engines, 'PREPARATION_TOTAL_TIMEOUT_SECONDS', 30)
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    monkeypatch.setattr(engines, '_build', lambda root, staging, env: binary(staging / 'new', expected))
    def arm(*_):
        armed[0] = True
    monkeypatch.setattr(engines, '_verify_pin' if cached else '_validate_candidate', arm)
    def fingerprint(root):
        value = original_fingerprint(root)
        if armed[0]:
            armed[0] = False
            if boundary_change == 'configuration':
                with (root / '.env').open('a') as handle:
                    handle.write('TOFUDB_TRANSPORT=embedded\n')
            else:
                now[0] += 31
        return value
    monkeypatch.setattr(engines, 'source_fingerprint', fingerprint)
    reason = 'Storage configuration changed' if boundary_change == 'configuration' else 'timed out'
    with pytest.raises(engines.EnginePreparationError, match=reason):
        engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert dest.exists() == cached
    if boundary_change == 'deadline':
        assert (project / '.env').read_bytes() == config


@pytest.mark.parametrize('change_source', [False, True])
def test_failed_probe_only_recovers_when_source_changed(project, monkeypatch, change_source):
    builds, probes = [], []
    monkeypatch.setattr(engines, 'SOURCE_PREPARATION_SETTLE_SECONDS', 0)
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    def build(root, staging, env):
        builds.append(staging)
        return binary(staging / 'new', engines.source_fingerprint(root))
    def validate(candidate, root, env):
        probes.append(candidate)
        if len(probes) == 1:
            if change_source:
                (root / 'packages/tofu-db/src/lib.rs').write_text('changed during probe startup')
            engines._run([sys.executable, '-c', 'raise SystemExit(1)'], cwd=root, environment=env,
                         timeout=engines.PREPARATION_TOTAL_TIMEOUT_SECONDS,
                         progress='Validating storage engine')
    monkeypatch.setattr(engines, '_build', build)
    monkeypatch.setattr(engines, '_validate_candidate', validate)
    if change_source:
        assert engines.prepare(project, {}, uncertified_override=OVERRIDE)
        assert len(builds) == len(probes) == 2
        engines.verify_current(project / 'packages/tofu-db/target/release/tofu-db', project)
    else:
        with pytest.raises(engines.EngineCommandFailedError, match='failed .*exit 1'):
            engines.prepare(project, {}, uncertified_override=OVERRIDE)
        assert len(builds) == len(probes) == 1
        assert not (project / 'packages/tofu-db/target/release/tofu-db').exists()


@pytest.mark.skipif(os.name == 'nt', reason='POSIX child signal return codes')
@pytest.mark.parametrize('signal_number', [15, 9])
def test_signalled_probe_is_terminal_despite_source_drift(project, monkeypatch, signal_number):
    builds = []
    config = (project / '.env').read_bytes()
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    def build(root, staging, env):
        builds.append(staging)
        return binary(staging / 'new', engines.source_fingerprint(root))
    def validate(candidate, root, env):
        (root / 'packages/tofu-db/src/lib.rs').write_text('source drift coincides with child signal')
        engines._run([sys.executable, '-c', f'import os; os.kill(os.getpid(), {signal_number})'],
                     cwd=root, environment=env, timeout=engines.PREPARATION_TOTAL_TIMEOUT_SECONDS,
                     progress='Validating storage engine')
    monkeypatch.setattr(engines, '_build', build)
    monkeypatch.setattr(engines, '_validate_candidate', validate)
    frames = []
    with engines.observe_preparation(frames.append):
        with pytest.raises(engines.EnginePreparationCancelledError, match='terminated by signal'):
            engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert len(builds) == 1 and not builds[0].exists()
    assert 'retrying' not in [frame['phase'] for frame in frames]
    assert not (project / 'packages/tofu-db/target/release/tofu-db').exists()
    assert (project / '.env').read_bytes() == config


@pytest.mark.parametrize('reason', ['cancelled', 'timed out'])
def test_probe_cancellation_or_timeout_is_not_retried_even_with_source_drift(project, monkeypatch, reason):
    builds = []
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    def build(root, staging, env):
        builds.append(staging)
        return binary(staging / 'new', engines.source_fingerprint(root))
    def validate(candidate, root, env):
        (root / 'packages/tofu-db/src/lib.rs').write_text('source drift coincides with cancellation')
        raise engines.EnginePreparationError(f'Storage engine preparation {reason}.')
    monkeypatch.setattr(engines, '_build', build)
    monkeypatch.setattr(engines, '_validate_candidate', validate)
    with pytest.raises(engines.EnginePreparationError, match=reason):
        engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert len(builds) == 1 and not builds[0].exists()
    assert not (project / 'packages/tofu-db/target/release/tofu-db').exists()


def test_configuration_change_during_publication_refuses_without_retry(project, monkeypatch):
    from scripts import deploy_tofudb_engine
    original_deploy, deployments = deploy_tofudb_engine.deploy, []
    monkeypatch.setattr(engines, '_prebuilt', lambda *_: None)
    monkeypatch.setattr(engines, '_build', lambda root, staging, env:
                        binary(staging / 'new', engines.source_fingerprint(root)))
    def deploy(args, **kwargs):
        result = original_deploy(args, **kwargs)
        deployments.append(result)
        with (project / '.env').open('a') as handle:
            handle.write('TOFUDB_TRANSPORT=embedded\n')
        return result
    monkeypatch.setattr(deploy_tofudb_engine, 'deploy', deploy)
    with pytest.raises(engines.EnginePreparationError, match='Storage configuration changed'):
        engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert len(deployments) == 1
    assert 'TOFUDB_TRANSPORT=embedded' in (project / '.env').read_text()


@pytest.mark.parametrize('stage', ['installed', 'cached', 'download'])
def test_cancellation_is_terminal_even_in_repair_fallbacks(project, monkeypatch, stage):
    dest = binary(project / 'packages/tofu-db/target/release/tofu-db', '0' * 64)
    cached = binary(project / 'packages/tofu-db/target/update-build/release/tofu-db', '0' * 64)
    old, config = dest.read_bytes(), (project / '.env').read_bytes()
    original_identity = engines.build_identity
    def cancelled(*_):
        raise engines.EnginePreparationCancelledError('Storage engine preparation was cancelled.')
    def identity(candidate):
        if candidate == (dest if stage == 'installed' else cached):
            cancelled()
        return original_identity(candidate)
    if stage in ('installed', 'cached'):
        monkeypatch.setattr(engines, 'build_identity', identity)
        monkeypatch.setattr(engines, '_prebuilt', lambda *_: pytest.fail('cancel must not download'))
    else:
        monkeypatch.setattr(engines, '_prebuilt', cancelled)
    monkeypatch.setattr(engines, '_build', lambda *_: pytest.fail('cancel must not compile'))
    frames = []
    with engines.observe_preparation(frames.append):
        with pytest.raises(engines.EnginePreparationCancelledError, match='cancelled'):
            engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert 'retrying' not in [frame['phase'] for frame in frames]
    assert dest.read_bytes() == old and (project / '.env').read_bytes() == config


@pytest.mark.parametrize('failure', ['disappeared', 'permission'])
def test_fingerprint_input_disappearance_recovers_but_io_failure_does_not(project, monkeypatch, failure):
    dest = binary(project / 'packages/tofu-db/target/release/tofu-db', '0' * 64)
    source = project / 'packages/tofu-db/src/lib.rs'
    old, config = dest.read_bytes(), (project / '.env').read_bytes()
    monkeypatch.setattr(engines, 'SOURCE_PREPARATION_SETTLE_SECONDS', 0)
    original_open = Path.open
    changed = False
    def open_path(path, *args, **kwargs):
        nonlocal changed
        if path == source and args == ('rb',) and not changed:
            changed = True
            if failure == 'disappeared':
                source.unlink()  # Already enumerated; the next scan sees the new tree.
            else:
                raise PermissionError('source is unreadable')
        return original_open(path, *args, **kwargs)
    monkeypatch.setattr(Path, 'open', open_path)
    monkeypatch.setattr(engines, '_prebuilt',
                        lambda root, staging, _env: binary(staging / 'new', engines.source_fingerprint(root)))
    frames = []
    with engines.observe_preparation(frames.append):
        if failure == 'disappeared':
            assert engines.prepare(project, {}, uncertified_override=OVERRIDE)
        else:
            with pytest.raises(PermissionError, match='unreadable'):
                engines.prepare(project, {}, uncertified_override=OVERRIDE)
    assert ('retrying' in [frame['phase'] for frame in frames]) == (failure == 'disappeared')
    if failure == 'disappeared':
        engines.verify_current(dest, project)
        assert frames[-1]['recovering'] is True
    else:
        assert dest.read_bytes() == old and (project / '.env').read_bytes() == config
