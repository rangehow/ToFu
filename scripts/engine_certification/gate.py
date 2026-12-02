"""Certify one commit's storage engine: GATE-PUBLISH-CARRY's engine gate as one command.

Entry: ``scripts/engine_certify.py`` (``main`` below). Runs every check of
``serverctl_pkg.engine_certification.REQUIRED_CHECKS`` in a private detached
checkout and publishes the write-once record only when all pass.
"""
from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from dataclasses import asdict, dataclass, field
from datetime import datetime, timezone
import getpass
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import sys
import time

REPO_ROOT = Path(__file__).resolve().parents[2]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from serverctl_pkg import engine_certification as certification  # noqa: E402
from serverctl_pkg import native_engine  # noqa: E402
from serverctl_pkg.restart_budget import NATIVE_DAEMON_STOP_SECONDS  # noqa: E402

PACKAGE = Path(__file__).resolve().parent
FF_NATIVE_TESTS = (
    'tests/conversation/test_nontail_resume_no_loss.py', 'tests/conversation/test_conversation_commands_v3.py',
    'tests/turn_lifecycle', 'tests/storage_authority_sql/test_turns_delta_sync.py',
    'tests/project_mod/test_coordinator_session_control.py', 'tests/conversation/test_coordinator_session_control.py',
    'tests/api/test_api_v1_client_crash.py', 'tests/router', 'tests/model_routing', 'tests/api/test_api_v4_router.py',
    'tests/api/test_project_creation_router.py', 'tests/api/test_api_v4_session_model.py',
    'tests/tools/test_tool_exposure_policy.py', 'tests/tasks_pkg/test_approval_dialog_renders_risk.py',
    'tests/llm_dispatch', 'tests/error_envelope', 'tests/key_stats', 'tests/conversation/test_restart_resume.py',
    'tests/server/test_execution_lifespan.py', 'tests/project_mod/test_coordinator_restart_recovery.py',
    'tests/project_mod/test_coordinator_wake_durability.py', 'tests/project_mod/test_project_dispatch_recovery.py',
    'tests/project_mod/test_project_dispatch_wake.py', 'tests/project_mod/test_project_dispatch_repository.py',
    'tests/storage/test_project_dispatch_repository_segments.py',
    'tests/storage/test_project_dispatch_wake_contention.py', 'tests/storage/test_project_dispatch_segments.py',
    'tests/conversation/test_worker_exit_recovery.py', 'tests/project_mod/test_landing_verification.py',
    'tests/channels', 'tests/server/test_server_shutdown_lifecycle.py',
    'tests/server/test_native_storage_service.py', 'tests/server/test_application_restart_control.py',
    'tests/storage/test_native_storage_connection.py', 'tests/server/test_server_manager.py',
    'tests/scheduler/test_scheduler_storage_backup.py', 'tests/storage/test_native_fastpath_auto.py',
    'tests/storage/test_storage_v2_client.py', 'tests/server/test_native_storage_host_plan.py',
)
FF_NATIVE_PYTEST_ARGS = ('-p', 'no:napari', '--timeout=900', '--tb=short', '-q', '-k', 'tofudb or native')
FF_NATIVE_WORKERS = '6'
LOAD_ARGS = ('--scales', '1,3', '--duration', '300', '--seed-scale', '0.1', '--run-id', 'certify')
SECRET_ENGINE_KEYS = ('TOFUDB_BIN', 'TOFUDB_EXPECTED_SHA256')


class CertificationError(RuntimeError):
    """The command cannot run as asked; nothing was certified."""


@dataclass
class Check:
    id: str
    verdict: str
    started_utc: str
    seconds: float
    argv: list = field(default_factory=list)
    rc: int | None = None
    log: dict | None = None
    summary: dict = field(default_factory=dict)


def _call(op: str, payload: dict):
    from tofu_db import _ops_rust_bridge
    try:
        return _ops_rust_bridge.call(f'scripts.engine_certification.{op}', payload)
    except _ops_rust_bridge.RustRpcError as exc:
        if exc.error_type == 'CertificationError':
            raise CertificationError(exc.message) from None
        raise


def _utc() -> str: return datetime.now(timezone.utc).isoformat(timespec='seconds')
def snapshot_authority(source: Path, target: Path) -> None: _call('snapshot_authority', {'source': str(source), 'target': str(target)})
def clean_stop_verdict(log_text: str, wal_sizes: dict[str, int], seed_present: bool) -> tuple[bool, dict]:
    ok, summary = _call('clean_stop_verdict', {'log_text': log_text, 'wal_sizes': wal_sizes, 'seed_present': seed_present})
    return bool(ok), summary
