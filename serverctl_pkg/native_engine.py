"""Prepare the selected native engine before stopping a serving application."""
from __future__ import annotations

import argparse
import codecs
from collections.abc import Callable, Iterator, Mapping
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
import errno
import hashlib
import json
import os
from pathlib import Path, PurePosixPath
import platform
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import urllib.request

from .restart_budget import (
    NATIVE_LOCK_WAIT_SECONDS as LOCK_WAIT_TIMEOUT_SECONDS,
    NATIVE_PREPARATION_SECONDS as PREPARATION_TOTAL_TIMEOUT_SECONDS,
    NATIVE_MANIFEST_PARSE_SECONDS as MANIFEST_PARSE_TIMEOUT_SECONDS,
)

_REAL_WHICH, _REAL_RUN, _REAL_PATH_OPEN = shutil.which, subprocess.run, Path.open
SOURCE_PREPARATION_MAX_ATTEMPTS, SOURCE_PREPARATION_SETTLE_SECONDS = 3, 2.0
BUILD_FINALIZATION_RESERVE_SECONDS, RELEASE_CODEGEN_UNITS = 30, 64
MAX_LOG_BYTES, PROGRESS_INTERVAL_SECONDS = 8 * 1024 * 1024, 5.0
PROGRESS_PREFIX, PROGRESS_MAX_LINE_CHARACTERS = 'TOFU_ENGINE_PROGRESS ', 16 * 1024
DECISION_PREFIX = 'TOFU_ENGINE_DECISION '
STORAGE_CONTRACT_DIGEST_DOMAIN = b'tofu-storage-contract-v1\0'
APPLICATION_STORAGE_CONTRACTS = (
    'contracts/storage_v2.json', 'contracts/native_storage_connection_v2.json', 'contracts/tofudb_ir_v1.json',
)
ENGINE_GENERATED_SOURCE_ROOT, MANAGED_ENGINE_ROOT = 'packages/tofu-db/src', 'packages/tofu-db/target'
CERTIFICATION_GATE_LOCK = 'packages/tofu-db/target/engine-certifications/.gate.lock'
BACKGROUND_CERTIFICATION_STATUS = 'packages/tofu-db/target/engine-certifications/background.json'
_BUILD_CACHE_CHECKOUT, _COMPILER_CAPABILITY_FLAG = 'CHECKOUT', '-Wdate-time'
CACHEDIR_TAG = (
    'Signature: 8a477f597d28d172789f06886806bc55\n'
    '# This file is a cache directory tag created by Tofu for a Cargo target.\n'
    '# For information about cache directory tags see https://bford.info/cachedir/\n'
)
_SEED_EXCLUDED_NAMES = frozenset({'stable', '.build.lock'})
_REPORTED_IGNORED_TOOLCHAIN_ROOTS: set[str] = set()
_parsed_manifests: dict[str, str] = {}
_held_gate_lock: ContextVar[Path | None] = ContextVar('engine_certification_gate_lock', default=None)
_progress_observer: ContextVar[Callable[[str], None] | None] = ContextVar('engine_progress_observer', default=None)
_progress_phase: ContextVar[str | None] = ContextVar('engine_progress_phase', default=None)
_progress_recovering: ContextVar[bool] = ContextVar('engine_progress_recovering', default=False)
_compiler_probe_environment: ContextVar[dict | None] = ContextVar('native_compiler_probe_environment', default=None)
_deadline: ContextVar[float] = ContextVar('native_engine_preparation_deadline', default=float('inf'))
_ERRORS = {'ValueError': ValueError, 'PermissionError': PermissionError, 'FileNotFoundError': FileNotFoundError,
           'FileExistsError': FileExistsError, 'OSError': OSError, 'KeyError': KeyError, 'RuntimeError': RuntimeError}
_ADMISSION_OPS = frozenset({'serverctl_ne_validate_build_info', 'serverctl_ne_verify_library'})


class EnginePreparationError(RuntimeError): pass
class EnginePreparationCancelledError(RuntimeError): pass
class EngineCommandFailedError(EnginePreparationError): pass
class EngineAdmissionRefusedError(EnginePreparationError): pass
class EngineSourceChangedError(EnginePreparationError): pass


class UncertifiedEngineRefusedError(EnginePreparationError):
    def __init__(self, message: str, decision: dict):
        super().__init__(message)
        self.decision = decision


@dataclass(frozen=True)
class CommandOutput:
    stdout: str
    stderr: str


@dataclass(frozen=True)
class UncertifiedEngineOverride:
    decision_id: str
    operator: str
    reason: str

    @classmethod
    def from_payload(cls, payload) -> UncertifiedEngineOverride:
        return cls(**_rcall('serverctl_ne_parse_override', {'raw': payload}, wrap_prep=False))

    def payload(self) -> dict:
        return {'decisionId': self.decision_id, 'operator': self.operator, 'reason': self.reason}

    def certification_note(self) -> str:
        return f'UNCERTIFIED operator override {self.decision_id} by {self.operator}: {self.reason}'


@dataclass(frozen=True)
class CargoResolution:
    cargo: str | None
    environment: dict[str, str]
    source: str
    ignored: tuple[str, ...]


def _rcall(op: str, payload: dict | None = None, *, wrap_prep: bool = True):
    try:
        try:
            from serverctl_pkg._rust_bridge import call
            return call(op, payload, sanitize=True)
        except ImportError:
            t = Path(__file__).resolve().parents[1] / 'packages/tofu-runtime-ops/target'
            cli = _REAL_WHICH('tofu-runtime-ops-cli') or next(
                (str(c) for c in (t / 'release/tofu-runtime-ops-cli', t / 'debug/tofu-runtime-ops-cli') if c.is_file() and os.access(c, os.X_OK)), None)
            if not cli:
                raise RuntimeError('Rust tofu-runtime-ops-cli binary not found')
            proc = _REAL_RUN([cli, op], input=json.dumps(payload or {}), capture_output=True, text=True, check=False)
            if proc.returncode != 0:
                try:
                    err = json.loads(proc.stderr.strip().splitlines()[-1])
                    raise _ERRORS.get(err.get('error_type', ''), RuntimeError)(err.get('error', proc.stderr))
                except (IndexError, ValueError):
                    raise RuntimeError(proc.stderr.strip() or f'{op} failed') from None
            return json.loads(proc.stdout)
    except RuntimeError as exc:
        if not wrap_prep or isinstance(exc, EnginePreparationError):
            raise
        msg = str(exc)
        if 'disappeared while fingerprinting' in msg or 'changed while fingerprinting' in msg:
            raise EngineSourceChangedError(msg) from exc
        raise (EngineAdmissionRefusedError if op in _ADMISSION_OPS else EnginePreparationError)(msg) from exc


def _audit(event: str, **fields) -> None:
    from lib.log import audit_log
    audit_log(event, **fields)


def record_uncertified_override(reason: str, *, door: str, terminal: str = '') -> UncertifiedEngineOverride:
    import getpass
    res = _rcall('serverctl_ne_record_override', {'reason': str(reason or ''), 'pid': os.getpid(), 'ppid': os.getppid()}, wrap_prep=False)
    try:
        operator = getpass.getuser()
    except OSError:
        operator = 'unknown'
    override = UncertifiedEngineOverride(res['decision_id'], operator, res['reason'])
    _audit('storage_engine.uncertified_override', decision_id=override.decision_id, operator=operator,
           reason=override.reason, door=door, tty=terminal, pid=os.getpid(), ppid=os.getppid(), parent_command=res['parent_command'])
    return override