def _expected_rows(source: str) -> tuple[list, int]:
    december, november = _call('expected_rows', {'source': source})
    return december, int(november)
def drill_verdict(probes: dict[str, dict], legs: dict[tuple[str, str], dict]) -> tuple[bool, dict]:
    ok, summary = _call('drill_verdict', {'probes': probes, 'legs': [[s, e, leg] for (s, e), leg in legs.items()]})
    return bool(ok), summary
def parse_verify(text: str) -> dict: return _call('parse_verify', {'text': text})
def failed_test_files(junit: Path, checkout: Path, selection: list[str] | None = None) -> list[str]:
    return _call('failed_test_files', {'junit': str(junit), 'checkout': str(checkout), 'selection': selection})
def failing_testcases(junit: Path) -> list[tuple[str, str]]:
    return [tuple(pair) for pair in _call('failing_testcases', {'junit': str(junit)})]
def require_recovered_testcases(first: Path, rerun: Path, checkout: Path, selection: list[str]) -> None:
    _call('require_recovered_testcases', {'first': str(first), 'rerun': str(rerun), 'checkout': str(checkout), 'selection': selection})


class Certification:
    def __init__(self, repo: Path, commit: str, fixture: Path, work_root: Path,
                 previous: list[Path], note: str, argv: list[str], *, cache_root: Path | None = None):
        self.repo, self.commit, self.fixture = repo, commit, fixture
        self.run_id = f'{datetime.now(timezone.utc):%Y%m%dT%H%M%SZ}-{commit[:12]}'
        self.work = work_root / 'runs' / self.run_id
        self.cache = cache_root if cache_root is not None else work_root / 'cache'
        self.evidence = certification.certifications_root(repo) / 'runs' / self.run_id
        self.checkout = self.work / 'checkout'
        self.previous_paths, self.note, self.argv = previous, note, argv
        self.checks: list[Check] = []
        environment = {key: value for key, value in os.environ.items() if key not in SECRET_ENGINE_KEYS}
        self.environment = native_engine.resolve_cargo_source(environment, root=repo).environment

    def _run(self, check_id: str, argv: list, *, log_name: str | None = None, cwd: Path | None = None,
             environment: dict | None = None) -> tuple[int, Path]:
        log = self.evidence / (log_name or f'{check_id}.log')
        with log.open('ab') as sink:
            sink.write(f'# {_utc()} {json.dumps([str(arg) for arg in argv])}\n'.encode())
            sink.flush()
            child = subprocess.Popen([str(arg) for arg in argv], cwd=str(cwd or self.checkout),
                                     env=environment or self.environment, stdin=subprocess.DEVNULL,
                                     stdout=sink, stderr=subprocess.STDOUT, start_new_session=True)
            try:
                return child.wait(), log
            except BaseException:
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                child.wait()
                raise

    def _record(self, check_id: str, started: float, started_utc: str, ok: bool, *, argv=(), rc=None,
                log: Path | None = None, **summary) -> Check:
        check = Check(check_id, 'pass' if ok else 'fail', started_utc, round(time.monotonic() - started, 1),
                      [str(arg) for arg in argv], rc,
                      {'path': str(log), 'sha256': certification.sha256_file(log)} if log and log.exists() else None, summary)
        self.checks.append(check)
        print(f'[{check.verdict}] {check_id} ({check.seconds:.0f}s) {json.dumps(summary, default=str)[:400]}', flush=True)
        return check

    @property
    def python(self) -> Path:
        return self.checkout / '.venv/bin/python3'

    def build(self) -> Path | None:
        started, at, out = time.monotonic(), _utc(), self.work / 'build.json'
        argv = [self.python, PACKAGE / 'checkout_tasks.py', 'build', self.checkout, self.cache / 'build', out]
        rc, log = self._run('build', argv)
        result = json.loads(out.read_text()) if rc == 0 and out.exists() else {}
        ok = rc == 0 and result.get('build_info', {}).get('source_sha256') == result.get('source_sha256')
        self._record('build', started, at, ok, argv=argv, rc=rc, log=log, compile_seconds=result.get('compile_seconds'),
                     source_sha256=result.get('source_sha256'), companions=result.get('companions'))
        return Path(result['binary']) if ok else None

    def certify(self, check_id: str, candidate: Path, output: Path, extra: dict) -> bool:
        started, at = time.monotonic(), _utc()
        argv = [self.python, '-m', 'serverctl_pkg.native_engine', '--project', self.checkout, '--prepare-only', output, '--candidate', candidate]
        rc, log = self._run(check_id, argv, environment={**self.environment, 'PYTHONPATH': str(self.checkout), **extra})
        return self._record(check_id, started, at, rc == 0, argv=argv, rc=rc, log=log, environment=extra, output=str(output)).verdict == 'pass'

    def cargo(self) -> bool:
        cargo = native_engine.resolve_cargo_source(self.environment).cargo
        manifest = ['--manifest-path', 'packages/tofu-db/Cargo.toml', '--lib', '--locked']
        environment = {**self.environment, 'CARGO_TARGET_DIR': str(self.cache / 'cargo-test-target')}
        results = []
        for check_id, selection, private_tmp in (('cargo-lib', ['--skip', 'fastpath::'], True), ('cargo-fastpath', ['fastpath::'], False)):
            started, at = time.monotonic(), _utc()
            if not cargo:
                results.append(self._record(check_id, started, at, False, missing='cargo').verdict)
                continue
            scratch = self.work / f'tmp-{check_id}' if private_tmp else None
            argv = [cargo, 'test', *manifest, '--', *selection]
            try:
                if scratch:
                    scratch.mkdir(parents=True, exist_ok=True)
                check_env = {**environment, **({'TMPDIR': str(scratch)} if scratch else {})}
                rc, log = self._run(check_id, argv, environment=check_env)
                ok, summary = self._cargo_serial_recheck(check_id, cargo, manifest, rc, log, check_env)
            finally:
                if scratch:
                    shutil.rmtree(scratch, ignore_errors=True)
            results.append(self._record(check_id, started, at, ok, argv=argv, rc=rc, log=log, **summary).verdict)
        return results == ['pass', 'pass']

    def _cargo_serial_recheck(self, check_id, cargo, manifest, rc, log, environment) -> tuple[bool, dict]:
        summary = {'first_rc': rc, 'serial_reruns': []}
        if rc == 0:
            return True, summary
        parsed = _call('parse_cargo_failures', {'rc': rc, 'log_path': str(log)})
        if not parsed['eligible']:
            return False, summary
        passed = True
        for index, name in enumerate(parsed['names']):
            argv = [cargo, 'test', *manifest, name, '--', '--exact', '--test-threads=1']
            rerun_rc, rerun_log = self._run(check_id, argv, environment=environment, log_name=f'{check_id}-serial-{index}.log')
            passed = bool(_call('cargo_rerun_passed', {'rc': rerun_rc, 'log_path': str(rerun_log)})) and passed
            summary['serial_reruns'].append({'test': name, 'argv': [str(arg) for arg in argv], 'rc': rerun_rc,
                                             'log': {'path': str(rerun_log), 'sha256': certification.sha256_file(rerun_log)}})
        summary['classification'] = 'load/timing flake: passed serially' if passed else 'failed serially: a real failure'
        return passed, summary

    def ff_native(self, engine: Path) -> bool:
        started, at = time.monotonic(), _utc()
        plan = _call('ff_native_plan', {'checkout': str(self.checkout), 'tests': list(FF_NATIVE_TESTS)})
        present, missing, first_junit = plan['present'], plan['missing'], self.evidence / 'ff-native.xml'
        argv = [self.python, PACKAGE / 'checkout_tasks.py', 'lane', self.checkout, engine, first_junit, FF_NATIVE_WORKERS, *FF_NATIVE_PYTEST_ARGS, *present]
        rc, log = self._run('ff-native', argv)
        summary = {'missing_in_checkout': missing, 'first_rc': rc}
        if rc == 0:
            return self._record('ff-native', started, at, True, argv=argv, rc=rc, log=log, **summary).verdict == 'pass'
        summary['failed_files'] = []
        if rc != 1:
            summary['classification'] = 'pytest did not complete with test failures'
            return self._record('ff-native', started, at, False, argv=argv, rc=rc, log=log, **summary).verdict == 'pass'
        try:
            failed = failed_test_files(first_junit, self.checkout, present)
        except (OSError, ValueError) as exc:
            summary.update(classification='incomplete or unmappable failure report', report_error=str(exc))
            return self._record('ff-native', started, at, False, argv=argv, rc=rc, log=log, **summary).verdict == 'pass'
        summary['failed_files'] = failed
        if not failed:
            return self._record('ff-native', started, at, False, argv=argv, rc=rc, log=log, **summary).verdict == 'pass'
        rerun_junit = self.evidence / 'ff-native-serial-rerun.xml'
        rerun_argv = [self.python, PACKAGE / 'checkout_tasks.py', 'lane', self.checkout, engine, rerun_junit, '0', *FF_NATIVE_PYTEST_ARGS, *failed]
        rerun_rc, rerun_log = self._run('ff-native', rerun_argv, log_name='ff-native-serial-rerun.log')
        summary.update(rerun_rc=rerun_rc, rerun_log={'path': str(rerun_log), 'sha256': certification.sha256_file(rerun_log)})
        ev = _call('ff_native_evaluate_rerun', {
            'first_junit': str(first_junit), 'rerun_junit': str(rerun_junit), 'checkout': str(self.checkout),
            'failed': failed, 'rerun_rc': rerun_rc, 'serial_cases_out': str(self.evidence / 'ff-native-serial-cases.json'),
        })
        if ev.get('rerun_report_error'):
            summary['rerun_report_error'] = ev['rerun_report_error']
        summary.update(classification=ev['classification'], serial_testcases=ev['serial_testcases'], original_failing_testcases=ev['original_failing_testcases'])
        return self._record('ff-native', started, at, bool(ev['ok']), argv=argv, rc=rc, log=log, **summary).verdict == 'pass'

    def load(self, engine: Path) -> Path | None:
        started, at, root = time.monotonic(), _utc(), self.work / 'load'
        authority = root / 'project/data/tofudb-authority'
        root.mkdir(mode=0o700, parents=True)
        (root / '.tofudb-load-test').touch()
        snapshot_authority(self.fixture, authority)
        argv = [self.python, PACKAGE / 'load_run.py', 'parent', str(NATIVE_DAEMON_STOP_SECONDS), self.checkout, '--root', root, '--engine', engine, *LOAD_ARGS]
        rc, log = self._run('load', argv, environment={**self.environment, 'PYTHONPATH': str(self.checkout)})
        wal = {path.name: path.stat().st_size for path in authority.glob('*.wal')}
        ok, summary = clean_stop_verdict(log.read_text(errors='replace'), wal, (root / 'seed.json').is_file())
        self._record('load', started, at, rc == 0 and ok, argv=argv, rc=rc, log=log, **summary)
        return root if rc == 0 and ok else None

    def rollback(self, candidate: Path, previous: dict[str, Path], load_root: Path) -> bool:
        started, at, drill = time.monotonic(), _utc(), self.work / 'drill'
        drill.mkdir()
        engines, seed, clean = {'candidate': candidate, **previous}, load_root / 'seed.json', load_root / 'project/data'
        probe_specs = [('crash', 'crash', candidate), ('killstop-candidate', 'killstop', candidate),
                       *((f'killstop-{label}', 'killstop', path) for label, path in previous.items())]

        def probe(spec):
            name, kind, engine = spec
            source, out = drill / f'source-{name}', drill / f'probe-{name}.json'
            snapshot_authority(clean / 'tofudb-authority', source / 'tofudb-authority')
            rc, _ = self._run('rollback', [self.python, PACKAGE / 'probes.py', kind, '--checkout', self.checkout, '--engine', engine, '--root', source, '--out', out], log_name=f'rollback-probe-{name}.log')
            return name, {**(json.loads(out.read_text()) if out.exists() else {}), 'rc': rc}
        with ThreadPoolExecutor(max_workers=len(probe_specs)) as pool:
            probes = dict(pool.map(probe, probe_specs))
        sources = {'clean': clean, **{name: drill / f'source-{name}' for name in probes}}

        def leg(pair):
            source, label = pair
            root, out = drill / f'leg-{source}-{label}', drill / f'leg-{source}-{label}.json'
            snapshot_authority(sources[source] / 'tofudb-authority', root / 'tofudb-authority')
            serve_rc, _ = self._run('rollback', [self.python, PACKAGE / 'probes.py', 'serve', '--checkout', self.checkout, '--engine', engines[label], '--root', root, '--out', out, '--seed', seed], log_name=f'rollback-leg-{source}-{label}.log')
            verify_log = self.evidence / f'rollback-verify-{source}-{label}.txt'
            verify_rc, _ = self._run('rollback', [engines[label], 'verify', '--data-dir', root / 'tofudb-authority'], log_name=verify_log.name, cwd=root, environment={'PATH': '/usr/bin:/bin', 'HOME': str(root), 'TOFU_DB_WRITE_OVERLAY': '1'})
            shutil.rmtree(root / 'tofudb-authority', ignore_errors=True)
            return pair, {'serve_rc': serve_rc, 'serve': json.loads(out.read_text()) if out.exists() else {}, 'verify': {'rc': verify_rc, **parse_verify(verify_log.read_text(errors='replace'))}}
        pairs = [(source, label) for source in sources for label in engines]
        with ThreadPoolExecutor(max_workers=len(pairs)) as pool:
            legs = dict(pool.map(leg, pairs))
        ok, summary = _call('finalize_rollback_drill', {
            'probes': probes, 'legs': [[s, e, v] for (s, e), v in legs.items()],
            'previous': list(previous), 'rollback_json': str(self.evidence / 'rollback.json'),
        })
        return self._record('rollback', started, at, bool(ok), **summary).verdict == 'pass'

    def previous_engines(self, candidate_source: str) -> dict[str, Path]:
        from tofu_dotenv import read_dotenv_values
        candidates = []
        deployed = native_engine.managed_engine_destination(self.repo, {**read_dotenv_values(self.repo / '.env'), **os.environ})
        if deployed.is_file():
            candidates.append(['deployed', str(deployed)])
        records = []
        for directory in certification.record_directories(self.repo):
            try:
                records.append(certification.read_record(directory))
            except certification.CertificationRecordInvalid:
                continue
        records = [record for record in records if record.source_sha256 != candidate_source]
        if records:
            candidates.append(['last-certified', str(max(records, key=lambda record: record.certified_utc).binary)])
        candidates.extend([f'previous-{index}', str(path)] for index, path in enumerate(self.previous_paths, 1))
        copied = _call('dedup_copy_previous_engines', {'candidates': candidates, 'work_engines_dir': str(self.work / 'engines'), 'library_name': certification.LIBRARY_NAME})
        return {label: Path(path) for label, path in copied.items()}

    def prepare_checkout(self) -> None:
        self.work.mkdir(parents=True)
        self.evidence.mkdir(parents=True)
        added = subprocess.run(['git', '-C', str(self.repo), 'worktree', 'add', '--detach', str(self.checkout), self.commit], capture_output=True, text=True)
        if added.returncode:
            raise CertificationError(f'git worktree add failed: {added.stderr.strip()[:600]}')
        for name in ('.venv', 'node_modules'):
            if (self.repo / name).exists():
                os.symlink(self.repo / name, self.checkout / name)

    def remove_checkout(self) -> None:
        subprocess.run(['git', '-C', str(self.repo), 'worktree', 'remove', '--force', str(self.checkout)], capture_output=True, text=True)

    def run(self, source: str) -> Path | None:
        try:
            contract = native_engine.storage_contract_sha256(self.checkout)
        except native_engine.EnginePreparationError as exc:
            raise CertificationError(f'commit {self.commit[:12]} has no storage contract identity: {exc}') from exc
        candidate, engine_dir = self.build(), self.work / 'engine'
        passed = candidate is not None and self.certify('certify', candidate, engine_dir, {}) and self.certify(
            'certify-no-online-background', candidate, self.work / 'engine-no-online-background', {'TOFU_DB_DISABLE_ONLINE_BACKGROUND': '1'})
        if passed:
            engine, previous = engine_dir / certification.BINARY_NAME, self.previous_engines(source)
            def load_and_drill():
                load_root = self.load(engine)
                return load_root is not None and self.rollback(engine, previous, load_root)
            with ThreadPoolExecutor(max_workers=3) as pool:
                passed = all([branch.result() for branch in [pool.submit(self.cargo), pool.submit(self.ff_native, engine), pool.submit(load_and_drill)]])
        verdicts = {check.id: check.verdict for check in self.checks}
        passed = passed and all(verdicts.get(check) == 'pass' for check in certification.REQUIRED_CHECKS)
        document = self.document(source, contract, passed, engine_dir)
        (self.evidence / 'result.json').write_text(json.dumps(document, indent=1, sort_keys=True))
        return publish_record(self.repo, engine_dir, document, self.run_id) if passed else None

    def document(self, source: str, contract: str, passed: bool, engine_dir: Path) -> dict:
        binary_path = engine_dir / certification.BINARY_NAME
        return _call('build_document', {
            'format': certification.RECORD_FORMAT, 'passed': passed, 'source_sha256': source, 'commit': self.commit,
            'storage_contract_sha256': contract, 'build_info': native_engine.build_identity(binary_path) if binary_path.is_file() else None,
            'work_engines_dir': str(self.work / 'engines'), 'fixture_dir': str(self.fixture),
            'checks': [asdict(check) for check in self.checks], 'certified_utc': _utc(),
            'operator': {'user': getpass.getuser(), 'host': socket.gethostname(), 'pid': os.getpid(), 'argv': self.argv, 'note': self.note},
            'run': {'id': self.run_id, 'evidence': str(self.evidence), 'work': str(self.work)},
        })