def _manifest_reader() -> Callable[[Path], dict]:
    manifests: dict[Path, dict] = {}
    contents: dict[str, str] = {}
    stopped: Exception | None = None

    def make_err(manifest: Path, failure: Exception) -> EnginePreparationError:
        p = ({'kind': 'timeout', 'timeout': float(failure.timeout)} if isinstance(failure, subprocess.TimeoutExpired)
             else {'kind': 'returncode', 'returncode': int(failure.returncode)} if isinstance(failure, subprocess.CalledProcessError)
             else {'kind': 'other', 'exc_type': type(failure).__name__})
        return EnginePreparationError(str(_rcall('serverctl_ne_manifest_error', {'manifest': str(manifest), **p}, wrap_prep=False)))

    def read(manifest: Path) -> dict:
        nonlocal stopped
        global _parsed_manifests
        key = Path(os.path.realpath(manifest))
        if key not in manifests:
            probe = _rcall('serverctl_ne_content_digest', {'path': str(manifest)}, wrap_prep=False)
            digest = probe['digest']
            if (text := _parsed_manifests.get(digest)) is not None:
                contents[digest] = text
                manifests[key] = json.loads(text)
                return manifests[key]
            if stopped is not None:
                failure, stopped = stopped, None
                raise make_err(manifest, failure) from failure
            failure = None
            try:
                out = subprocess.run([sys.executable, '-I', '-S', '-c', probe['query_program'], str(manifest)],
                                     capture_output=True, check=True, text=True,
                                     timeout=stage_seconds(MANIFEST_PARSE_TIMEOUT_SECONDS)).stdout
            except (subprocess.TimeoutExpired, subprocess.CalledProcessError) as exc:
                out, failure = exc.output, exc
            except (OSError, ValueError, subprocess.SubprocessError) as exc:
                raise make_err(manifest, exc) from exc
            try:
                out_s = out.decode() if isinstance(out, bytes) else (out or '')
                parsed = [(Path(k), dg, s) for k, dg, s in _rcall('serverctl_ne_parse_manifest_output', {'output': out_s}, wrap_prep=False)]
            except ValueError as exc:
                raise make_err(manifest, exc) from exc
            if not parsed:
                raise make_err(manifest, failure) from failure
            for path, p_digest, result in parsed:
                contents[p_digest], manifests[path] = json.dumps(result), result
            _parsed_manifests, manifests[key], stopped = dict(contents), parsed[0][2], failure
        return manifests[key]

    return read


def _read_manifest(manifest: Path) -> dict:
    return _manifest_reader()(manifest)


def _normalized(relative: PurePosixPath) -> PurePosixPath:
    return PurePosixPath(_rcall('serverctl_ne_normalized', {'relative': relative.as_posix()}))


def _layout_raw(root: Path, read_manifest: Callable[[Path], dict]) -> list[dict]:
    discovered: dict[Path, PurePosixPath] = {}

    def walk(crate: Path, rel: PurePosixPath) -> None:
        anchor = Path(os.path.realpath(crate))
        if anchor in discovered:
            return
        mp = anchor / 'Cargo.toml'
        manifest = read_manifest(mp)
        if not manifest.get('package'):
            raise EnginePreparationError(f'The storage engine source manifest {mp} names no package.')
        discovered[anchor] = rel
        for seg in manifest['dependencies']:
            dep = Path(os.path.realpath(mp.parent / seg))
            if not dep.is_relative_to(anchor.parent):
                raise EnginePreparationError('The storage engine path dependency escapes its packages directory.')
            if not (dep / 'Cargo.toml').is_file():
                raise EnginePreparationError(f'The storage engine path dependency has no manifest at {dep}.')
            walk(dep, _normalized(PurePosixPath(*rel.parts, *PurePosixPath(seg).parts)))

    walk(root / 'packages/tofu-db', PurePosixPath('.'))
    manifests = {str(loc / 'Cargo.toml'): read_manifest(loc / 'Cargo.toml') for loc in discovered}
    return _rcall('serverctl_ne_source_layout_plan', {'root': str(root), 'manifests': manifests})['layout']


def source_layout(root: Path) -> list[tuple[Path, PurePosixPath, list[Path], bool]]:
    return [(Path(i['location']), PurePosixPath(i['relative']), [Path(p) for p in i['paths']], bool(i['inherits']))
            for i in _layout_raw(root, _manifest_reader())]


def external_source_inputs(root: Path) -> list[tuple[str, Path]]:
    values = _read_manifest(root / 'packages/tofu-db/Cargo.toml')['external_inputs']
    return [(k, Path(p)) for k, p in _rcall('serverctl_ne_external_inputs', {'root': str(root), 'values': values})]


def _stream_fingerprint_py(domain: bytes, entries: list[tuple[str, Path]]) -> str:
    if len({k for k, _ in entries}) != len(entries):
        raise EnginePreparationError('The storage engine source identity has colliding paths.')
    digest = hashlib.sha256(domain)
    for key, path in sorted(entries):
        try:
            handle = path.open('rb')
        except FileNotFoundError as exc:
            raise EngineSourceChangedError(f'Storage source disappeared while fingerprinting {key}.') from exc
        with handle:
            before = os.fstat(handle.fileno())
            rem = before.st_size
            digest.update(key.encode() + b'\0' + rem.to_bytes(8, 'little'))
            while rem:
                chunk = handle.read(min(rem, 1024 * 1024))
                if not chunk:
                    raise EngineSourceChangedError(f'Storage source changed while fingerprinting {key}.')
                digest.update(chunk)
                rem -= len(chunk)
            extra, after = handle.read(1), os.fstat(handle.fileno())
            if extra or (before.st_size, before.st_mtime_ns, before.st_ctime_ns) != (after.st_size, after.st_mtime_ns, after.st_ctime_ns):
                raise EngineSourceChangedError(f'Storage source changed while fingerprinting {key}.')
    return digest.hexdigest()


def source_fingerprint(root: Path) -> str | None:
    if not (root / 'packages/tofu-db/Cargo.toml').is_file():
        return None
    rm = _manifest_reader()
    layout = _layout_raw(root, rm)
    ext = _rcall('serverctl_ne_external_inputs', {'root': str(root), 'values': rm(root / 'packages/tofu-db/Cargo.toml')['external_inputs']})
    res = _rcall('serverctl_ne_source_and_contract_entries', {
        'kind': 'source', 'root': str(root), 'layout': layout,
        'external': ext, 'hash_in_rust': Path.open is _REAL_PATH_OPEN})
    return str(res['digest']) if 'digest' in res else _stream_fingerprint_py(b'tofu-db-source-v2\0', [(k, Path(p)) for k, p in res['entries']])


def storage_contract_sha256(root: Path) -> str:
    root = Path(root)
    ext = _rcall('serverctl_ne_external_inputs', {'root': str(root), 'values': _read_manifest(root / 'packages/tofu-db/Cargo.toml')['external_inputs']})
    res = _rcall('serverctl_ne_source_and_contract_entries', {
        'kind': 'contract', 'root': str(root), 'external': ext, 'hash_in_rust': Path.open is _REAL_PATH_OPEN})
    return str(res['digest']) if 'digest' in res else _stream_fingerprint_py(STORAGE_CONTRACT_DIGEST_DOMAIN, [(k, Path(p)) for k, p in res['entries']])


@contextmanager
def observe_preparation(callback: Callable[[dict], None]) -> Iterator[None]:
    pending = ''

    def receive(chunk: str) -> None:
        nonlocal pending
        pending = (pending + chunk)[-PROGRESS_MAX_LINE_CHARACTERS:]
        lines = pending.split('\n')
        pending = lines.pop()
        for line in lines:
            if line.startswith(PROGRESS_PREFIX):
                try:
                    callback(json.loads(line[len(PROGRESS_PREFIX):]))
                except (ValueError, TypeError, OSError):
                    pass

    t1, t2 = _progress_observer.set(receive), _progress_phase.set(None)
    try:
        yield
    finally:
        _progress_observer.reset(t1)
        _progress_phase.reset(t2)


def _report_stage(phase: str, message: str) -> None:
    _progress_phase.set(phase)
    _report_progress(message)


def _report_progress(message: str, *, end: str = '\n') -> None:
    try:
        print(message, file=sys.stderr, end=end, flush=True)
        obs = _progress_observer.get()
        if obs is not None:
            obs(message + end)
        if (phase := _progress_phase.get()) and end == '\n':
            rem = max(0, _deadline.get() - time.monotonic())
            frame: dict[str, object] = {'phase': phase}
            if _progress_recovering.get():
                frame['recovering'] = True
            if rem != float('inf'):
                frame['remainingSeconds'] = round(rem)
            encoded = PROGRESS_PREFIX + json.dumps(frame)
            print(encoded, file=sys.stderr, flush=True)
            if obs is not None:
                obs(encoded + '\n')
    except (OSError, ValueError):
        pass