def publish_record(repo: Path, engine_dir: Path, document: dict, run_id: str) -> Path:
    final = certification.record_directory(repo, document['source_sha256'], document['storage_contract_sha256'])
    if final.exists():
        raise CertificationError(f'a certification record already exists at {final}; records are never replaced')
    staging_root = certification.certifications_root(repo) / f'.staging-{run_id}'
    staging = Path(_call('stage_publish_record', {
        'staging_root': str(staging_root), 'final_parent_name': final.parent.name, 'final_name': final.name,
        'engine_dir': str(engine_dir), 'document': document, 'binary_name': certification.BINARY_NAME,
        'library_name': certification.LIBRARY_NAME, 'record_file': certification.RECORD_FILE,
    }))
    certification.read_record(staging)
    _call('finalize_publish_record', {'staging_root': str(staging_root), 'staging': str(staging), 'final_dir': str(final)})
    return final


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description='Certify one commit\'s storage engine (the engine gate) and publish the record restart preparation deploys.')
    parser.add_argument('--fixture', required=True, type=Path, help='settled TofuDB authority directory to load-test on (read only; hard-link snapshots)')
    parser.add_argument('--commit', default='HEAD', help='commit to certify (default: HEAD)')
    parser.add_argument('--previous-engine', action='append', type=Path, default=[], help='also drill rollback against this engine (repeatable)')
    parser.add_argument('--work-root', type=Path, help="private work directory on the fixture's filesystem")
    parser.add_argument('--note', default='', help='operator note recorded with the certification')
    args = parser.parse_args(argv)
    try:
        certification_run = _prepare(args, argv if argv is not None else sys.argv[1:])
    except CertificationError as exc:
        print(f'engine_certify: refused: {exc}', file=sys.stderr)
        return 2
    try:
        certification_run.prepare_checkout()
        source, contract = native_engine.source_fingerprint(certification_run.checkout), native_engine.storage_contract_sha256(certification_run.checkout)
        existing, problem = certification.passing_record(certification_run.repo, source, contract)
        if existing is not None:
            print(f'engine_certify: {existing.summary()} already exists: {existing.directory}')
            return 0
        if certification.record_directory(certification_run.repo, source, contract).exists():
            raise CertificationError(f'{problem}; move that record aside to certify this source again')
        record = certification_run.run(source)
    except (CertificationError, native_engine.EnginePreparationError) as exc:
        print(f'engine_certify: refused: {exc}', file=sys.stderr)
        return 2
    finally:
        certification_run.remove_checkout()
    if record is None:
        failed = [check.id for check in certification_run.checks if check.verdict != 'pass']
        print(f'engine_certify: NOT certified (failed: {", ".join(failed) or "incomplete"}); nothing was recorded. Evidence: {certification_run.evidence}; work data: {certification_run.work}', file=sys.stderr)
        return 1
    shutil.rmtree(certification_run.work, ignore_errors=True)
    print(f'engine_certify: certified engine {record.name[:12]} (commit {certification_run.commit[:12]}): {record}')
    return 0


def _prepare(args, argv: list[str]) -> Certification:
    from lib.project_mod import lanes
    repo = lanes.repository(REPO_ROOT).top
    resolved = subprocess.run(['git', '-C', str(repo), 'rev-parse', '--verify', f'{args.commit}^{{commit}}'], capture_output=True, text=True)
    if resolved.returncode:
        raise CertificationError(f'unknown commit {args.commit!r}: {resolved.stderr.strip()[:300]}')
    local = lanes.local_root(lanes.repository(repo))
    work_root_raw = args.work_root or (local / 'engine-certify' if local else None)
    checked = _call('validate_prepare_paths', {
        'fixture': str(args.fixture.expanduser()),
        'work_root': str(work_root_raw.expanduser()) if work_root_raw is not None else None,
        'previous_engines': [str(p.expanduser()) for p in args.previous_engine],
    })
    return Certification(repo, resolved.stdout.strip(), Path(checked['fixture']), Path(checked['work_root']),
                         [Path(p) for p in checked['previous_engines']], args.note, argv,
                         cache_root=local / 'engine-certify/cache' if local else None)