def _stop_command(child: subprocess.Popen, grace: float) -> None:
    if os.name == 'nt':
        try:
            subprocess.run(['taskkill', '/PID', str(child.pid), '/T', '/F'], capture_output=True, timeout=10, check=False)
        finally:
            if child.poll() is None:
                child.kill()
            child.wait(timeout=10)
        return
    try:
        os.killpg(child.pid, signal.SIGTERM)
    except ProcessLookupError:
        pass
    try:
        child.wait(timeout=grace)
    except subprocess.TimeoutExpired:
        pass
    finally:
        try:
            os.killpg(child.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        child.wait(timeout=10)


def _run(command: list[str], **options) -> str:
    return _run_streams(command, **options).stdout


def _run_streams(command: list[str], *, cwd: Path, environment: dict, timeout: float,
                 progress: str | None = None, termination_grace: float = 5,
                 failure_subject: str = 'Storage engine preparation') -> CommandOutput:
    started = time.monotonic()
    deadline = min(_deadline.get(), started + timeout)
    if started >= deadline:
        raise EnginePreparationError(f'{failure_subject} timed out (time budget exhausted).')
    with tempfile.TemporaryDirectory(prefix='tofu-engine-command-') as tmp:
        out_p, err_p = Path(tmp) / 'stdout.log', Path(tmp) / 'stderr.log'
        with out_p.open('wb') as ow, out_p.open('rb') as ordr, err_p.open('wb') as ew, err_p.open('rb') as erdr:
            child = subprocess.Popen(command, cwd=cwd, env=environment, stdin=subprocess.DEVNULL,
                                     stdout=ow, stderr=ew, start_new_session=os.name != 'nt')
            streams = ((ow, ordr), (ew, erdr))
            decs = [codecs.getincrementaldecoder('utf-8')(errors='replace') for _ in streams]
            partial = ['', '']
            sizes = lambda: [os.fstat(w.fileno()).st_size for w, _ in streams]

            def relay(*, final: bool = False) -> bool:
                fwd = False
                for i, ((_w, r), sz) in enumerate(zip(streams, sizes())):
                    txt = partial[i] + decs[i].decode(r.read(sz - r.tell()), final=final)
                    nl = txt.rfind('\n') + 1
                    cut = len(txt) if (final or len(txt) - nl > PROGRESS_MAX_LINE_CHARACTERS) else nl
                    partial[i] = txt[cut:]
                    if cut:
                        _report_progress(txt[:cut], end='')
                        fwd = True
                return fwd

            next_prog, failure = started + PROGRESS_INTERVAL_SECONDS, ''
            try:
                while True:
                    now = time.monotonic()
                    if sum(sizes()) > MAX_LOG_BYTES:
                        failure = f'{failure_subject} exceeded its log budget.'
                        break
                    if progress and relay():
                        next_prog = now + PROGRESS_INTERVAL_SECONDS
                    if child.poll() is not None:
                        break
                    if now >= deadline:
                        failure = f'{failure_subject} timed out after {now - started:.1f}s (time budget exhausted).'
                        break
                    if progress and now >= next_prog:
                        _report_progress(f'{progress}: still running ({now - started:.0f}s elapsed, {max(0, deadline - now):.0f}s remaining).')
                        next_prog = now + PROGRESS_INTERVAL_SECONDS
                    try:
                        child.wait(timeout=min(0.1, max(0.001, deadline - now)))
                    except subprocess.TimeoutExpired:
                        pass
            except BaseException:
                _stop_command(child, termination_grace)
                raise
            if failure or child.returncode:
                _stop_command(child, termination_grace)
            osz, esz = sizes()
            if progress and not failure and osz + esz <= MAX_LOG_BYTES:
                relay(final=True)
            res = _rcall('serverctl_ne_classify_run_result', {
                'stdout_path': str(out_p), 'stdout_size': osz, 'stderr_path': str(err_p), 'stderr_size': esz,
                'returncode': child.returncode, 'failure': failure, 'failure_subject': failure_subject, 'max_log_bytes': MAX_LOG_BYTES,
            }, wrap_prep=False)
            if res['kind'] == 'prep_error':
                raise EnginePreparationError(res['message'])
            if res['kind'] == 'cancelled':
                raise EnginePreparationCancelledError(res['message'])
            if res['kind'] == 'cmd_failed':
                raise EngineCommandFailedError(res['message'])
            return CommandOutput(res['stdout'], res['stderr'])


def build_identity(binary: Path) -> dict:
    try:
        out = _run_streams([str(binary), '--build-info'], cwd=binary.parent, environment=dict(os.environ), timeout=stage_seconds(10))
    except EnginePreparationError as exc:
        raise EngineAdmissionRefusedError(str(exc)) from exc
    return _rcall('serverctl_ne_validate_build_info', {'stdout': out.stdout, 'stderr': out.stderr})


def verify_current(binary: Path, root: Path) -> None:
    expected = source_fingerprint(root)
    if expected is not None and build_identity(binary)['source_sha256'] != expected:
        raise EngineAdmissionRefusedError('Storage engine does not match this application. Use Update or Restart to prepare the matching engine; the existing server has not been stopped.')


def _contract_binding(root: Path, binary: Path, source_sha256: str, binary_sha256: str, contract: str) -> tuple[str | None, str, str]:
    from serverctl_pkg import engine_certification
    res = _rcall('serverctl_ne_contract_binding', {'binary': str(binary), 'source_sha256': source_sha256, 'binary_sha256': binary_sha256, 'contract': contract})
    if res['matched_receipt']:
        return res['bound'], res['where'], res['commit']
    record, _ = engine_certification.passing_record(root, source_sha256, contract)
    return (contract, str(record.certification_file), res['commit'] or record.commit) if record is not None else (res['recorded'], '', res['commit'])


def verify_admissible(binary: Path, root: Path) -> None:
    expected = source_fingerprint(root)
    if expected is None or (identity := build_identity(binary)['source_sha256']) == expected:
        return
    root, binary = Path(root).resolve(), Path(binary).resolve()
    if binary.is_relative_to(root / MANAGED_ENGINE_ROOT):
        try:
            from serverctl_pkg.engine_certification import sha256_file
            contract = storage_contract_sha256(root)
            if _contract_binding(root, binary, identity, sha256_file(binary), contract)[0] == contract:
                return
        except (OSError, EnginePreparationError):
            pass
    raise EngineAdmissionRefusedError(
        f'Storage engine {identity[:12]} does not match this application ({expected[:12]}) and is not bound to its '
        'storage contract. Restart to deploy the certified engine for this source (scripts/engine_certify.py certifies it); the existing server has not been stopped.')


def retention_refusal(root: Path, plan: dict) -> str:
    bsha, root = str((plan or {}).get('binarySha256') or ''), Path(root).resolve()
    if not bsha or not (root / 'packages/tofu-db/Cargo.toml').is_file():
        return ''
    try:
        contract = storage_contract_sha256(root)
    except (OSError, EnginePreparationError) as exc:
        return f'the storage contract of this source could not be read: {exc}'
    from serverctl_pkg import engine_certification
    return str(_rcall('serverctl_ne_retention_refusal', {
        'root': str(root), 'binary_sha256': bsha, 'binary': str(plan.get('binary') or ''),
        'contract': contract, 'has_cert_record': engine_certification.record_for_binary(root, bsha, contract) is not None}))


def parse_engine_decision(text: str) -> dict | None:
    return _rcall('serverctl_ne_parse_engine_decision', {'text': str(text or '')})


def _report_decision(decision: dict, *, announce: bool = True) -> None:
    if announce:
        _report_progress(decision['message'])
    _report_progress(DECISION_PREFIX + json.dumps(decision, sort_keys=True, separators=(',', ':')))


def _uncertified_head_decision(root: Path, environment: dict, dest: Path, expected: str, contract: str, record_problem: str) -> dict:
    from serverctl_pkg.engine_certification import passing_record, sha256_file
    payload: dict[str, object] = {'root': str(root), 'dest': str(dest), 'expected': expected, 'contract': contract, 'record_problem': record_problem}
    if dest.is_file():
        try:
            identity = build_identity(dest)['source_sha256']
            _verify_pin(dest, environment)
            if _rcall('serverctl_ne_preflight_generation', {'root': str(root), 'dest': str(dest), 'environment': environment, 'project_environment': {}, 'check_managed': False})['requires_library_exists']:
                verify_library(dest)
            bsha = sha256_file(dest)
        except (OSError, EnginePreparationError) as exc:
            payload['probe_error'] = f'the deployed engine {dest} cannot be kept: {exc}'
        else:
            deployed, bound_by, commit = _contract_binding(root, dest, identity, bsha, contract)
            commits = None
            base = (commit or '').removesuffix('-dirty')
            if re.fullmatch('[0-9a-f]{7,64}', base):
                try:
                    paths = {loc.resolve().relative_to(root).as_posix() for loc, _, _, _ in source_layout(root)} | {k for k, _ in external_source_inputs(root)}
                    commits = _run(['git', '-C', str(root), 'log', '--format=%h', f'{base}..HEAD', '--', *sorted(paths)],
                                   cwd=root, environment=dict(os.environ), timeout=stage_seconds(30), failure_subject='Listing engine-input commits').split()
                except (OSError, ValueError, EnginePreparationError):
                    pass
            payload.update(deployed_source_sha256=identity, deployed_binary_sha256=bsha, deployed_contract=deployed,
                           bound_by=bound_by, commit=commit, commits=commits, deployed_certified=passing_record(root, identity, contract)[0] is not None)
    return _rcall('serverctl_ne_uncertified_head_decision', payload)


def certify_head_before_start(root: Path, environment: dict | None = None, *, certify_kept_engine: bool = False) -> None:
    from tofu_dotenv import read_dotenv_values
    from runtime_guards import load_deployment_configuration
    from serverctl_pkg import store_features
    from serverctl_pkg.engine_certification import passing_record, record_directories
    root = Path(root).resolve()
    environment = {**read_dotenv_values(root / '.env'), **(os.environ if environment is None else environment)}
    if load_deployment_configuration(environment).storage_backend != 'tofudb' or not (root / 'packages/tofu-db/Cargo.toml').is_file():
        return
    dest, expected = managed_engine_destination(root, environment), source_fingerprint(root)
    if expected is None or not dest.is_relative_to(root / MANAGED_ENGINE_ROOT):
        return
    try:
        if build_identity(dest)['source_sha256'] == expected:
            return
    except (OSError, EnginePreparationError):
        pass
    contract = storage_contract_sha256(root)
    record, problem = passing_record(root, expected, contract)
    if record is not None or (not certify_kept_engine and _uncertified_head_decision(root, environment, dest, expected, contract, problem)['decision'] == 'kept'):
        return
    refused = f"Cannot certify HEAD's storage engine {expected[:12]} automatically, so nothing was stopped: "
    paths = engine_input_paths(root)
    commit = _run(['git', '-C', str(root), 'rev-parse', '--verify', 'HEAD'], cwd=root, environment=dict(os.environ), timeout=stage_seconds(30), failure_subject='Reading HEAD').strip()
    if dirty := uncommitted_engine_inputs(root, paths):
        raise EnginePreparationError(refused + f'engine inputs differ from commit {commit[:12]} ({", ".join(dirty)}); commit or revert them, then start again.')
    with certification_gate_lock(root):
        record, problem = passing_record(root, expected, contract)
        if record is not None:
            _report_progress(f'Using {record.summary()}, recorded by the engine gate run this start waited for.')
            return
        authority = store_features.data_dir_for(root) / 'tofudb-authority'
        in_use = False
        if (authority / 'CONTROL').is_file() and (authority / 'payload-segments').is_dir():
            import fcntl
            try:
                fd = os.open(authority / 'LOCK', os.O_RDONLY)
                try:
                    fcntl.flock(fd, fcntl.LOCK_SH | fcntl.LOCK_NB)
                except BlockingIOError:
                    in_use = True
                finally:
                    os.close(fd)
            except FileNotFoundError:
                pass
        fixture = Path(_rcall('serverctl_ne_select_certification_fixture', {
            'authority': str(authority), 'in_use': in_use, 'record_dirs': [str(d) for d in record_directories(root)]})['fixture'])
        _report_progress(f"Certifying HEAD's storage engine {expected[:12]} (commit {commit[:12]}) with the engine gate against {fixture} before anything is stopped; this takes hours.")
        started = time.monotonic()
        with _certification_work_root(root, fixture) as work_root:
            returncode = _run_engine_gate(root, commit, fixture, work_root)
        record, problem = passing_record(root, expected, storage_contract_sha256(root))
    if record is None:
        raise EnginePreparationError(refused + f'the engine gate exited {returncode} and {problem} (evidence: {root / MANAGED_ENGINE_ROOT}/engine-certifications/runs/); fix the failed check and start again, or deploy uncertified once: serverctl.py restart --deploy-uncertified-engine "<reason>".')
    _report_progress(f'Certified {record.summary()} in {time.monotonic() - started:.0f}s.')


def background_certification_status(root: Path) -> dict | None:
    try:
        st = json.loads((Path(root) / BACKGROUND_CERTIFICATION_STATUS).read_text(encoding='utf-8'))
        return st if isinstance(st, dict) else None
    except (OSError, ValueError):
        return None


@contextmanager
def certification_gate_lock(root: Path, *, blocking: bool = True) -> Iterator[bool]:
    import fcntl
    path = Path(root) / CERTIFICATION_GATE_LOCK
    if _held_gate_lock.get() == path:
        yield True
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open('a+') as h:
        try:
            fcntl.flock(h, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            if not blocking:
                yield False
                return
            st = background_certification_status(root) or {}
            _report_progress(f"Waiting for the engine gate run already certifying commit {str(st.get('commit') or 'unknown')[:12]} (started {st.get('startedAt') or 'at an unknown time'}, pid {st.get('pid') or 'unknown'}; {root / BACKGROUND_CERTIFICATION_STATUS}) instead of starting a second one.")
            fcntl.flock(h, fcntl.LOCK_EX)
        tok = _held_gate_lock.set(path)
        try:
            yield True
        finally:
            _held_gate_lock.reset(tok)
            fcntl.flock(h, fcntl.LOCK_UN)


@contextmanager
def _certification_work_root(root: Path, fixture: Path) -> Iterator[Path]:
    managed, temporary = root / MANAGED_ENGINE_ROOT / 'engine-certify-work', None
    try:
        fdev = fixture.stat().st_dev
        live = bool(_rcall('serverctl_ne_inside_live_checkout', {'path': str(managed)}))
        if not live:
            managed.mkdir(parents=True, exist_ok=True)
        if not live and managed.stat().st_dev == fdev:
            work_root = managed
        else:
            parent = _rcall('serverctl_ne_non_live_work_parent', {'fixture': str(fixture), 'fixture_dev': int(fdev)})
            if not parent:
                raise OSError(f'no non-live directory found on fixture filesystem for {fixture}')
            temporary = work_root = Path(tempfile.mkdtemp(prefix='engine-certify-work-', dir=Path(parent)))
    except OSError as exc:
        raise EnginePreparationError(f"Cannot certify HEAD's storage engine automatically, so nothing was stopped: cannot create a work root on the filesystem of fixture {fixture}: {exc}; run scripts/engine_certify.py --fixture {fixture} --work-root <directory on its filesystem>, then start again.") from exc
    try:
        yield work_root
    finally:
        if temporary is not None:
            try:
                temporary.rmdir()
            except OSError:
                pass


def engine_input_paths(root: Path) -> list[str]:
    rm = _manifest_reader()
    ext = _rcall('serverctl_ne_external_inputs', {'root': str(root), 'values': rm(root / 'packages/tofu-db/Cargo.toml')['external_inputs']})
    return list(_rcall('serverctl_ne_source_and_contract_entries', {'kind': 'input_paths', 'root': str(root), 'layout': _layout_raw(root, rm), 'external': ext}))


def uncommitted_engine_inputs(root: Path, paths: list[str]) -> list[str]:
    out: list[str] = []
    for args in (['diff', '--name-only', 'HEAD'], ['ls-files', '--others', '--exclude-standard']):
        out += _run(['git', '-C', str(root), *args, '--', *paths], cwd=root, environment=dict(os.environ),
                    timeout=stage_seconds(30), failure_subject='Listing uncommitted engine inputs').splitlines()
    return out


def _run_engine_gate(root: Path, commit: str, fixture: Path, work_root: Path) -> int:
    return subprocess.run(
        [sys.executable, str(root / 'scripts/engine_certify.py'), '--fixture', str(fixture), '--commit', commit,
         '--work-root', str(work_root), '--note', 'automatic certification before start'],
        cwd=root, stdin=subprocess.DEVNULL, stdout=sys.stderr, check=False).returncode


def verify_library(binary: Path) -> None:
    try:
        info = build_identity(binary)
    except (OSError, KeyError, ValueError, TypeError) as exc:
        raise EngineAdmissionRefusedError('The embedded storage engine pair is incomplete or mismatched. Use Update to prepare it.') from exc
    _rcall('serverctl_ne_verify_library', {'binary': str(binary), 'info': info, 'is_linux': sys.platform == 'linux'})


def _cached_library_matches_source(binary: Path, expected: str) -> bool:
    try:
        _verify_library_source(binary, expected)
        return True
    except (OSError, EnginePreparationError):
        return False


def _verify_library_source(binary: Path, expected: str) -> None:
    library = binary.parent / 'libtofu_db.so'
    if not library.is_file():
        raise EnginePreparationError('The candidate embedded library is missing; publication was cancelled.')
    prog = ('import ctypes,sys; l=ctypes.CDLL(sys.argv[1]); i=l.tofudb_embed_source_sha256; i.argtypes=[ctypes.c_void_p,ctypes.c_size_t]; '
            'i.restype=ctypes.c_ssize_t; o=ctypes.create_string_buffer(65); s=i(o,65); a=l.tofudb_embed_allocator_kind; a.restype=ctypes.c_uint32; '
            'print(o.value.decode("ascii")+":"+str(a()) if s == 64 else "invalid")')
    try:
        reported = _run([sys.executable, '-c', prog, str(library)], cwd=library.parent, environment=dict(os.environ), timeout=stage_seconds(10))
    except (OSError, EnginePreparationError) as exc:
        raise EnginePreparationError(f'The candidate embedded library could not be attested; publication was cancelled. {exc}') from exc
    _rcall('serverctl_ne_verify_library_source_parse', {'reported': reported, 'expected': expected, 'is_linux': sys.platform == 'linux'})


def _verify_pin(binary: Path, environment: dict) -> None:
    _rcall('serverctl_ne_verify_pin', {'binary': str(binary), 'expected_sha256': str(environment.get('TOFUDB_EXPECTED_SHA256', '') or '')})


def reconcile_project_pin(root: Path, project: dict, environment: dict) -> bool:
    res = _rcall('serverctl_ne_reconcile_project_pin', {
        'root': str(root), 'project': {str(k): str(v) for k, v in project.items() if v is not None},
        'environment': {str(k): str(v) for k, v in environment.items() if v is not None}}, wrap_prep=False)
    if res['changed']:
        environment['TOFUDB_EXPECTED_SHA256'] = res['current']
        return True
    return False


@contextmanager
def _preparation_budget(seconds: float) -> Iterator[None]:
    tok = _deadline.set(min(_deadline.get(), time.monotonic() + seconds))
    try:
        yield
    finally:
        _deadline.reset(tok)


@contextmanager
def _prepare_lock(path: Path):
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open('a+b') as h:
        if os.fstat(h.fileno()).st_size == 0:
            h.write(b'0')
        h.flush()
        deadline, started = min(_deadline.get(), time.monotonic() + LOCK_WAIT_TIMEOUT_SECONDS), time.monotonic()
        next_prog = started
        with _preparation_budget(LOCK_WAIT_TIMEOUT_SECONDS):
            while True:
                try:
                    if os.name == 'nt':
                        import msvcrt
                        h.seek(0)
                        msvcrt.locking(h.fileno(), msvcrt.LK_NBLCK, 1)
                    else:
                        import fcntl
                        fcntl.flock(h, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except OSError as exc:
                    if exc.errno not in {errno.EACCES, errno.EAGAIN, errno.EDEADLK}:
                        raise
                    if time.monotonic() >= deadline:
                        raise EnginePreparationError('Another storage engine update is still running. Retry after it finishes.')
                    if time.monotonic() >= next_prog:
                        _report_stage('waiting', f'Waiting for another storage engine preparation ({time.monotonic() - started:.0f}s elapsed).')
                        next_prog = time.monotonic() + PROGRESS_INTERVAL_SECONDS
                    time.sleep(0.2)
        try:
            yield
        finally:
            if os.name == 'nt':
                h.seek(0)
                msvcrt.locking(h.fileno(), msvcrt.LK_UNLCK, 1)
            else:
                fcntl.flock(h, fcntl.LOCK_UN)


def _download(url: str, target: Path, maximum: int) -> None:
    if not url.startswith('https://'):
        raise EnginePreparationError('Engine downloads require HTTPS.')
    deadline = min(_deadline.get(), time.monotonic() + 90)
    with urllib.request.urlopen(url, timeout=20) as resp, target.open('xb') as out:
        if not resp.geturl().startswith('https://'):
            raise EnginePreparationError('Engine download redirected away from HTTPS.')
        total = 0
        while data := resp.read(65536):
            total += len(data)
            if total > maximum or time.monotonic() > deadline:
                raise EnginePreparationError('Engine download exceeded its size or time budget.')
            out.write(data)


def _prebuilt(root: Path, staging: Path, environment: dict) -> Path | None:
    plan = _rcall('serverctl_ne_prebuilt_plan', {'root': str(root), 'environment': {str(k): str(v) for k, v in environment.items()},
                                                 'machine': platform.machine(), 'system': platform.system()})
    if not plan:
        return None
    archive, checksum = staging / plan['name'], staging / (plan['name'] + '.sha256')
    _report_stage('downloading', f'Checking for a matching prebuilt storage engine ({plan["version"]}, {plan["triple"]}).')
    _download(plan['archive_url'], archive, 512 * 1024 * 1024)
    _download(plan['checksum_url'], checksum, 4096)
    from scripts.install_tofudb_prebuilt import stage_verified_archive
    return stage_verified_archive(archive, checksum, staging / 'prebuilt')


def _sync_build_snapshot(root: Path, crate: Path, snapshot: Path) -> None:
    rm = _manifest_reader()
    ext = _rcall('serverctl_ne_external_inputs', {'root': str(root), 'values': rm(root / 'packages/tofu-db/Cargo.toml')['external_inputs']})
    _rcall('serverctl_ne_sync_build_snapshot', {'snapshot': str(snapshot), 'layout': _layout_raw(root, rm), 'external': ext})


def _c_compiler_accepts_date_time(compiler: str) -> bool:
    try:
        return _rcall('serverctl_ne_resolve_c_compiler', {
            'candidates': [compiler], 'probe_in_rust': True,
            'probe_env': dict(_compiler_probe_environment.get() or os.environ)}, wrap_prep=False).get('compiler') == compiler
    except RuntimeError:
        return False


_REAL_CC_PROBE = _c_compiler_accepts_date_time


def _build_cache_root(root: Path, environment: dict) -> Path:
    from .local_placement import PURPOSE_NATIVE_BUILD, choose_local_root, ensure_private_directory
    root = root.resolve()
    try:
        pl = choose_local_root(root, PURPOSE_NATIVE_BUILD, environ=environment)
        if pl.selected:
            sel = Path(pl.root) / hashlib.sha256(os.fsencode(root)).hexdigest()
            ensure_private_directory(sel)
            _rcall('serverctl_ne_record_and_retire_build_cache', {'placement_root': str(pl.root), 'selected': str(sel), 'root': str(root)})
            return sel
    except OSError as exc:
        _report_progress(f'Local compiler cache unavailable: {exc}; using the checkout cache.')
    return root / 'packages/tofu-db/target'


def resolve_cargo_source(environment: Mapping[str, str], *, root: Path | None = None) -> CargoResolution:
    declared: Mapping[str, str] = {}
    if root is not None:
        from tofu_dotenv import read_dotenv_values
        declared = read_dotenv_values(Path(root) / '.env')
    search_path = environment.get('PATH', os.defpath)
    user_home = Path(environment.get('HOME') or environment.get('USERPROFILE') or Path.home())
    which_homes: dict[str, str | None] = {}
    found_cargo = None
    for values in (environment, declared):
        val = values.get('CARGO_HOME')
        if val and Path(val).expanduser().is_dir():
            bin_dir = str(Path(val).expanduser() / 'bin')
            if bin_dir not in which_homes:
                found_cargo = which_homes[bin_dir] = shutil.which('cargo', path=bin_dir)
                if found_cargo:
                    break
    which_path = None if found_cargo else shutil.which('cargo', path=search_path)
    which_home = None if (found_cargo or which_path) else shutil.which('cargo', path=str(user_home / '.cargo/bin'))
    res = _rcall('serverctl_ne_resolve_cargo', {
        'environment': {str(k): str(v) for k, v in environment.items()},
        'declared': {str(k): str(v) for k, v in declared.items()},
        'defpath': os.defpath, 'pathsep': os.pathsep, 'home': str(user_home),
        'which_cargo_homes': which_homes, 'which_path': which_path, 'which_home': which_home}, wrap_prep=False)
    for note in res['ignored']:
        if note not in _REPORTED_IGNORED_TOOLCHAIN_ROOTS:
            _REPORTED_IGNORED_TOOLCHAIN_ROOTS.add(note)
            print(f'Rust toolchain: ignoring {note}; using {res["cargo"] or "no cargo"} ({res["source"]}).', file=sys.stderr, flush=True)
    return CargoResolution(res['cargo'], dict(res['environment']), res['source'], tuple(res['ignored']))


def resolve_cargo(environment: Mapping[str, str], *, root: Path | None = None) -> tuple[str | None, dict[str, str]]:
    r = resolve_cargo_source(environment, root=root)
    return r.cargo, r.environment


def cargo_target_directory(root: Path, name: str, environment: Mapping[str, str] | None = None) -> Path:
    root = Path(root).resolve()
    env = dict(os.environ if environment is None else environment)
    cache = _build_cache_root(root, env)
    placed = cache != root / 'packages/tofu-db/target'
    target = cache / name if placed else root / 'packages/tofu-db' / name
    if not placed and not target.exists():
        import fcntl
        try:
            wt = subprocess.run(['git', '-C', str(root), 'worktree', 'list', '--porcelain'],
                                capture_output=True, text=True, timeout=60, check=False, env={**os.environ, 'GIT_OPTIONAL_LOCKS': '0'}).stdout
        except (OSError, subprocess.SubprocessError):
            wt = ''
        for src_s in _rcall('serverctl_ne_sibling_cargo_targets', {'root': str(root), 'name': name, 'worktree_output': wt}, wrap_prep=False):
            source = Path(src_s)
            try:
                lock = open(source / '.build.lock', 'a+b')
            except OSError:
                continue
            with lock:
                try:
                    fcntl.flock(lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                except OSError:
                    continue
                if _rcall('serverctl_ne_seed_reflink', {'source': str(source), 'target': str(target), 'name': name}, wrap_prep=False):
                    _report_progress(f'Cargo target {target} seeded from {source} (copy-on-write).')
                break
    _rcall('serverctl_ne_write_cachedir_tag', {'target': str(target)}, wrap_prep=False)
    return target


def _build(root: Path, staging: Path, environment: dict, *, build_root: Path | None = None) -> Path:
    declared_ld = None
    if build_root is None:
        from tofu_dotenv import read_dotenv_values
        declared_ld = read_dotenv_values(root / '.env').get('LD_LIBRARY_PATH')
    res = resolve_cargo_source(environment, root=root if build_root is None else None)
    ctx = _rcall('serverctl_ne_prepare_build_context', {
        'build_environment': dict(environment), 'has_build_root': build_root is not None,
        'declared_ld_library_path': declared_ld, 'cargo': res.cargo, 'source': res.source,
        'ignored': list(res.ignored), 'toolchain_environment': res.environment, 'is_linux': sys.platform == 'linux'})
    for msg in ctx['messages']:
        _report_progress(msg)
    build_env = dict(ctx['build_environment'])
    if ctx['need_cc_probe']:
        tok = _compiler_probe_environment.set(build_env)
        try:
            crate_cfg = next((p for n in ('config.toml', 'config') if (p := root / 'packages/tofu-db/.cargo' / n).is_file()), None)
            decl_cc = _read_manifest(crate_cfg).get('env', {}).get('CC') or None if crate_cfg else None
            cands = ([decl_cc] if decl_cc else []) + [f for n in ('cc', 'gcc', 'clang') if (f := shutil.which(n, path=build_env['PATH']))]
            if _c_compiler_accepts_date_time is _REAL_CC_PROBE:
                build_env['CC'] = str(_rcall('serverctl_ne_resolve_c_compiler', {'candidates': cands, 'probe_in_rust': True, 'probe_env': build_env})['compiler'])
            else:
                unique = _rcall('serverctl_ne_resolve_c_compiler', {'candidates': cands, 'probe_in_rust': False})['candidates']
                found = next((c for c in unique if _c_compiler_accepts_date_time(c)), None)
                if found is None:
                    _rcall('serverctl_ne_resolve_c_compiler', {'candidates': unique, 'failed_external': True})
                build_env['CC'] = found
        finally:
            _compiler_probe_environment.reset(tok)
    target_root = build_root if build_root is not None else _build_cache_root(root, environment)
    snapshot_root = target_root / 'update-source-root'
    if snapshot_root.is_symlink() or (snapshot_root / 'packages').is_symlink():
        raise EnginePreparationError('The storage build snapshot must not use a symlink.')
    snapshot = snapshot_root / 'packages/tofu-db'
    _sync_build_snapshot(root, root / 'packages/tofu-db', snapshot)
    plan = _rcall('serverctl_ne_build_env_plan', {
        'build_environment': build_env, 'cargo': res.cargo, 'target_root': str(target_root),
        'platform': platform.platform(), 'libc_ver': list(platform.libc_ver()),
        'pathsep': os.pathsep, 'is_linux': sys.platform == 'linux', 'is_nt': os.name == 'nt'})
    build_env = dict(plan['build_environment'])
    _report_progress(plan['progress_identity'])
    if environment.get('CARGO_LOG') not in (None, '', 'off'):
        from runtime_guards import probe_system_resources
        try:
            obs = probe_system_resources(environment)
            _report_progress(f'Compiler host observation: {obs.effective_cpu_count} CPUs, {obs.effective_memory_available_mb} MiB available; release profile is independent of host capacity.')
        except (OSError, ValueError, RuntimeError) as exc:
            _report_progress(f'Compiler host observation unavailable: {exc}; continuing the build.')
    _report_stage('compiling', f'Compiling matching storage engine (build workers: {build_env.get("CARGO_BUILD_JOBS", "Cargo default")}; cache: {plan["target_dir"]}); this may take several minutes. The running service has not been stopped.')
    remaining = min(PREPARATION_TOTAL_TIMEOUT_SECONDS, _deadline.get() - time.monotonic())
    _run(plan['command'], cwd=snapshot, environment=build_env, timeout=max(0.0, remaining - BUILD_FINALIZATION_RESERVE_SECONDS), progress='Compiling storage engine')
    return Path(plan['binary_path'])


def prepare_isolated(root: Path, output: Path, *, candidate: Path | None = None, environment: dict | None = None) -> Path:
    root = root.resolve()
    expected = source_fingerprint(root)
    if expected is None:
        raise EnginePreparationError('Isolated preparation requires source certification.')
    prep = _rcall('serverctl_ne_prepare_isolated_dir', {'root': str(root), 'output': str(output)})
    root, output = Path(prep['root']), Path(prep['output'])
    environment = {k: v for k, v in (os.environ if environment is None else environment).items() if k not in {'TOFUDB_BIN', 'TOFUDB_EXPECTED_SHA256'}}
    with _preparation_budget(PREPARATION_TOTAL_TIMEOUT_SECONDS), tempfile.TemporaryDirectory(prefix='build-', dir=output) as tmp:
        staging = Path(tmp)
        selected = candidate.expanduser().resolve() if candidate is not None else _build(root, staging, environment, build_root=staging)
        verify_current(selected, root)
        if environment.get('TOFUDB_TRANSPORT') == 'embedded' and not (selected.parent / 'libtofu_db.so').is_file():
            raise EnginePreparationError('The selected embedded transport requires a matching engine library.')
        _validate_candidate(selected, root, environment)
        if source_fingerprint(root) != expected:
            raise EnginePreparationError('Engine source changed during preparation.')
        from scripts import deploy_tofudb_engine
        dest = output / ('tofu-db.exe' if os.name == 'nt' else 'tofu-db')
        deploy_tofudb_engine.deploy(argparse.Namespace(binary=str(selected), dest=str(dest), evidence=None,
                                                       note='isolated source-identity and disposable semantic certification',
                                                       env_file=None, no_env_sync=True, no_smoke=False, dry_run=False))
        verify_current(dest, root)
        return dest


def managed_engine_destination(root: Path, environment: dict) -> Path:
    return Path(_rcall('serverctl_ne_managed_destination', {
        'root': str(root), 'environment': {str(k): str(v) for k, v in environment.items() if v is not None}, 'is_nt': os.name == 'nt'}, wrap_prep=False))


def prepare(root: Path, environment: dict | None = None, *, uncertified_override: UncertifiedEngineOverride | None = None) -> bool:
    t1, t2, t3 = _deadline.set(min(_deadline.get(), time.monotonic() + PREPARATION_TOTAL_TIMEOUT_SECONDS)), _progress_phase.set(None), _progress_recovering.set(False)
    try:
        return _prepare(root, environment, uncertified_override)
    finally:
        _deadline.reset(t1)
        _progress_phase.reset(t2)
        _progress_recovering.reset(t3)


def _prepare(root: Path, environment: dict | None, uncertified_override: UncertifiedEngineOverride | None = None) -> bool:
    from tofu_dotenv import read_dotenv_values
    from runtime_guards import load_deployment_configuration
    root = root.resolve()
    project_env = read_dotenv_values(root / '.env')
    environment = {**project_env, **(os.environ if environment is None else environment)}
    if load_deployment_configuration(environment).storage_backend != 'tofudb':
        return False
    reconcile_project_pin(root, project_env, environment)
    if not (root / 'packages/tofu-db/Cargo.toml').is_file():
        return False
    name, dest = ('tofu-db.exe' if os.name == 'nt' else 'tofu-db'), managed_engine_destination(root, environment)
    _report_stage('checking', 'Checking storage engine source identity and artifact pins.')
    with _prepare_lock(root / 'packages/tofu-db/target/.engine-update.lock'):
        for attempt in range(1, SOURCE_PREPARATION_MAX_ATTEMPTS + 1):
            _remaining_preparation_seconds(PREPARATION_TOTAL_TIMEOUT_SECONDS)
            _require_storage_configuration(root, project_env)
            try:
                expected = source_fingerprint(root)
                if expected is None:
                    raise EngineSourceChangedError('Storage source disappeared during preparation.')
                return _prepare_generation(root, environment, project_env, dest, name, expected, uncertified_override)
            except EngineSourceChangedError as exc:
                _require_storage_configuration(root, project_env)
                if attempt == SOURCE_PREPARATION_MAX_ATTEMPTS:
                    raise EnginePreparationError('Application files kept changing while restart was being prepared. Automatic preparation retries were exhausted; restart was not started and the current server is still running. Finish the application update or source edits, then choose Restart again. No manual build or cache cleanup is needed.') from exc
                _progress_recovering.set(True)
                _report_stage('retrying', f'Application files changed during preparation. Automatically refreshing the engine (attempt {attempt + 1}/{SOURCE_PREPARATION_MAX_ATTEMPTS}); the current server is still running. No action is needed.')
                time.sleep(_remaining_preparation_seconds(SOURCE_PREPARATION_SETTLE_SECONDS))
    return False


def _remaining_preparation_seconds(limit: float) -> float:
    rem = _deadline.get() - time.monotonic()
    if rem <= 0:
        raise EnginePreparationError('Storage engine preparation timed out. Restart was not started and the current server is still running. Finish any application update or source edits, then choose Restart again; verified build caches are retained.')
    return min(limit, rem)


def stage_seconds(standalone_seconds: float) -> float:
    return standalone_seconds if _deadline.get() == float('inf') else _remaining_preparation_seconds(PREPARATION_TOTAL_TIMEOUT_SECONDS)


def _require_storage_configuration(root: Path, project_environment: dict) -> None:
    from tofu_dotenv import read_dotenv_values
    _rcall('serverctl_ne_check_storage_config', {
        'original': {str(k): str(v) for k, v in project_environment.items() if v is not None},
        'current': {str(k): str(v) for k, v in read_dotenv_values(root / '.env').items() if v is not None}})


def _require_source_generation(root: Path, expected: str) -> None:
    if source_fingerprint(root) != expected:
        raise EngineSourceChangedError('Application source changed during engine preparation.')


def _verify_generation(binary: Path, root: Path, expected: str) -> None:
    if build_identity(binary)['source_sha256'] != expected:
        _require_source_generation(root, expected)
        raise EnginePreparationError('Storage engine does not match the prepared application source. The current server is still running; candidate publication was cancelled.')


def engine_certification_disabled(environment: dict) -> bool:
    return bool(_rcall('serverctl_ne_certification_disabled', {'environment': {str(k): str(v) for k, v in environment.items() if v is not None}}, wrap_prep=False))


def owner_engine_override(expected: str) -> UncertifiedEngineOverride:
    ov = UncertifiedEngineOverride(**_rcall('serverctl_ne_owner_override', {'expected': expected}, wrap_prep=False))
    _audit('storage_engine.owner_rebuild', decision_id=ov.decision_id, source_sha256=expected, reason=ov.reason)
    return ov


def _finish_pub(root: Path, project_env: dict, dest: Path, expected: str, dep: dict) -> None:
    try:
        _verify_generation(dest, root, expected)
        _require_source_generation(root, expected)
    except EngineSourceChangedError as exc:
        raise EnginePreparationError('Application files changed during final engine publication. Restart was not started and the current server is still running. The engine was published, but activation was cancelled. Finish the application update or source edits, then choose Restart again.') from exc
    pub = dict(project_env)
    if 'TOFUDB_EXPECTED_SHA256' in pub and dep['env_file']:
        pub['TOFUDB_EXPECTED_SHA256'] = dep['binary_sha256']
    _require_storage_configuration(root, pub)
    _remaining_preparation_seconds(PREPARATION_TOTAL_TIMEOUT_SECONDS)


def _deploy_engine(binary: Path, dest: Path, root: Path, *, evidence: str | None, note: str, contract: str) -> dict:
    from scripts import deploy_tofudb_engine
    return deploy_tofudb_engine.deploy(argparse.Namespace(
        binary=str(binary), dest=str(dest), evidence=evidence, note=note,
        env_file=str(root / '.env'), no_env_sync=False, no_smoke=False, dry_run=False), storage_contract_sha256=contract)


def _prepare_generation(root: Path, environment: dict, project_env: dict, dest: Path, name: str, expected: str,
                        uncertified_override: UncertifiedEngineOverride | None = None) -> bool:
    from serverctl_pkg import store_features
    from serverctl_pkg.engine_certification import passing_record
    pre = _rcall('serverctl_ne_preflight_generation', {'root': str(root), 'dest': str(dest), 'environment': environment, 'project_environment': project_env, 'check_managed': False})
    try:
        _verify_generation(dest, root, expected)
        _verify_pin(dest, environment)
        if pre['requires_library_exists']:
            verify_library(dest)
    except EngineSourceChangedError:
        raise
    except (EnginePreparationError, OSError):
        pass
    else:
        _require_source_generation(root, expected)
        store_features.require_readable(dest, store_features.data_dir_for(root), door='restart preparation')
        _require_storage_configuration(root, project_env)
        _remaining_preparation_seconds(PREPARATION_TOTAL_TIMEOUT_SECONDS)
        _report_stage('cached', 'Storage engine already matches; no download or build needed.')
        try:
            rec, prob = passing_record(root, expected, storage_contract_sha256(root))
        except EnginePreparationError as exc:
            rec, prob = None, f'its storage contract could not be read: {exc}'
        _report_decision(_rcall('serverctl_ne_decision_payload', {'kind': 'current', 'expected': expected, 'certified': rec is not None,
                                                                  'summary': rec.summary() if rec is not None else '', 'problem': prob}, wrap_prep=False))
        return False
    req_lib = _rcall('serverctl_ne_preflight_generation', {'root': str(root), 'dest': str(dest), 'environment': environment, 'project_environment': project_env, 'check_managed': True})['requires_library_file']
    contract = storage_contract_sha256(root)
    record, record_problem = passing_record(root, expected, contract)
    if record is not None:
        if record.library_sha256 is None and req_lib:
            raise EnginePreparationError(f'The selected embedded transport requires an engine library, but the {record.summary()} has none. Certify an embedded engine pair; the current server is still running.')
        _require_source_generation(root, expected)
        _require_storage_configuration(root, project_env)
        _remaining_preparation_seconds(PREPARATION_TOTAL_TIMEOUT_SECONDS)
        _report_stage('publishing', f'Deploying the {record.summary()}.')
        dep = _deploy_engine(record.binary, dest, root, evidence=str(record.certification_file), note=record.summary(), contract=contract)
        _finish_pub(root, project_env, dest, expected, dep)
        _report_decision(_rcall('serverctl_ne_decision_payload', {'kind': 'deployed-certified', 'expected': expected, 'contract': contract,
                                                                  'binary_sha256': dep['binary_sha256'], 'record_dir': str(record.directory), 'summary': record.summary()}, wrap_prep=False))
        _report_stage('prepared', 'Certified storage engine deployed; restart can now activate it.')
        return True
    override = owner_engine_override(expected) if engine_certification_disabled(environment) else uncertified_override
    if override is None:
        decision = _uncertified_head_decision(root, environment, dest, expected, contract, record_problem)
        _require_source_generation(root, expected)
        _require_storage_configuration(root, project_env)
        if decision['decision'] != 'kept':
            _report_decision(decision, announce=False)
            raise UncertifiedEngineRefusedError(decision['message'], decision)
        _report_decision(decision)
        _report_stage('cached', 'Keeping the deployed storage engine; nothing was downloaded or built.')
        return False
    _report_progress(f"Operator override {override.decision_id} by {override.operator}: preparing HEAD's uncertified storage engine {expected[:12]} ({override.reason}).")
    with tempfile.TemporaryDirectory(prefix='.engine-update-', dir=dest.parent if dest.parent.exists() else root / 'packages/tofu-db/target') as tmp:
        staging, candidate = Path(tmp), None
        for cand_s in _rcall('serverctl_ne_find_cached_candidates', {'root': str(root), 'name': name, 'dest': str(dest),
                                                                    'cache_roots': [str(_build_cache_root(root, environment)), str(root / 'packages/tofu-db/target')]}, wrap_prep=False):
            cached = Path(cand_s)
            try:
                if build_identity(cached)['source_sha256'] != expected:
                    continue
                if req_lib:
                    _verify_library_source(cached, expected)
                candidate = cached
                _report_stage('cached', 'Reusing a matching locally compiled storage engine.')
                break
            except EngineSourceChangedError:
                raise
            except (OSError, ValueError, EnginePreparationError):
                continue
        if candidate is None:
            try:
                candidate = _prebuilt(root, staging, environment)
                if candidate is not None:
                    _verify_generation(candidate, root, expected)
                    if req_lib and not (candidate.parent / 'libtofu_db.so').is_file():
                        candidate = None
            except EngineSourceChangedError:
                raise
            except (OSError, ValueError, EnginePreparationError) as exc:
                _report_progress(f'Matching engine download unavailable: {exc}. Trying local build.')
                candidate = None
        _require_source_generation(root, expected)
        candidate = _build(root, staging, environment) if candidate is None else candidate
        _require_storage_configuration(root, project_env)
        _require_source_generation(root, expected)
        _verify_generation(candidate, root, expected)
        if req_lib and not (candidate.parent / 'libtofu_db.so').is_file():
            raise EnginePreparationError('The selected embedded transport requires a matching engine library; candidate publication was cancelled.')
        _report_stage('validating', 'Validating storage engine against a disposable database.')
        try:
            _validate_candidate(candidate, root, environment)
        except EngineCommandFailedError:
            _require_storage_configuration(root, project_env)
            _require_source_generation(root, expected)
            raise
        _require_source_generation(root, expected)
        if storage_contract_sha256(root) != contract:
            raise EngineSourceChangedError('Storage contracts changed during engine preparation.')
        _require_storage_configuration(root, project_env)
        _remaining_preparation_seconds(PREPARATION_TOTAL_TIMEOUT_SECONDS)
        _report_stage('publishing', 'Publishing the uncertified storage engine and artifact pins.')
        dep = _deploy_engine(candidate, dest, root, evidence=None, note=override.certification_note(), contract=contract)
        _finish_pub(root, project_env, dest, expected, dep)
        try:
            _audit('storage_engine.uncertified_deployed', decision_id=override.decision_id, operator=override.operator, reason=override.reason,
                   source_sha256=expected, binary_sha256=dep['binary_sha256'], previous_binary_sha256=dep.get('previous_binary_sha256'),
                   storage_contract_sha256=contract, dest=str(dest))
        except (ImportError, OSError, ValueError) as exc:
            _report_progress(f'WARNING: the uncertified deployment was not written to audit.log ({exc}); {dest.parent / "build.json"} records it.')
        _report_decision(_rcall('serverctl_ne_decision_payload', {'kind': 'deployed-uncertified', 'expected': expected, 'contract': contract,
                                                                  'binary_sha256': dep['binary_sha256'], 'decision_id': override.decision_id, 'operator': override.operator}, wrap_prep=False))
        _report_stage('prepared', 'Uncertified storage engine deployed by operator override; restart can now activate it.')
        return True


def _validate_candidate(candidate: Path, root: Path, environment: dict) -> None:
    if (candidate.parent / 'libtofu_db.so').is_file():
        _verify_library_source(candidate, build_identity(candidate)['source_sha256'])
    _run([sys.executable, str(root / 'scripts/check_tofudb_engine_drift.py'), '--binary', str(candidate), '--json'],
         cwd=root, environment=environment, timeout=PREPARATION_TOTAL_TIMEOUT_SECONDS, progress='Validating storage engine')


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--project', type=Path, required=True)
    parser.add_argument('--prepare-only', type=Path, metavar='NEW_DIRECTORY')
    parser.add_argument('--candidate', type=Path)
    dec = parser.add_mutually_exclusive_group()
    dec.add_argument('--deploy-uncertified-engine', metavar='REASON')
    dec.add_argument('--uncertified-engine-override', metavar='JSON', help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.candidate and not args.prepare_only:
        parser.error('--candidate requires --prepare-only')
    if args.prepare_only and (args.deploy_uncertified_engine is not None or args.uncertified_engine_override):
        parser.error('isolated preparation never deploys, so it takes no uncertified engine override')
    if os.name != 'nt':
        signal.signal(signal.SIGTERM, lambda *_: (_ for _ in ()).throw(EnginePreparationCancelledError('Storage engine preparation was cancelled.')))
    try:
        if args.prepare_only:
            print(prepare_isolated(args.project, args.prepare_only, candidate=args.candidate))
        else:
            ov = (UncertifiedEngineOverride.from_payload(args.uncertified_engine_override) if args.uncertified_engine_override
                  else record_uncertified_override(args.deploy_uncertified_engine, door='serverctl_pkg.native_engine') if args.deploy_uncertified_engine is not None else None)
            prepare(args.project, uncertified_override=ov)
        return 0
    except KeyboardInterrupt:
        _report_progress('Storage engine preparation cancelled; the running service has not been stopped.')
        return 130
    except (OSError, ValueError, EnginePreparationError, EnginePreparationCancelledError) as exc:
        print(str(exc), file=sys.stderr)
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
