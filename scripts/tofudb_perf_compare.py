"""Tofu-DB vs SQLite/PostgreSQL performance comparison harness.

Drives identical operation mixes against three authorities through their
production client contracts and reports per-workload latency distributions
and throughput:

* ``tofudb``   — a real ``tofu-db serve`` process over storage.v2
  using the production ``StorageV2Client`` by default. ``--native-client wire``
  explicitly measures a persistent-session harness instead;
* ``sqlite``   — the legacy Python storage authority, SQLite backend
  (``lib.storage`` supervisor + client, as production personal mode uses);
* ``rawsqlite`` — bare in-process SQLite (WAL, ``synchronous=FULL``), the
  same logical operation shapes executed as direct SQL with no supervisor,
  socket, or serialization layer: the engine-floor baseline that bounds
  how much of each production stack's latency is its client and process
  boundary rather than its storage engine;
* ``postgres`` — the same legacy authority on its PostgreSQL backend,
  enabled only when a disposable database DSN is supplied through
  ``--postgres-dsn`` (never use a live authority).

The workloads model the agent harness's common storage traffic: sidebar
conversation paging, opening a conversation, transcript writes
(``turn.append_settled``), generic record put/get, conversation creation,
full-text ``conversation.search``, an 80/10/10 read/write mix, an
``open_windowed_long_history`` phase (windowed snapshot over a conversation
carrying real turn history) and a ``sidebar_with_history`` phase (sidebar
paging over history-bearing conversations) that expose history-scaled read
paths the header-only corpora cannot see, a
``concurrent_read`` phase (one writer plus four concurrent readers), a
``swarm_write`` phase (W per-conversation writers plus R readers, the real
multi-agent concurrency shape), a ``turn_append_large`` phase (tool-result
class 256 KiB turn payloads) matching production traffic, and a
``maintenance_reopen`` phase (graceful stop + reopen cycles). After all
phases the report records each engine's post-run local file footprint and
process write volume. Native authority and search projection roots are counted
separately; logical lengths are not physical allocation or steady-state size.
``--charter-witnesses`` then adds the joined charter witnesses
(``scripts/tofudb_workloads/witnesses.py``) on fresh authorities beside the
measured ones: matched history sweeps, actual-volume lock refusal and SIGKILL
recovery, idle-versus-pressure cohorts and writer-versus-reader scaling.

Rust/SQLite create disposable authorities. PostgreSQL is a persistent server,
so the caller must provision a disposable database: every run-scoped identity
(conversation, command, turn) carries a per-run unique prefix, so a rerun
against a dirty database cannot conflict, but accumulated catalogs skew scan
workloads — pass ``--postgres-reset`` to drop/recreate/re-migrate the named
database (must be named ``tofu_perf*``/``tofu_bench*``, never a live
authority). Engines see equivalent payloads through their respective
client stacks, not equivalent raw database primitives.  Results are written as JSON (``--output``) and printed as a
table with tofu-db speedup ratios.  Search samples include every page round trip needed to return the requested hit
limit (or exhaust the projection), including empty partial pages. This is a
measurement tool, not a timing gate: CI must never assert wall-clock thresholds from it.

Each native daemon launch writes its stderr to one private temporary directory
per engine. ``stop()`` deletes it after a clean run and keeps it, naming it on
stderr, after a launch failure, an unclean daemon exit or a reported workload
error.

Usage::

    python3 scripts/tofudb_perf_compare.py [--scale small|medium]
        [--engines tofudb,sqlite,postgres] [--postgres-dsn DSN]
        [--postgres-reset] [--output report.json]
"""

from __future__ import annotations

import argparse
from contextlib import contextmanager

import hashlib
import json
import os

import select
import signal
import stat
import sqlite3
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import uuid

from unittest.mock import patch
_REPO_ROOT = Path(__file__).resolve().parent.parent
_PROJECT_ROOT = _REPO_ROOT
sys.path.insert(0, str(_PROJECT_ROOT))


def _call_rust(op: str, payload: dict, *, sanitize: bool = False):
    if str(_REPO_ROOT) not in sys.path:
        sys.path.insert(0, str(_REPO_ROOT))
    from tofu_db import _ops_rust_bridge
    try:
        return _ops_rust_bridge.call(
            f'scripts.tofudb_perf_compare.{op}', payload, sanitize=sanitize)
    except _ops_rust_bridge.RustRpcError as exc:
        if exc.error_type == 'BenchError':
            raise BenchError(exc.message) from exc
        raise


from runtime_guards import pid_is_alive  # noqa: E402
from tofu_db.wire import (  # noqa: E402
    StorageV2Error,
    StorageV2Session,
)

_TEST_SECRET = b'tofudb-perf-compare-secret-000001'  # 34 ASCII bytes
_OWNER_ID = 11
_TENANT_ID = 7
_TS_BASE = 1_800_000_000_000
_SEARCH_TS = 1_700_000_000_000
_MINIMUM_TAIL_SAMPLES = json.loads((_PROJECT_ROOT /
    'contracts/storage_harness_certification_v1.json').read_text())['minimum_tail_samples']
_CHARTER_WITNESS_SPECS = {
    definition['witness']['name']: definition['witness']
    for definition in json.loads((_PROJECT_ROOT / 'contracts/storage_performance_charter_v1.json')
                                 .read_text())['dimensions']
    if 'witness' in definition}


def _cid() -> str:
    return f'perf-{uuid.uuid4().hex[:24]}'


def _sha256(path: Path) -> str:
    with path.open('rb') as stream:
        return hashlib.file_digest(stream, 'sha256').hexdigest()


# ── Engine drivers ───────────────────────────────────────────────────────
class BenchError(Exception):
    pass


class UnsupportedBenchmarkOperation(BenchError):
    """An adapter explicitly lacks an operation; execution failures are distinct."""


def _v2_execute(session: 'StorageV2Session', operation: str, payload: dict,
                command: bool, engine=None):
    """One wire operation with production-faithful bounded retry.

    Classified retryable rejections (rotation backpressure, busy lanes) are
    retried with the SAME command id: a rejected command carries no mutation,
    and a committed one answers from its receipt, so retrying is idempotent
    in both cases. Retries are never hidden: they are counted per engine and
    printed in the report.
    """
    retry = bool(getattr(engine, '_retry_backpressure', False))
    command_id = _cid() if command else None
    for _attempt in range(6000 if retry else 1):
        try:
            response = session.request(operation, payload,
                command_id=command_id,
                deadline_unix_ms=int(time.time() * 1000) + 30_000)
        except StorageV2Error as exc:
            raise BenchError(f'{operation}: {exc.code} {exc.message}') from exc
        if response.status == 0:
            return response.value()
        if not response.retryable:
            break
        if engine is not None:
            engine.client_retries += 1
        time.sleep(0.01)
    raise BenchError(f'{operation}: {response.error_code} {response.error_message}')


class _V2ThreadSession:
    """Per-thread v2 connection with the engine's execute/close surface."""

    def __init__(self, session: 'StorageV2Session', engine):
        self._session = session
        self._engine = engine

    def execute(self, operation: str, payload: dict, command: bool):
        return _v2_execute(self._session, operation, payload, command,
                           self._engine)

    def close(self) -> None:
        self._session.close()


def _application_execute(client, operation: str, payload: dict, command: bool,
                         engine=None):
    """Legacy-client variant of the same bounded-retry discipline."""
    from lib.storage.errors import StorageError
    retry = bool(getattr(engine, '_retry_backpressure', False))
    command_id = _cid() if command else None
    for _attempt in range(6000 if retry else 1):
        try:
            if command:
                return client.command(operation, payload, command_id,
                                      deadline=30.0)
            return client.query(operation, payload, deadline=30.0)
        except StorageError as exc:
            if not exc.retryable:
                raise BenchError(f'{operation}: {exc.code} {exc}') from exc
            last_code, last_message = exc.code, str(exc)
            if engine is not None:
                engine.client_retries += 1
            time.sleep(0.01)
    raise BenchError(f'{operation}: {last_code} {last_message}')


class _LegacyThreadSession:
    """Per-thread view of a legacy engine.

    ``StorageClient`` opens one socket per RPC and is thread-safe by
    construction, so concurrent threads share the production client and still
    reach the sidecar over parallel connections.
    """

    def __init__(self, engine: 'LegacyEngine'):
        self._engine = engine

    def execute(self, operation: str, payload: dict, command: bool):
        return self._engine.execute(operation, payload, command)

    def close(self) -> None:
        pass


def _read_readiness(fd: int, timeout: float = 120.0) -> str:
    deadline = time.monotonic() + timeout
    data = bytearray()
    while len(data) < 4096:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
            raise BenchError('tofu-db readiness timed out')
        chunk = os.read(fd, 4096 - len(data))
        if not chunk:
            raise BenchError('tofu-db exited before complete readiness')
        data.extend(chunk)
        if b'\n' in data:
            return bytes(data).split(b'\n', 1)[0].decode('utf-8').strip()
    raise BenchError('tofu-db readiness exceeds 4096 bytes')


def _large_turn_content(index: int, size: int, pattern: str) -> str:
    """Deterministic fresh input, constructed outside measured RPC latency."""
    return _call_rust('large_turn_content', {'index': index, 'size': size, 'pattern': pattern})


@contextmanager
def _observe_resources(engine, enabled: bool):
    """Sample process RSS at 20 ms; this is observed RSS, not heap attribution."""
    result = {}
    if not enabled:
        yield result
        return
    import psutil
    stopped = threading.Event()
    parent = psutil.Process()
    result.update(engine_peak_rss_observed_bytes=0, client_peak_rss_observed_bytes=0,
                  resource_sample_count=0, resource_sample_interval_ms=20)

    def sample():
        while not stopped.is_set():
            process = getattr(engine, '_process', None)
            runtime = getattr(engine, '_runtime', None)
            pid = process.pid if process is not None else runtime.status().get('pid') if runtime else None
            try:
                if pid:
                    result['engine_peak_rss_observed_bytes'] = max(
                        result['engine_peak_rss_observed_bytes'], psutil.Process(pid).memory_info().rss)
                result['client_peak_rss_observed_bytes'] = max(
                    result['client_peak_rss_observed_bytes'], parent.memory_info().rss)
                result['resource_sample_count'] += 1
            except psutil.Error:
                pass  # A restart interval has no live authority to sample.
            stopped.wait(0.02)

    worker = threading.Thread(target=sample, name='benchmark-rss', daemon=True)
    worker.start()
    try:
        yield result
    finally:
        stopped.set()
        worker.join(timeout=2)
        if worker.is_alive():
            raise BenchError('resource observer did not stop within its budget')


def _pid_write_bytes(pid: int | None) -> int | None:
    """Linux /proc write_bytes for a live pid; None when unavailable."""
    if pid is None:
        return None
    try:
        with open(f'/proc/{pid}/io', encoding='ascii') as stream:
            return _call_rust('parse_proc_io_write_bytes', {'text': stream.read()})
    except OSError:
        return None


_FOOTPRINT_MAX_ENTRIES = 100_000
_FOOTPRINT_MAX_SECONDS = 5.0
_FOOTPRINT_MAX_DEPTH = 64


def _directory_footprints(roots: dict[str, Path | None], *,
                          max_entries: int = _FOOTPRINT_MAX_ENTRIES,
                          max_seconds: float = _FOOTPRINT_MAX_SECONDS,
                          max_depth: int = _FOOTPRINT_MAX_DEPTH) -> dict:
    """Read only declared disposable roots; never infer reachability from names.

    Logical/allocated totals count regular-file inodes once across all roots,
    in declaration order. Nested declared roots belong to the more specific
    component. Equal roots cannot establish separate ownership and fail closed.
    Legacy apparent bytes retain path multiplicity (including file symlinks),
    exactly as the former os.walk/lstat sum, but are explicitly incomplete on
    errors or budget exhaustion. Directory metadata and symlink targets are not
    part of the new totals. This is a bounded observation, not an atomic snapshot
    or a hard I/O deadline: a single filesystem call may outlast the time budget.
    """
    if max_entries < 1 or max_seconds <= 0 or max_depth < 1:
        raise ValueError('footprint collection budgets must be positive')
    started = time.monotonic()
    paths = {name: Path(os.path.abspath(path)) if path is not None else None
             for name, path in roots.items()}
    components = {}
    legacy = {}
    seen_files: set[tuple[int, int]] = set()
    seen_directories: set[tuple[int, int]] = set()
    entries_visited = 0
    exhausted = None

    for name, path in paths.items():
        component = {
            'path': str(path) if path is not None else None,
            'status': 'not_configured', 'complete': False,
            'logical_bytes': None, 'allocated_bytes': None, 'file_count': None,
            'observed': {'logical_bytes': 0, 'allocated_bytes': 0, 'file_count': 0},
            'allocated_bytes_supported': None,
            'symlink_count': 0, 'special_file_count': 0, 'duplicate_file_count': 0,
            'excluded_nested_roots': [], 'error_count': 0, 'error_examples': [],
        }
        components[name] = component
        legacy[name] = {'bytes': 0, 'complete': False}
        if path is None:
            continue

        def problem(reason, error=None):
            component['complete'] = False
            component['error_count'] += 1
            if len(component['error_examples']) < 8:
                component['error_examples'].append({
                    'reason': reason, 'errno': getattr(error, 'errno', None)})

        prior = list(paths)[:list(paths).index(name)]
        if any(paths[other] == path for other in prior):
            component['status'] = 'overlapping_root'
            problem('same_root_has_multiple_owners')
            continue
        nested = {other_path for other_path in paths.values()
                  if other_path is not None and other_path != path
                  and path in other_path.parents}
        component['excluded_nested_roots'] = sorted(str(item) for item in nested)
        try:
            # Refuse a symlink root or ancestor, not just symlinks found inside
            # it. No resolve() that could redirect a walk outside declared scope.
            if any(stat.S_ISLNK(os.lstat(parent).st_mode)
                   for parent in reversed((path, *path.parents))):
                component['status'] = 'symlink'
                continue
            root_stat = os.lstat(path)
        except FileNotFoundError:
            component['status'] = 'absent'
            continue
        except OSError as exc:
            component['status'] = 'inaccessible'
            problem('root_stat_failed', exc)
            continue
        if not stat.S_ISDIR(root_stat.st_mode):
            component['status'] = 'not_directory'
            continue
        component.update(status='complete', complete=True,
                         allocated_bytes_supported=hasattr(root_stat, 'st_blocks'))

        def visit(directory: Path, depth: int):
            nonlocal entries_visited, exhausted
            if exhausted is not None:
                problem(exhausted)
                return
            if time.monotonic() - started >= max_seconds:
                exhausted = 'time_limit'
                problem(exhausted)
                return
            if depth > max_depth:
                problem('depth_limit')
                return
            try:
                current = os.lstat(directory)
                if not stat.S_ISDIR(current.st_mode):
                    problem('directory_changed_during_collection')
                    return
                identity = (current.st_dev, current.st_ino)
                if identity in seen_directories:
                    problem('directory_alias')
                    return
                seen_directories.add(identity)
                with os.scandir(directory) as children:
                    for child in children:
                        if entries_visited >= max_entries:
                            exhausted = 'entry_limit'
                        elif time.monotonic() - started >= max_seconds:
                            exhausted = 'time_limit'
                        if exhausted is not None:
                            problem(exhausted)
                            return
                        entries_visited += 1
                        child_path = directory / child.name
                        try:
                            info = child.stat(follow_symlinks=False)
                            if child_path in nested:
                                continue
                            if stat.S_ISDIR(info.st_mode):
                                visit(child_path, depth + 1)
                                continue
                            if stat.S_ISLNK(info.st_mode):
                                component['symlink_count'] += 1
                                # os.walk formerly excluded directory symlinks
                                # from its files list. Only this legacy scalar
                                # consults target type; targets are never walked.
                                if not child.is_dir(follow_symlinks=True):
                                    legacy[name]['bytes'] += info.st_size
                                continue
                            legacy[name]['bytes'] += info.st_size
                            if not stat.S_ISREG(info.st_mode):
                                component['special_file_count'] += 1
                                continue
                            identity = (info.st_dev, info.st_ino)
                            if not info.st_ino:
                                problem('file_identity_unavailable')
                            elif identity in seen_files:
                                component['duplicate_file_count'] += 1
                                continue
                            seen_files.add(identity)
                            observed = component['observed']
                            observed['logical_bytes'] += info.st_size
                            observed['file_count'] += 1
                            blocks = getattr(info, 'st_blocks', None)
                            if type(blocks) is int and blocks >= 0:
                                observed['allocated_bytes'] += blocks * 512
                            else:
                                component['allocated_bytes_supported'] = False
                        except OSError as exc:
                            problem('entry_stat_failed', exc)
            except OSError as exc:
                problem('directory_read_failed', exc)

        visit(path, 0)
        if not component['allocated_bytes_supported']:
            component['observed']['allocated_bytes'] = None
        legacy[name]['complete'] = component['complete']
        if component['complete']:
            component.update(component['observed'])
        else:
            component['status'] = 'partial'

    # Reconstruct the old root scope even when a separately declared projection
    # is nested inside it. New component totals remain exclusive and additive.
    own_legacy = {name: dict(value) for name, value in legacy.items()}
    for name, path in paths.items():
        if path is not None:
            for other, other_path in paths.items():
                if other_path is not None and path in other_path.parents:
                    legacy[name]['bytes'] += own_legacy[other]['bytes']
                    legacy[name]['complete'] &= own_legacy[other]['complete']
    complete = all(item['complete'] for item in components.values())
    observed = {field: sum(item['observed'][field] for item in components.values())
                for field in ('logical_bytes', 'file_count')}
    allocated = [item['observed']['allocated_bytes'] for item in components.values()]
    observed['allocated_bytes'] = (sum(allocated)
        if all(item is not None for item in allocated)
        and all(item['allocated_bytes_supported'] is True for item in components.values())
        else None)
    return {
        'components': components,
        'total': {'complete': complete, 'observed': observed,
                  **{key: value if complete else None for key, value in observed.items()}},
        'collection': {
            'max_entries': max_entries, 'max_seconds': max_seconds,
            'max_depth': max_depth, 'entries_visited': entries_visited,
            'elapsed_seconds': round(time.monotonic() - started, 6),
            'budget_exhausted': exhausted,
            'time_budget_scope': 'cooperative between filesystem calls, not an I/O timeout',
            'symlink_policy': 'exclude links and never walk targets',
            'deduplication': 'regular files by (st_dev, st_ino); first declared component owns shared inodes',
        },
        'legacy': legacy,
    }


def _directory_bytes(path: Path) -> int:
    """Legacy apparent path bytes observed under one bounded disposable root."""
    return _directory_footprints({'directory': path})['legacy']['directory']['bytes']


class TofuDbEngine:
    """One fresh-authority ``tofu-db serve`` process."""

    name = 'tofudb'

    def __init__(self, binary: Path, durability: str = 'strict',
                 wal_flush_ms: int = 10, client_mode: str = 'application',
                 expected_sha256: str = '',
                 authority_dir_parent: Path | None = None):
        if durability not in ('strict', 'normal'):
            raise BenchError('tofudb durability must be strict or normal')
        if not 1 <= wal_flush_ms <= 1000:
            raise BenchError('tofudb wal flush interval must be 1..1000 ms')
        self._binary = binary
        self._binary_source = binary.resolve()
        self._expected_sha256 = expected_sha256
        if client_mode not in ('application', 'wire', 'embedded'):
            raise BenchError('native client must be application, wire or embedded')
        self._client_mode = client_mode
        self._client = None
        self._durability = durability
        self._wal_flush_ms = wal_flush_ms
        # Parent for the disposable authority/projection dirs; pointing it at
        # a network/FUSE mount reproduces the degraded-filesystem case.
        self._authority_dir_parent = authority_dir_parent
        self._retry_backpressure = os.environ.get(
            'TOFUDB_PERF_RETRY_BACKPRESSURE', '') == '1'
        self.client_retries = 0
        self._dirs: list[Path] = []
        self._process: subprocess.Popen | None = None
        self._session: StorageV2Session | None = None
        self._embedded = None
        self._port: int | None = None
        self._data_dir: Path | None = None
        self._projection_dir: Path | None = None
        self._write_bytes_baseline: int | None = None
        self._write_bytes_accumulated: int = 0
        self._write_bytes_observed = False
        self._write_bytes_incomplete = False
        self._cache_environment_requested: dict[str, str] | None = None
        self._log_dir: Path | None = None
        self._log_launches = 0
        self._retain_logs = False

    def _write_bytes_pid(self) -> int | None:
        return os.getpid() if self._client_mode == 'embedded' else getattr(self._process, 'pid', None)

    def _begin_write_bytes_window(self) -> None:
        self._write_bytes_baseline = _pid_write_bytes(self._write_bytes_pid())
        if self._write_bytes_baseline is None:
            self._write_bytes_incomplete = True

    def _accumulate_write_bytes(self) -> None:
        baseline = self._write_bytes_baseline
        if baseline is None:
            return  # No live window, including an already folded stop.
        current = _pid_write_bytes(self._write_bytes_pid())
        self._write_bytes_baseline = None
        if current is None or current < baseline:
            self._write_bytes_incomplete = True
            return
        self._write_bytes_accumulated += current - baseline
        self._write_bytes_observed = True

    def start(self) -> None:
        self._log = None
        self.log_path: str | None = None
        try:
            self._start_isolated()
        except BaseException:
            self._retain_logs = True
            self.stop()
            raise

    def _pin_binary(self) -> None:
        """Keep init, serve and reopen on one verified executable snapshot."""
        with self._binary_source.open('rb') as stream:
            digest = hashlib.file_digest(stream, 'sha256').hexdigest()
        if self._expected_sha256 and digest != self._expected_sha256:
            raise BenchError('native binary SHA256 does not match the requested build')
        directory = Path(tempfile.mkdtemp(prefix='tofudb-perf-binary-'))
        self._dirs.append(directory)
        pinned = directory / 'tofu-db'
        shutil.copy2(self._binary_source, pinned)
        with pinned.open('rb') as stream:
            if hashlib.file_digest(stream, 'sha256').hexdigest() != digest:
                raise BenchError('native binary changed while being pinned')
        pinned.chmod(0o500)
        self._binary = pinned
        if self._client_mode == 'embedded':
            # The shared library IS the engine in embedded mode; pin the
            # same build snapshot next to the pinned executable.
            library = self._binary_source.parent / 'libtofu_db.so'
            if not library.is_file():
                raise BenchError(
                    'embedded client requires libtofu_db.so next to the binary; '
                    'build with cargo (cdylib target)')
            shutil.copy2(library, directory / 'libtofu_db.so')

    def _start_isolated(self) -> None:
        self._pin_binary()
        from serverctl_pkg.native_engine import build_identity, source_fingerprint
        self._build_identity = build_identity(self._binary)
        self._checkout_source_sha256 = source_fingerprint(_PROJECT_ROOT)
        parent = self._authority_dir_parent
        authority_parent = Path(tempfile.mkdtemp(
            prefix='tofudb-perf-authority-', dir=parent))
        self._dirs.append(authority_parent)
        # Native backups are siblings of --data-dir in both daemon and
        # embedded modes. Own that parent so runs cannot share or leak backups.
        data_dir = authority_parent / 'authority'
        data_dir.mkdir()
        projection_parent = Path(tempfile.mkdtemp(
            prefix='tofudb-perf-proj-', dir=parent))
        self._dirs.append(projection_parent)
        subprocess.run(
            [str(self._binary), 'init', '--data-dir', str(data_dir)],
            check=True, capture_output=True, text=True, timeout=120,
        )
        self._data_dir = data_dir
        self._projection_dir = projection_parent / 'projection'
        self._launch_serve()

    def _launch_serve(self) -> None:
        self._cache_environment_requested = {
            name: os.environ[name]
            for name in ('TOFU_DB_BLOCK_CACHE_MIB', 'TOFU_DB_PAGE_CACHE_MIB')
            if name in os.environ
        }
        if self._client_mode == 'embedded':
            self._launch_embedded()
            return
        env = dict(os.environ)
        env['TOFU_STORAGE_TOKEN'] = _TEST_SECRET.decode('ascii')
        serve_args = [
            str(self._binary), 'serve',
            '--data-dir', str(self._data_dir),
            '--owner-id', str(_OWNER_ID),
            '--tenant-id', str(_TENANT_ID),
            '--search-projection-dir', str(self._projection_dir),
        ]
        # Always pass the tier explicitly: an absent flag lets the daemon's
        # launch probe auto-tier (network volumes select 'normal'), which
        # then mismatches the harness expectation below. An explicit
        # `--durability` always wins over the probe (main.rs).
        serve_args += ['--durability', self._durability]
        if self._durability != 'strict':
            serve_args += ['--wal-flush-interval-ms', str(self._wal_flush_ms)]
        self._process = subprocess.Popen(
            serve_args,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self._serve_log(),
            env=env,
            text=True,
        )
        readiness_line = _read_readiness(self._process.stdout.fileno())
        if not readiness_line:
            raise BenchError('tofu-db serve exited before readiness')
        readiness = json.loads(readiness_line)
        port = int(readiness['port'])
        from tofu_db.generated_contract import STORAGE_SCHEMA_VERSION
        advertised_schema = readiness.get('schemaId', STORAGE_SCHEMA_VERSION)
        if advertised_schema != STORAGE_SCHEMA_VERSION:
            raise BenchError(
                f"daemon schemaId {advertised_schema!r} does not match SDK "
                f"schema {STORAGE_SCHEMA_VERSION}; pin a matching generated contract")
        if readiness.get('walDurability', 'strict') != self._durability:
            raise BenchError(
                f"daemon reports walDurability "
                f"{readiness.get('walDurability')!r}, expected {self._durability!r}")
        self._port = port
        self._begin_write_bytes_window()
        if self._client_mode == 'application':
            from lib.storage.v2_client import StorageV2Client
            self._client = StorageV2Client('127.0.0.1', port, _TEST_SECRET,
                owner_id=_OWNER_ID, tenant_id=_TENANT_ID, timeout=30.0)
            # Production supervisors forward the daemon's readiness budget
            # (lib/storage/supervisor.py); the pool sizes itself from the
            # advertised connection cap exactly like the deployed client.
            self._client.set_readiness_budget(readiness.get('resourceBudget'))
            return
        self._session = StorageV2Session(
            '127.0.0.1', port, _TEST_SECRET,
            owner_id=_OWNER_ID, tenant_id=_TENANT_ID, timeout=30.0,
        )

    def _launch_embedded(self) -> None:
        """In-process authority: libtofu_db runtime, no daemon process.

        The embedded runtime mirrors serve's lifecycle (drivers, strict WAL
        barrier, search projection, graceful shutdown tail) inside the
        harness process; write volume is the harness's /proc/self/io delta
        (an upper bound, like the rawsqlite engine's).
        """
        if self._durability != 'strict':
            raise BenchError('embedded client serves strict durability only')
        from tofu_db.embedded import EmbeddedRuntime
        library = self._binary.parent / 'libtofu_db.so'
        self._begin_write_bytes_window()
        self._embedded = EmbeddedRuntime(
            library, self._data_dir,
            owner_id=_OWNER_ID, tenant_id=_TENANT_ID,
            projection_dir=self._projection_dir,
            secret=_TEST_SECRET,
        )
        self._embedded_build_identity = self._embedded.build_identity()

    def _embedded_execute(self, operation: str, payload: dict, command: bool):
        """Application-adapter-equivalent retry discipline over the embedded
        transport (same classified-retryable, same command-id replay)."""
        from lib.storage.v2_semantics import request_payload
        retry = self._retry_backpressure
        command_id = _cid() if command else None
        body = request_payload(operation, payload, owner_id=_OWNER_ID)
        for _attempt in range(6000 if retry else 1):
            response = self._embedded.execute_json(
                operation, body,
                command_id=command_id if command else None,
                deadline_unix_ms=int(time.time() * 1000) + 30_000,
            )
            if response.get('status') == 0:
                return response.get('payload')
            if not response.get('retryable'):
                raise BenchError(
                    f"{operation}: {response.get('error_code')} "
                    f"{response.get('error_message')}")
            self.client_retries += 1
            time.sleep(0.01)
        raise BenchError(
            f"{operation}: {response.get('error_code')} "
            f"{response.get('error_message')}")

    def _close_connections(self) -> None:
        """Retire application pools as well as direct wire sessions."""
        if self._client is not None:
            self._client.close()
            self._client = None
        if self._session is not None:
            self._session.close()
            self._session = None

    def restart_cycle(self) -> tuple[float, float]:
        """Graceful stop then reopen of the SAME authority, both timed.

        The data directory survives: shutdown pays the clean catch-up and
        reopen pays bounded recovery of whatever the workload left behind —
        the maintenance pair the charter gates. Directories are only removed
        by the final ``stop``.
        """
        if self._client_mode == 'embedded':
            if self._embedded is None:
                raise BenchError('tofu-db benchmark engine is not started')
            began = time.perf_counter_ns()
            try:
                self._embedded.close()
            except BaseException:
                self._write_bytes_incomplete = True
                raise
            finally:
                self._accumulate_write_bytes()
            shutdown_ms = (time.perf_counter_ns() - began) / 1e6
            began = time.perf_counter_ns()
            self._launch_embedded()
            reopen_ms = (time.perf_counter_ns() - began) / 1e6
            return shutdown_ms, reopen_ms
        if self._process is None or self._data_dir is None:
            raise BenchError('tofu-db benchmark engine is not started')
        began = time.perf_counter_ns()
        self._close_connections()
        if self._log is not None:
            self._log.close()
        self._accumulate_write_bytes()
        if self._process.stdin:
            self._process.stdin.close()
        try:
            if self._process.wait(timeout=120) != 0:
                self._retain_logs = True
        except subprocess.TimeoutExpired as exc:
            self._retain_logs = True
            self._process.kill()
            self._process.wait(timeout=10)
            raise BenchError('tofu-db graceful shutdown exceeded 120 s') from exc
        shutdown_ms = (time.perf_counter_ns() - began) / 1e6
        self._process = None
        began = time.perf_counter_ns()
        self._launch_serve()
        reopen_ms = (time.perf_counter_ns() - began) / 1e6
        return shutdown_ms, reopen_ms

    def crash_cycle(self) -> float:
        """SIGKILL the daemon then reopen the SAME authority, timed end to end.

        No stdin EOF or clean shutdown. Callers verify acknowledged writes
        after recovery. Process death leaves the OS page cache intact and is
        not a power-loss test. Embedded mode abandons the runtime instead.
        """
        if self._client_mode == 'embedded':
            if self._embedded is None:
                raise BenchError('tofu-db benchmark engine is not started')
            began = time.perf_counter_ns()
            try:
                self._embedded.abandon()
            except BaseException:
                self._write_bytes_incomplete = True
                raise
            finally:
                self._accumulate_write_bytes()
            self._embedded = None
            self._launch_embedded()
            return (time.perf_counter_ns() - began) / 1e6
        if self._process is None or self._data_dir is None:
            raise BenchError('tofu-db benchmark engine is not started')
        self._close_connections()
        if self._log is not None:
            self._log.close()
            self._log = None
        began = time.perf_counter_ns()
        killed = self._process
        self.last_crash_receipt = None
        exit_code = _kill_benchmark_child(killed, self._accumulate_write_bytes)
        self.last_crash_receipt = _crash_receipt(killed, exit_code, self._data_dir)
        self._process = None
        self._launch_serve()
        _record_benchmark_reopen(self.last_crash_receipt, killed, self._process, self._data_dir)
        return (time.perf_counter_ns() - began) / 1e6

    def sigkill_authority(self) -> int:
        """SIGKILL the serving daemon now; open sessions observe the loss themselves."""
        if self._client_mode == 'embedded' or self._process is None:
            raise BenchError('only a running tofu-db serve process can be SIGKILLed')
        self._process.kill()
        return self._process.pid

    def reopen_after_sigkill(self) -> float:
        """Reap the killed daemon, then serve the SAME authority again, timed."""
        if self._process is None:
            raise BenchError('tofu-db benchmark engine is not started')
        began = time.perf_counter_ns()
        self._close_connections()
        if self._log is not None:
            self._log.close()
            self._log = None
        self._accumulate_write_bytes()
        try:
            self._process.wait(timeout=30)
        except subprocess.TimeoutExpired as exc:
            raise BenchError('tofu-db SIGKILL did not reap within 30 s') from exc
        self._process = None
        self._launch_serve()
        return (time.perf_counter_ns() - began) / 1e6

    def authority_path(self) -> Path:
        """The disposable authority directory this adapter owns (read-only)."""
        if self._data_dir is None:
            raise BenchError('tofu-db benchmark engine is not started')
        return self._data_dir

    def second_authority_attempt(self) -> dict:
        """Start a second ``serve`` on this live data directory; its lease must refuse it.

        The contender owns a fresh projection directory, so only the authority
        lease can stop it. An admitted contender is shut down by stdin EOF.
        """
        if self._data_dir is None:
            raise BenchError('tofu-db benchmark engine is not started')
        parent = Path(tempfile.mkdtemp(prefix='tofudb-perf-contender-',
                                       dir=self._authority_dir_parent))
        self._dirs.append(parent)
        contender = subprocess.Popen(
            [str(self._binary), 'serve', '--data-dir', str(self._data_dir),
             '--owner-id', str(_OWNER_ID), '--tenant-id', str(_TENANT_ID),
             '--search-projection-dir', str(parent / 'projection'),
             '--durability', self._durability],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            env=dict(os.environ, TOFU_STORAGE_TOKEN=_TEST_SECRET.decode('ascii')), text=True)
        try:
            stdout, stderr = contender.communicate(timeout=120)
        except subprocess.TimeoutExpired:
            contender.kill()
            stdout, stderr = contender.communicate()
        return _call_rust('classify_second_authority', {
            'returncode': contender.returncode, 'stdout': stdout or '', 'stderr': stderr or '',
        })

    def prepare_workload(self) -> None:
        """Renew a session after other engines may have exceeded its idle lease.

        This happens before setup/warmup/timing. Mid-workload transport errors
        remain failures; commands are never blindly retried after a lost ACK.
        """
        if self._client_mode in ('application', 'embedded'):
            return
        if self._port is None:
            raise BenchError('tofu-db benchmark engine is not started')
        if self._session is not None:
            self._session.close()
        self._session = StorageV2Session(
            '127.0.0.1', self._port, _TEST_SECRET,
            owner_id=_OWNER_ID, tenant_id=_TENANT_ID, timeout=30.0,
        )

    def execute(self, operation: str, payload: dict, command: bool) -> None:
        if self._client_mode == 'application':
            return _application_execute(self._client, operation, payload,
                                        command, self)
        if self._client_mode == 'embedded':
            return self._embedded_execute(operation, payload, command)
        return _v2_execute(self._session, operation, payload, command, self)

    def open_session(self) -> '_V2ThreadSession':
        """One extra authenticated session for a concurrent-phase thread.

        A ``StorageV2Session`` is a single synchronous socket, so each thread
        in the concurrent phase drives its own connection; the daemon serves
        them in parallel exactly like production clients. The embedded
        runtime is Send+Sync with the GIL released around calls, so threads
        share it with the same parallelism.
        """
        if self._client_mode in ('application', 'embedded'):
            return _LegacyThreadSession(self)
        if self._port is None:
            raise BenchError('tofu-db benchmark engine is not started')
        return _V2ThreadSession(StorageV2Session(
            '127.0.0.1', self._port, _TEST_SECRET,
            owner_id=_OWNER_ID, tenant_id=_TENANT_ID, timeout=30.0,
        ), self)

    def _serve_log(self):
        """Open this launch's stderr log in the engine's private log directory."""
        if self._log_dir is None:
            self._log_dir = Path(tempfile.mkdtemp(prefix='tofudb-perf-serve-'))
            self._log_launches = 0
        self._log_launches += 1
        path = self._log_dir / f'serve-{self._log_launches}.log'
        self._log = path.open('x', encoding='utf-8')
        self.log_path = str(path)
        return self._log

    def retain_logs(self) -> None:
        """Keep the daemon logs past ``stop()``; call before reporting a failure."""
        self._retain_logs = True

    def _settle_logs(self) -> None:
        """Delete the logs of a clean run; keep and name them after a failure."""
        log_dir, retain = self._log_dir, self._retain_logs
        self._log_dir, self._retain_logs = None, False
        if log_dir is None:
            return
        if retain:
            print(f'tofu-db serve logs retained: {log_dir}', file=sys.stderr, flush=True)
        else:
            shutil.rmtree(log_dir, ignore_errors=True)
            self.log_path = None

    def stop(self) -> None:
        if self._embedded is not None:
            try:
                self._embedded.close()
            except BaseException:
                self._write_bytes_incomplete = True
                raise
            finally:
                self._accumulate_write_bytes()
            self._embedded = None
        elif self._client_mode == 'embedded':
            self._accumulate_write_bytes()
        self._close_connections()
        if self._log is not None:
            self._log.close()
        if self._process is not None:
            self._accumulate_write_bytes()
            if self._process.stdin:
                self._process.stdin.close()
            try:
                if self._process.wait(timeout=30) != 0:
                    self._retain_logs = True
            except subprocess.TimeoutExpired:
                self._retain_logs = True
                self._process.kill()
                self._process.wait(timeout=10)
        for path in self._dirs:
            shutil.rmtree(path, ignore_errors=True)
        self._settle_logs()


def _kill_benchmark_child(process, sample_after_signal):
    """Require signal exit of the owned process, never substitute a clean stop."""
    if process is None or process.poll() is not None:
        raise BenchError('benchmark has no running owned storage child to SIGKILL')
    process.kill()
    sample_after_signal()
    try:
        exit_code = process.wait(timeout=30)
    except subprocess.TimeoutExpired as exc:
        raise BenchError('benchmark SIGKILL did not reap within 30 s') from exc
    if exit_code != -signal.SIGKILL:
        raise BenchError(f'benchmark child did not exit by SIGKILL: {exit_code}')
    return exit_code


def _crash_receipt(killed, exit_code, authority):
    return {'killed_pid': killed.pid, 'exit_code': exit_code,
            'authority_directory': str(authority)}


def _record_benchmark_reopen(receipt, killed, reopened, authority):
    if (reopened is None or reopened is killed or reopened.poll() is not None
            or receipt['authority_directory'] != str(authority)):
        raise BenchError('benchmark did not reopen the same authority with a running replacement child')
    receipt['reopened_pid'] = reopened.pid


class LegacyEngine:
    """The legacy Python storage authority on one backend."""

    def __init__(self, backend: str, postgres_dsn: str = '',
                 authority_dir_parent: Path | None = None):
        self.name = backend
        self._backend = backend
        self._authority_dir_parent = authority_dir_parent
        self._retry_backpressure = os.environ.get(
            'TOFUDB_PERF_RETRY_BACKPRESSURE', '') == '1'
        self.client_retries = 0
        self._postgres_dsn = postgres_dsn
        self._project_root: Path | None = None
        self._runtime = None
        self._client = None
        self._dsn_file: Path | None = None
        self._token: str | None = None
        self._write_bytes_baseline: int | None = None
        self._write_bytes_accumulated: int = 0
        self._child_pid: int | None = None

    def start(self) -> None:
        # Startup is sequential; only the child launch may see these overrides.
        # Never attach to a caller's live sidecar or publish a global runtime.
        try:
            with patch.dict(os.environ):
                os.environ.pop('TOFU_STORAGE_TEST_POSTGRES_DSN_FILE', None)
                os.environ.pop('TOFU_STORAGE_CONNECTION_FILE', None)
                # A volume comparison cannot silently relocate SQLite's WAL.
                if self._backend == 'sqlite':
                    os.environ['TOFU_STORAGE_FASTPATH'] = 'off'
                self._start_isolated()
        except BaseException:
            self.stop()
            raise

    def _start_isolated(self) -> None:
        self._project_root = Path(tempfile.mkdtemp(
            prefix=f'legacy-perf-{self._backend}-',
            dir=self._authority_dir_parent)) / uuid.uuid4().hex[:8]
        self._project_root.mkdir(parents=True, exist_ok=True)
        if self._backend == 'postgres':
            if not self._postgres_dsn:
                raise BenchError('postgres engine requires --postgres-dsn')
            os.environ['TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE'] = '1'
            handle, dsn_name = tempfile.mkstemp(prefix='tofudb-perf-dsn-')
            with os.fdopen(handle, 'w', encoding='utf-8') as stream:
                stream.write(self._postgres_dsn)
            self._dsn_file = Path(dsn_name)
            os.environ['TOFU_STORAGE_TEST_POSTGRES_DSN_FILE'] = dsn_name
        os.environ.setdefault(
            'TOFU_STORAGE_TOKEN', uuid.uuid4().hex + uuid.uuid4().hex)
        self._token = os.environ['TOFU_STORAGE_TOKEN']
        self._launch_runtime()

    def _launch_runtime(self) -> None:
        from lib.storage import StorageRuntime, StorageSupervisor

        self._runtime = StorageRuntime(
            StorageSupervisor(
                project_root=self._project_root,
                backend=self._backend,
                startup_timeout=120,
            ),
            auto_restart=False,
        )
        self._runtime.start()
        self._client = self._runtime.client(write=True)
        pid = None
        try:
            status = self._runtime.status()
            pid = status.get('pid') if isinstance(status, dict) else None
        except Exception:  # noqa: BLE001 - status is best-effort telemetry
            pid = None
        self._child_pid = pid
        self._write_bytes_baseline = _pid_write_bytes(pid)

    def _accumulate_write_bytes(self) -> None:
        current = _pid_write_bytes(self._child_pid)
        if current is not None and self._write_bytes_baseline is not None:
            self._write_bytes_accumulated += max(
                0, current - self._write_bytes_baseline)
        self._write_bytes_baseline = None

    def restart_cycle(self) -> tuple[float, float]:
        """Graceful runtime stop then reopen of the SAME project root.

        Mirrors a production server bounce on existing data; the engine
        overrides are re-applied only for the child launch exactly like the
        initial start, never leaking into the parent environment.
        """
        if self._runtime is None or self._project_root is None:
            raise BenchError('legacy benchmark engine is not started')
        self._accumulate_write_bytes()
        began = time.perf_counter_ns()
        self._runtime.stop()
        shutdown_ms = (time.perf_counter_ns() - began) / 1e6
        self._runtime = None
        self._client = None
        overrides = {}
        if self._backend == 'sqlite':
            overrides['TOFU_STORAGE_FASTPATH'] = 'off'
        if self._token:
            overrides['TOFU_STORAGE_TOKEN'] = self._token
        if self._backend == 'postgres':
            if self._dsn_file is None:
                raise BenchError('postgres engine lost its disposable DSN')
            overrides['TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE'] = '1'
            overrides['TOFU_STORAGE_TEST_POSTGRES_DSN_FILE'] = str(
                self._dsn_file)
        began = time.perf_counter_ns()
        with patch.dict(os.environ, overrides):
            os.environ.pop('TOFU_STORAGE_CONNECTION_FILE', None)
            self._launch_runtime()
        reopen_ms = (time.perf_counter_ns() - began) / 1e6
        return shutdown_ms, reopen_ms

    def execute(self, operation: str, payload: dict, command: bool):
        return _application_execute(self._client, operation, payload, command)

    def crash_cycle(self) -> float:
        """SIGKILL the storage child then relaunch the runtime, timed.

        Mirrors TofuDbEngine.crash_cycle for the sidecar: the kill lands
        after the caller's acknowledged writes, so SQLite WAL recovery must
        present exactly those rows when the runtime comes back.
        """
        if self._runtime is None:
            raise BenchError('legacy benchmark engine is not started')
        killed = self._runtime._supervisor._process
        began = time.perf_counter_ns()
        self.last_crash_receipt = None
        exit_code = _kill_benchmark_child(killed, self._accumulate_write_bytes)
        self.last_crash_receipt = _crash_receipt(killed, exit_code, self._project_root)
        self._relaunch_after_kill(None)
        _record_benchmark_reopen(self.last_crash_receipt, killed,
                                 self._runtime._supervisor._process, self._project_root)
        return (time.perf_counter_ns() - began) / 1e6

    def _relaunch_overrides(self) -> dict:
        overrides = {}
        if self._backend == 'sqlite':
            overrides['TOFU_STORAGE_FASTPATH'] = 'off'
        if self._token:
            overrides['TOFU_STORAGE_TOKEN'] = self._token
        return overrides

    def _relaunch_after_kill(self, pid: int | None) -> None:
        if pid is not None:
            # The killed sidecar is this process's child: it stays a zombie
            # until the runtime's monitor polls it, which is not its death.
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline and pid_is_alive(pid):
                time.sleep(0.05)
        self._accumulate_write_bytes()
        try:
            self._runtime.stop()
        except Exception:  # noqa: BLE001 - the child is already dead
            pass
        self._runtime = None
        self._client = None
        with patch.dict(os.environ, self._relaunch_overrides()):
            os.environ.pop('TOFU_STORAGE_CONNECTION_FILE', None)
            self._launch_runtime()

    def sigkill_authority(self) -> int:
        """SIGKILL the storage child observed at launch; clients observe the loss themselves."""
        pid = self._child_pid
        if self._runtime is None or type(pid) is not int:
            raise BenchError('legacy benchmark engine has no observed storage child')
        os.kill(pid, signal.SIGKILL)
        return pid

    def reopen_after_sigkill(self) -> float:
        """Await the killed child, then relaunch the SAME project root, timed."""
        if self._runtime is None:
            raise BenchError('legacy benchmark engine is not started')
        began = time.perf_counter_ns()
        self._relaunch_after_kill(self._child_pid)
        return (time.perf_counter_ns() - began) / 1e6

    def second_authority_attempt(self) -> dict:
        """Start a second production supervisor on this live project root.

        The supervisor's lease probe (an OS lock attempt on the project's
        storage lock file) must defer it; an admitted contender is stopped.
        """
        from lib.storage import StorageSupervisor
        from lib.storage.errors import StorageStartDeferred

        if self._runtime is None or self._project_root is None:
            raise BenchError('legacy benchmark engine is not started')
        contender = StorageSupervisor(project_root=self._project_root,
                                      backend=self._backend, startup_timeout=120)
        mechanism = 'second storage supervisor on the live project root'
        try:
            with patch.dict(os.environ, self._relaunch_overrides()):
                os.environ.pop('TOFU_STORAGE_CONNECTION_FILE', None)
                contender.start()
        except StorageStartDeferred as exc:
            return {'mechanism': mechanism, 'outcome': 'refused', 'diagnostic': str(exc)[:500]}
        except Exception as exc:  # noqa: BLE001 - any other refusal is not a lock witness
            return {'mechanism': mechanism, 'outcome': 'error',
                    'diagnostic': f'{type(exc).__name__}: {exc}'[:500]}
        contender.stop()
        return {'mechanism': mechanism, 'outcome': 'admitted',
                'diagnostic': 'a second authority started while the first was serving'}

    def authority_path(self) -> Path:
        """The disposable project root holding this adapter's store (read-only)."""
        if self._project_root is None:
            raise BenchError('legacy benchmark engine is not started')
        return self._project_root

    def open_session(self) -> _LegacyThreadSession:
        if self._client is None:
            raise BenchError('legacy benchmark engine is not started')
        return _LegacyThreadSession(self)

    def stop(self) -> None:
        try:
            if self._runtime is not None:
                try:
                    self._accumulate_write_bytes()
                    self._runtime.stop()
                except Exception:
                    pass
        finally:
            try:
                if self._project_root is not None:
                    shutil.rmtree(self._project_root.parent, ignore_errors=True)
            finally:
                if self._dsn_file is not None:
                    self._dsn_file.unlink(missing_ok=True)


class _RawSqliteSession:
    """One connection's execute/close surface for the concurrent phases.

    WAL readers never block the writer; writers serialize through
    ``BEGIN IMMEDIATE`` plus a 30 s busy timeout, which is exactly the raw
    engine's single-writer ceiling under the swarm shape.
    """

    def __init__(self, engine: 'RawSqliteEngine', connection: sqlite3.Connection):
        self._engine = engine
        self._conn = connection

    def execute(self, operation: str, payload: dict, command: bool):
        return self._engine._execute_on(self._conn, operation, payload, command)

    def close(self) -> None:
        self._conn.close()


class RawSqliteEngine:
    """Bare in-process SQLite: the engine-floor baseline.

    Identical logical operation shapes as the other engines, executed as
    direct SQL in the harness process — no supervisor, socket, or
    serialization layer. Durability is symmetric with the sidecar and with
    ``tofudb --durability strict``: WAL journal, ``synchronous=FULL``, one
    durable commit per logical command. Answers "what does the embedded
    engine itself cost on this workload", which bounds the client-stack tax
    both production stacks pay.

    Honest limits of the reference point:

    * ``crash_cycle`` closes and reopens the in-process connection. Reports
      label this graceful control explicitly: it does not certify crash
      recovery or acknowledged durability after SIGKILL.
    * ``engine_write_bytes`` is the whole harness process's
      ``/proc/self/io`` delta since this engine started — an upper bound
      that over-includes the benchmark's own incidental writes (serve logs,
      report I/O); the engine's own WAL/DB writes dominate it.
    * Application-domain cold families with no engine meaning
      (``task_results.recovery_pending``, ``timer.active.count``,
      ``credential.list``) read real but empty tables, pricing the engine's
      point-read floor rather than any product semantics.
    """

    name = 'rawsqlite'

    def __init__(self, authority_dir_parent: Path | None = None):
        self._retry_backpressure = os.environ.get(
            'TOFUDB_PERF_RETRY_BACKPRESSURE', '') == '1'
        self.client_retries = 0
        self._authority_dir_parent = authority_dir_parent
        self._dir: Path | None = None
        self._db_path: Path | None = None
        self._conn: sqlite3.Connection | None = None
        self._fts = False
        self._write_bytes_baseline: int | None = None
        self._write_bytes_accumulated = 0

    # ── lifecycle ────────────────────────────────────────────────────────
    def start(self) -> None:
        try:
            self._dir = Path(tempfile.mkdtemp(prefix='rawsqlite-perf-', dir=self._authority_dir_parent))
            self._db_path = self._dir / 'authority.db'
            self._conn = self._connect()
            self._install_schema(self._conn)
            self._write_bytes_baseline = _pid_write_bytes(os.getpid())
        except BaseException:
            self.stop()
            raise

    def _connect(self) -> sqlite3.Connection:
        conn = sqlite3.connect(
            str(self._db_path), isolation_level=None,
            check_same_thread=False, timeout=30.0)
        conn.execute('PRAGMA journal_mode=WAL')
        # symmetric with the sidecar's FULL journal and tofudb strict mode
        conn.execute('PRAGMA synchronous=FULL')
        return conn

    def _install_schema(self, conn: sqlite3.Connection) -> None:
        conn.executescript("""
CREATE TABLE IF NOT EXISTS records(
    namespace TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
    PRIMARY KEY(namespace, key)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS conversations(
    conv_id TEXT PRIMARY KEY, user_id INTEGER NOT NULL,
    title TEXT NOT NULL, settings TEXT NOT NULL,
    created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS conversations_by_updated
    ON conversations(user_id, updated_at DESC, conv_id);
CREATE TABLE IF NOT EXISTS turns(
    turn_id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL,
    user_id INTEGER NOT NULL, actor TEXT NOT NULL, status TEXT NOT NULL,
    content TEXT NOT NULL, lane_id TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS turns_by_conv
    ON turns(conversation_id, created_at, turn_id);
CREATE TABLE IF NOT EXISTS task_results(
    task_id TEXT PRIMARY KEY, pending INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS timers(
    timer_id TEXT PRIMARY KEY, active INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS credentials(
    credential_id TEXT PRIMARY KEY, owner_user_id INTEGER NOT NULL);
""")
        self._fts = conn.execute(
            "SELECT count(*) FROM sqlite_master"
            " WHERE type='table' AND name='search_index'").fetchone()[0] > 0
        if not self._fts:
            try:
                conn.execute(
                    "CREATE VIRTUAL TABLE search_index"
                    " USING fts5(turn_id UNINDEXED, content)")
                self._fts = True
            except sqlite3.OperationalError:
                self._fts = False  # LIKE fallback keeps the phase measured.

    def restart_cycle(self) -> tuple[float, float]:
        """Graceful close then reopen of the SAME database file, both timed."""
        if self._conn is None or self._db_path is None:
            raise BenchError('rawsqlite benchmark engine is not started')
        began = time.perf_counter_ns()
        self._conn.close()
        shutdown_ms = (time.perf_counter_ns() - began) / 1e6
        began = time.perf_counter_ns()
        self._conn = self._connect()
        reopen_ms = (time.perf_counter_ns() - began) / 1e6
        return shutdown_ms, reopen_ms

    def crash_cycle(self) -> float:
        """Graceful reopen control, not a process-crash recovery measurement."""
        if self._conn is None or self._db_path is None:
            raise BenchError('rawsqlite benchmark engine is not started')
        began = time.perf_counter_ns()
        stale = self._conn
        self._conn = None
        try:
            stale.close()  # SQLite may checkpoint on this orderly close.
        except sqlite3.Error:
            pass
        self._conn = self._connect()
        return (time.perf_counter_ns() - began) / 1e6

    def open_session(self) -> _RawSqliteSession:
        if self._db_path is None:
            raise BenchError('rawsqlite benchmark engine is not started')
        return _RawSqliteSession(self, self._connect())

    def stop(self) -> None:
        try:
            if self._conn is not None:
                try:
                    self._conn.close()
                except sqlite3.Error:
                    pass
                self._conn = None
        finally:
            if self._dir is not None:
                shutil.rmtree(self._dir, ignore_errors=True)
                self._dir = None

    # ── operation dispatch ───────────────────────────────────────────────
    def execute(self, operation: str, payload: dict, command: bool):
        if self._conn is None:
            raise BenchError('rawsqlite benchmark engine is not started')
        return self._execute_on(self._conn, operation, payload, command)

    def _execute_on(self, conn: sqlite3.Connection, operation: str,
                    payload: dict, command: bool):
        """One logical op with the production-faithful bounded-retry policy.

        A failed command transaction is rolled back before any retry, so a
        retried op applies exactly once (the same idempotence the client
        stacks get from command receipts).
        """
        attempts = 6000 if self._retry_backpressure else 1
        for _attempt in range(attempts):
            try:
                return self._dispatch(conn, operation, payload, command)
            except sqlite3.OperationalError as exc:
                if 'lock' not in str(exc).lower():
                    raise BenchError(f'{operation}: {exc}') from exc
                self.client_retries += 1
                try:
                    conn.execute('ROLLBACK')
                except sqlite3.Error:
                    pass
                time.sleep(0.01)
        raise BenchError(f'{operation}: database is locked')

    @staticmethod
    def _transact(conn: sqlite3.Connection, fn):
        conn.execute('BEGIN IMMEDIATE')
        try:
            result = fn()
        except BaseException:
            try:
                conn.execute('ROLLBACK')
            except sqlite3.Error:
                pass
            raise
        conn.execute('COMMIT')
        return result

    def _dispatch(self, conn: sqlite3.Connection, operation: str,
                  payload: dict, command: bool):
        handler = getattr(self, '_op_' + operation.replace('.', '__'), None)
        if handler is None:
            raise UnsupportedBenchmarkOperation(f'unsupported operation {operation}')
        if command:
            return self._transact(conn, lambda: handler(conn, payload))
        return handler(conn, payload)

    # ── record.* ─────────────────────────────────────────────────────────
    def _op_record__put(self, conn, payload):
        conn.execute(
            'INSERT OR REPLACE INTO records(namespace, key, value)'
            ' VALUES (?, ?, ?)',
            (payload['namespace'], payload['key'],
             json.dumps(payload['value'])))
        return {}

    def _op_record__get(self, conn, payload):
        row = conn.execute(
            'SELECT value FROM records WHERE namespace=? AND key=?',
            (payload['namespace'], payload['key'])).fetchone()
        return None if row is None else json.loads(row[0])

    def _op_record__list(self, conn, payload):
        prefix = payload.get('prefix', '')
        rows = conn.execute(
            "SELECT key, value FROM records"
            " WHERE namespace=? AND substr(key, 1, ?)=?"
            " ORDER BY key LIMIT ?",
            (payload['namespace'], len(prefix), prefix,
             payload.get('limit', 100))).fetchall()
        return [{'key': key, 'value': json.loads(value)} for key, value in rows]

    # ── conversation.* ───────────────────────────────────────────────────
    def _op_conversation__create(self, conn, payload):
        try:
            conn.execute(
                'INSERT INTO conversations'
                ' (conv_id, user_id, title, settings, created_at, updated_at)'
                ' VALUES (?, ?, ?, ?, ?, ?)',
                (payload['conv_id'], payload['user_id'], payload['title'],
                 json.dumps(payload.get('settings') or {}),
                 payload['created_at'], payload['updated_at']))
        except sqlite3.IntegrityError as exc:
            raise BenchError(
                f"conversation.create: database_conflict {exc}") from exc
        return {}

    def _hydrate(self, conn, conv_id: str, window: int | None) -> list[dict]:
        if window is None:
            rows = conn.execute(
                'SELECT content, actor, created_at FROM turns'
                ' WHERE conversation_id=? ORDER BY created_at, turn_id',
                (conv_id,)).fetchall()
        else:
            rows = conn.execute(
                'SELECT content, actor, created_at FROM turns'
                ' WHERE conversation_id=?'
                ' ORDER BY created_at DESC, turn_id DESC LIMIT ?',
                (conv_id, window)).fetchall()
            rows.reverse()
        return [{'content': content, 'actor': actor, 'created_at': at}
                for content, actor, at in rows]

    def _op_conversation__list(self, conn, payload):
        rows = conn.execute(
            'SELECT conv_id, title, settings, created_at, updated_at'
            ' FROM conversations WHERE user_id=?'
            ' ORDER BY updated_at DESC, conv_id LIMIT ?',
            (payload['user_id'], payload.get('limit', 50))).fetchall()
        include = bool(payload.get('include_messages'))
        items = []
        for conv_id, title, settings, created, updated in rows:
            item = {
                'conv_id': conv_id, 'title': title,
                'settings': json.loads(settings),
                'created_at': created, 'updated_at': updated,
            }
            if include:
                item['messages'] = self._hydrate(conn, conv_id, None)
            items.append(item)
        return items

    def _op_conversation__get(self, conn, payload):
        row = conn.execute(
            'SELECT title, settings, created_at, updated_at'
            ' FROM conversations WHERE conv_id=?',
            (payload['conv_id'],)).fetchone()
        if row is None:
            raise BenchError('conversation.get: not_found')
        window = payload.get('message_window')
        count = conn.execute(
            'SELECT count(*) FROM turns WHERE conversation_id=?',
            (payload['conv_id'],)).fetchone()[0]
        title, settings, created, updated = row
        return {
            'conv_id': payload['conv_id'], 'title': title,
            'settings': json.loads(settings),
            'created_at': created, 'updated_at': updated,
            'messages': self._hydrate(conn, payload['conv_id'], window),
            'metadata': {'msg_count': int(count)},
        }

    def _op_conversation__count(self, conn, payload):
        count = conn.execute('SELECT count(*) FROM conversations').fetchone()[0]
        return {'count': int(count)}

    def _op_conversation__search(self, conn, payload):
        query = payload.get('query') or ''
        if not query.strip():
            # Raw engine indexes synchronously inside each append's commit:
            # coverage is ready by construction, never eventually consistent.
            return {'items': [], 'incomplete': False, 'next_cursor': None,
                    'coverage': 'ready', 'coverage_reasons': []}
        limit = payload.get('limit', 50)
        cursor = payload.get('cursor')
        offset = int(cursor) if cursor else 0
        if self._fts:
            rows = conn.execute(
                'SELECT t.turn_id, t.conversation_id, t.content'
                ' FROM search_index s JOIN turns t ON t.turn_id = s.turn_id'
                ' WHERE search_index MATCH ?'
                ' ORDER BY s.rank LIMIT ? OFFSET ?',
                ('"' + query.replace('"', '""') + '"',
                 limit + 1, offset)).fetchall()
        else:
            rows = conn.execute(
                "SELECT turn_id, conversation_id, content FROM turns"
                " WHERE content LIKE '%' || ? || '%' ESCAPE '\\'"
                " ORDER BY created_at DESC LIMIT ? OFFSET ?",
                (query.replace('\\', '\\\\').replace('%', '\\%')
                      .replace('_', '\\_'),
                 limit + 1, offset)).fetchall()
        items = [{'turn_id': turn_id, 'conversation_id': conv_id,
                  'snippet': content[:200]}
                 for turn_id, conv_id, content in rows[:limit]]
        next_cursor = str(offset + limit) if len(rows) > limit else None
        return {'items': items, 'incomplete': False,
                'next_cursor': next_cursor}

    # ── turn.* ───────────────────────────────────────────────────────────
    def _op_turn__append_settled(self, conn, payload):
        conv = payload['conversation_id']
        content = (payload.get('projection') or {}).get('content') or ''
        exists = conn.execute(
            'SELECT 1 FROM conversations WHERE conv_id=?',
            (conv,)).fetchone()
        if exists is None:
            defaults = payload.get('conversation_defaults') or {}
            if not defaults.get('allowCreate'):
                raise BenchError('turn.append_settled: conversation missing')
            conn.execute(
                'INSERT INTO conversations'
                ' (conv_id, user_id, title, settings, created_at, updated_at)'
                ' VALUES (?, ?, ?, ?, ?, ?)',
                (conv, payload['user_id'], defaults.get('title', ''),
                 json.dumps(defaults.get('settings') or {}),
                 defaults.get('createdAt', payload['created_at']),
                 payload['now']))
        try:
            conn.execute(
                'INSERT INTO turns'
                ' (turn_id, conversation_id, user_id, actor, status,'
                '  content, lane_id, created_at)'
                ' VALUES (?, ?, ?, ?, ?, ?, ?, ?)',
                (payload['turn_id'], conv, payload['user_id'],
                 payload['actor'], payload['status'], content,
                 payload['lane_id'], payload['created_at']))
        except sqlite3.IntegrityError as exc:
            raise BenchError(
                f'turn.append_settled: database_conflict {exc}') from exc
        if self._fts:
            conn.execute(
                'INSERT INTO search_index(turn_id, content) VALUES (?, ?)',
                (payload['turn_id'], content))
        conn.execute(
            'UPDATE conversations SET updated_at=? WHERE conv_id=?',
            (payload['now'], conv))
        return {}

    def _op_turn__sync__snapshot(self, conn, payload):
        limit = payload.get('turn_limit', 20)
        rows = conn.execute(
            'SELECT turn_id, content, actor, created_at FROM turns'
            ' WHERE conversation_id=?'
            ' ORDER BY created_at DESC, turn_id DESC LIMIT ?',
            (payload['conversation_id'], limit)).fetchall()
        rows.reverse()
        return {'turns': [
            {'turn_id': turn_id, 'content': content, 'actor': actor,
             'created_at': at} for turn_id, content, actor, at in rows]}

    def _op_turn__search__backfill(self, conn, payload):
        return {}  # synchronous indexing: no background projection to sweep

    # ── application-domain cold families (empty real tables) ─────────────
    def _op_task_results__recovery_pending(self, conn, payload):
        count = conn.execute(
            'SELECT count(*) FROM task_results WHERE pending=1').fetchone()[0]
        return {'pending': int(count)}

    def _op_timer__active__count(self, conn, payload):
        count = conn.execute(
            'SELECT count(*) FROM timers WHERE active=1').fetchone()[0]
        return {'count': int(count)}

    def _op_credential__list(self, conn, payload):
        rows = conn.execute(
            'SELECT credential_id FROM credentials LIMIT 100').fetchall()
        return [row[0] for row in rows]


# ── Workloads ────────────────────────────────────────────────────────────
# Each workload is (name, setup, operation, iterations[, runner]).  ``setup``
# runs once per engine before warmup; ``operation(i)`` returns
# (operation, payload, command) for iteration i.  The optional fifth element
# replaces ``measure_workload`` for phases that are not sequential loops
# (the concurrent phase supplies its own threading and timing).

def _record_value(i: int) -> dict:
    return _call_rust('record_value', {'i': i})


def _workload_inputs(scale: dict[str, int], user: int, namespace: str):
    from scripts.tofudb_workloads import WorkloadInputs

    return WorkloadInputs(scale=scale, user=user, namespace=namespace,
                          conversation_timestamp=_TS_BASE, search_timestamp=_SEARCH_TS)


def _workload_ports():
    from scripts.tofudb_workloads import WorkloadPorts

    return WorkloadPorts(
        record_value=_record_value, large_turn_content=_large_turn_content,
        execute=_execute_workload_operation, summarize=_latency_summary,
        error=BenchError, unsupported_error=UnsupportedBenchmarkOperation,
        raw_sqlite_type=RawSqliteEngine, measure=measure_workload,
    )


def _workloads(scale: dict[str, int], user: int, *, namespace: str | None = None):
    from scripts.tofudb_workloads import build_workloads

    inputs = _workload_inputs(
        scale, user, namespace if namespace is not None else f'perf_{uuid.uuid4().hex[:8]}')
    return build_workloads(inputs, _workload_ports(), search_word=f'wq{uuid.uuid4().hex[:10]}')


_SCALES = {
    'tiny': {
        'writes': 20, 'reads': 40, 'turn_writes': 20, 'seed_records': 20,
        'seed_convs': 20, 'search_docs': 4, 'search_reads': 20, 'mixed': 50,
        'concurrent_reads': 15, 'concurrent_writes': 15,
        'maintenance_rounds': 2,
        'swarm_writers': 3, 'swarm_readers': 2, 'swarm_writes_each': 8,
        'swarm_reads_each': 8, 'large_turn_writes': 6,
        'history_turns': 60, 'sidebar_hist_convs': 8, 'sidebar_hist_turns': 5,
        'crash_appends': 20,
    },
    'small': {
        'writes': 200, 'reads': 500, 'turn_writes': 200, 'seed_records': 500,
        'seed_convs': 100, 'search_docs': 16, 'search_reads': 100,
        'mixed': 600, 'concurrent_reads': 125, 'concurrent_writes': 150,
        'maintenance_rounds': 3,
        'swarm_writers': 4, 'swarm_readers': 2, 'swarm_writes_each': 50,
        'swarm_reads_each': 50, 'large_turn_writes': 30,
        'history_turns': 400, 'sidebar_hist_convs': 50,
        'sidebar_hist_turns': 10, 'crash_appends': 100,
    },
    'medium': {
        'writes': 1000, 'reads': 2000, 'turn_writes': 1000,
        'seed_records': 2000, 'seed_convs': 500, 'search_docs': 64,
        'search_reads': 400, 'mixed': 3000,
        'concurrent_reads': 500, 'concurrent_writes': 600,
        'maintenance_rounds': 5,
        'swarm_writers': 8, 'swarm_readers': 4, 'swarm_writes_each': 200,
        'swarm_reads_each': 200, 'large_turn_writes': 100,
        'history_turns': 1500, 'sidebar_hist_convs': 100,
        'sidebar_hist_turns': 40, 'crash_appends': 300,
    },
}


def _latency_summary(samples_ms: list[float], *, retain_samples: bool = True) -> dict:
    return _call_rust('latency_summary', {
        'samples_ms': list(samples_ms),
        'minimum_tail_samples': _MINIMUM_TAIL_SAMPLES,
        'retain_samples': retain_samples,
    })


def _execute_workload_operation(engine, operation: str, payload: dict, command: bool):
    """Time one logical query, including every bounded search continuation.

    An empty scan page is progress, never a successful zero-hit benchmark.
    All engines use the same page contract and return at most the requested hits.
    """
    if operation != 'conversation.search':
        return engine.execute(operation, payload, command)
    limit = payload.get('limit', 50)
    if command or type(limit) is not int or not 1 <= limit <= 200:
        raise BenchError('invalid benchmark search request')
    items, cursor, seen = [], None, set()
    deadline = time.monotonic() + 60
    for _ in range(1024):
        if time.monotonic() >= deadline:
            raise BenchError('search continuation deadline exceeded')
        result = engine.execute(operation, {**payload, 'page': True, 'cursor': cursor,
                                            'limit': limit - len(items)}, False)
        if (not isinstance(result, dict) or not isinstance(result.get('items'), list)
                or len(result['items']) > limit - len(items)
                or type(result.get('incomplete')) is not bool):
            raise BenchError('invalid paged search benchmark response')
        items.extend(result['items'])
        cursor = result.get('next_cursor')
        if cursor is not None:
            if not isinstance(cursor, str) or not cursor or len(cursor.encode()) > 8192:
                raise BenchError('invalid search benchmark cursor')
            digest = hashlib.sha256(cursor.encode()).digest()
            if digest in seen:
                raise BenchError('search benchmark cursor did not advance')
            seen.add(digest)
        if len(items) >= limit or cursor is None:
            return items
    raise BenchError('search continuation page budget exceeded')


def measure_workload(engine, setup, operation, iterations: int,
                     warmup: int = 5, *, result_oracle: dict | None = None) -> dict:
    if iterations <= 0 or warmup < 0:
        raise BenchError('iterations must be positive and warmup nonnegative')
    prepare = getattr(engine, 'prepare_workload', None)
    if prepare is not None:
        prepare()
    if setup is not None:
        setup(engine)
    for i in range(warmup):
        op, payload, command = operation(i)
        _execute_workload_operation(engine, op, payload, command)
    from copy import deepcopy

    result_samples = []
    samples_ms: list[float] = []
    for i in range(warmup, warmup + iterations):
        op, payload, command = operation(i)
        request = deepcopy([op, payload, command]) if result_oracle is not None else None
        start = time.perf_counter_ns()
        value = _execute_workload_operation(engine, op, payload, command)
        elapsed_ns = time.perf_counter_ns() - start
        samples_ms.append(elapsed_ns / 1e6)
        if result_oracle is not None:
            result_samples.append({'iteration': i, 'request': request,
                                   'result': deepcopy(value)})
    result = _latency_summary(samples_ms)
    if result_oracle is not None:
        from scripts.tofudb_workloads.result_evidence import FORMAT

        result['result_evidence'] = {
            'format': FORMAT, **result_oracle, 'warmup': warmup,
            'response_shape': 'bare' if isinstance(engine, RawSqliteEngine) else 'versioned',
            'samples': result_samples,
        }
    result['sample_order'] = 'sequential-operation-start'
    # Preserve temporal order in at most ten windows: a global percentile
    # cannot distinguish history-dependent amplification from isolated stalls.
    window_size = max(1, (iterations + 9) // 10)
    result['windows'] = [
        {'start_iteration': warmup + start,
         **_latency_summary(samples_ms[start:start + window_size], retain_samples=False)}
        for start in range(0, iterations, window_size)
    ]
    return result


# ── Binary resolution ────────────────────────────────────────────────────
def _verify_default_binary(binary: Path) -> Path:
    from serverctl_pkg.native_engine import EnginePreparationError, verify_current
    try:
        verify_current(binary, _PROJECT_ROOT)
    except EnginePreparationError as exc:
        raise BenchError('default benchmark binary is stale or unverified; build current sources '
                         'or select a historical build explicitly with --binary') from exc
    return binary


def _resolve_tofudb_binary(explicit: Path | None = None) -> Path:
    performance = os.environ.get('TOFUDB_PERF_BIN', '').strip()
    application = os.environ.get('TOFUDB_BIN', '').strip()
    if explicit is None and performance and application and Path(performance).resolve() != Path(application).resolve():
        raise BenchError('TOFUDB_PERF_BIN and TOFUDB_BIN disagree; select --binary explicitly')
    override = str(explicit) if explicit is not None else performance or application
    if override:
        binary = Path(override).resolve()
        if not binary.is_file() or not os.access(binary, os.X_OK):
            raise BenchError('selected native binary must name an executable file')
        return binary if explicit is not None else _verify_default_binary(binary)
    candidates = [
        _PROJECT_ROOT / 'packages/tofu-db/target/release/tofu-db',
        _PROJECT_ROOT / 'packages/tofu-db/target-differential/debug/tofu-db',
        _PROJECT_ROOT / 'packages/tofu-db/target/debug/tofu-db',
    ]
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return _verify_default_binary(candidate)
    raise BenchError(
        'no tofu-db binary found; build with cargo or set TOFUDB_PERF_BIN')


# ── Report ───────────────────────────────────────────────────────────────
def _footprint_report(engine, directory, workload_reports: dict | None) -> tuple[dict, dict]:
    """Path ownership comes from the existing drivers, not filename heuristics."""
    native, raw = isinstance(engine, TofuDbEngine), isinstance(engine, RawSqliteEngine)
    roots = ({'authority': directory, 'projection': engine._projection_dir} if native
             else {'authority_and_projection' if raw else 'local_artifacts': directory})
    started_at = int(time.time() * 1000)
    footprint = _directory_footprints(roots)
    assembled = _call_rust('assemble_footprint_report', {
        'footprint': footprint,
        'engine_kind': 'tofudb' if native else 'rawsqlite' if raw else 'legacy',
        'engine_backend': engine._backend if isinstance(engine, LegacyEngine) else '',
        'engine_name': engine.name,
        'readiness': getattr(engine, '_search_readiness_observation', None),
        'maintenance_run': (workload_reports or {}).get('maintenance_reopen'),
        'started_at': started_at,
        'finished_at': int(time.time() * 1000),
    })
    return assembled['footprint'], assembled['original']


def _native_resource_budget_observation(engine, *, maintenance: dict | None = None) -> dict:
    """Observe effective policy after timing; environment values are requests."""
    metrics, error_str = None, None
    try:
        engine.prepare_workload()  # Renew an idle direct-wire session outside timing.
        metrics = engine.execute('system.metrics', {}, False)
    except Exception as exc:  # Missing telemetry must not erase measured workloads.
        error_str = f'{type(exc).__name__}: {exc}'
    result = _call_rust('evaluate_native_resource_budget', {
        'metrics': metrics,
        'requested_cache_environment': getattr(engine, '_cache_environment_requested', None),
        'collect_maintenance': maintenance is not None,
        'observed_at_unix_ms': int(time.time() * 1000),
        'error': error_str,
    }, sanitize=True)
    if maintenance is not None and result['maintenance_update'] is not None:
        maintenance.update(result['maintenance_update'])
    return result['observation']


def _engine_resource_report(engine, workload_reports: dict | None = None) -> dict:
    """Post-run local file accounting and OS-level process write volume."""
    if isinstance(engine, TofuDbEngine):
        engine_kind, directory = 'tofudb', engine._data_dir
        pid = os.getpid() if getattr(engine, '_client_mode', '') == 'embedded' else (
            engine._process.pid if engine._process is not None else None)
    elif isinstance(engine, LegacyEngine):
        engine_kind, directory, pid = 'legacy', engine._project_root, None
        if engine._runtime is not None:
            try:
                status = engine._runtime.status()
                pid = status.get('pid') if isinstance(status, dict) else None
            except Exception:  # noqa: BLE001 - best-effort telemetry
                pid = None
    elif isinstance(engine, RawSqliteEngine):
        engine_kind, directory, pid = 'rawsqlite', engine._dir, os.getpid()
    else:
        return {'error': 'unsupported engine type'}
    footprint, original_size = _footprint_report(engine, directory, workload_reports)
    from scripts.tofudb_bench import _mount_type
    comp_fs = {
        name: _mount_type(Path(comp['path']))
        for name, comp in footprint['components'].items()
        if comp['complete'] and comp['path'] is not None
    }
    budget = (
        _native_resource_budget_observation(engine, maintenance=footprint['evidence']['maintenance'])
        if engine_kind == 'tofudb' else None
    )
    return _call_rust('assemble_engine_resource_report', {
        'engine_kind': engine_kind,
        'client_mode': getattr(engine, '_client_mode', 'application'),
        'authority_directory': str(Path(directory).absolute()) if original_size['complete'] else None,
        'footprint': footprint,
        'original_size': original_size,
        'component_filesystems': comp_fs,
        'root_filesystem': _mount_type(Path(directory)) if original_size['complete'] else None,
        'volume_device': Path(directory).stat().st_dev if original_size['complete'] else None,
        'write_bytes_accumulated': getattr(engine, '_write_bytes_accumulated', 0),
        'write_bytes_current': _pid_write_bytes(pid),
        'write_bytes_baseline': getattr(engine, '_write_bytes_baseline', None),
        'write_bytes_observed': getattr(engine, '_write_bytes_observed', False),
        'write_bytes_incomplete': getattr(engine, '_write_bytes_incomplete', False),
        'native_resource_budget': budget,
    })


def _operation_runtime_evidence(name, engine):
    """Observe launch/runtime policy outside every timed workload; never read a live store."""
    if name == 'tofudb':
        engine.prepare_workload()
        raw = engine.execute('system.metrics', {}, False)
    elif name == 'rawsqlite':
        raw = list(engine._conn.execute(
            'SELECT s.synchronous, j.journal_mode FROM pragma_synchronous AS s, pragma_journal_mode AS j').fetchone())
    elif name == 'sqlite':
        raw = engine._client.metrics()
    else:
        return {}
    return _call_rust('extract_runtime_evidence', {'name': name, 'raw': raw}, sanitize=True)


def _finish_operation_evidence(report, engines, before_sources, declared, before_artifacts, runtime_before):
    from benchmarks.conversation_provenance import FORMAT, capture_sources, capture_artifact

    after_sources = capture_sources()
    engines_info, after_artifacts, runtime_after = [], {}, {}
    for name, engine in engines.items():
        embedded = getattr(engine, '_embedded_build_identity', None)
        after_artifacts[name] = (
            capture_artifact(engine._binary, embedded_build_identity=embedded) if name == 'tofudb' else None)
        runtime_after[name] = _operation_runtime_evidence(name, engine)
        info = {'name': name}
        if name == 'tofudb':
            info.update(build_identity=engine._build_identity, client_mode=engine._client_mode,
                        embedded_build_identity=embedded)
        engines_info.append(info)
    assembled = _call_rust('assemble_operation_evidence', {
        'format': FORMAT, 'engines_info': engines_info,
        'before_sources': before_sources, 'after_sources': after_sources,
        'declared': declared, 'before_artifacts': before_artifacts, 'after_artifacts': after_artifacts,
        'runtime_before': runtime_before, 'runtime_after': runtime_after,
        'sqlite_version': sqlite3.sqlite_version, 'python_version': sys.version.split()[0],
    })
    report['measurement'].update(assembled['measurement_updates'])
    report['env'] = assembled['env']


def _measurement_metadata(engines: dict, args=None) -> dict:
    engine = engines.get('tofudb')
    binary = getattr(engine, '_binary', None)
    tofudb_info = None
    if isinstance(binary, Path):
        shared_lib = None
        if getattr(engine, '_client_mode', None) == 'embedded':
            library = binary.parent / 'libtofu_db.so'
            shared_lib = {
                'sha256': _sha256(library), 'bytes': library.stat().st_size,
                'build_identity': getattr(engine, '_embedded_build_identity', None),
            }
        from tofu_db import wire as wire_client
        tofudb_info = {
            'binary': {'path': str(binary.resolve()), 'sha256': _sha256(binary), 'bytes': binary.stat().st_size},
            'binary_source': str(engine._binary_source) if getattr(engine, '_binary_source', None) is not None else None,
            'build_identity': getattr(engine, '_build_identity', {}),
            'checkout_source_sha256': getattr(engine, '_checkout_source_sha256', None),
            'client_mode': getattr(engine, '_client_mode', 'application'),
            'shared_library': shared_lib,
            'durability': getattr(engine, '_durability', 'strict'),
            'wal_flush_ms': getattr(engine, '_wal_flush_ms', 10),
            'wire_client': {
                'source_sha256': hashlib.sha256(Path(wire_client.__file__).read_bytes()).hexdigest(),
                'crc32c': 'compiled' if wire_client._NATIVE_CRC32C is not None else 'python',
                'large_text_json': 'orjson-exact-digit-scan' if wire_client._fast_json is not None else 'stdlib',
                'json_accelerator_version': getattr(wire_client._fast_json, '__version__', None),
            },
        }
    return _call_rust('assemble_measurement_metadata', {
        'benchmark_source_sha256': hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
        'engine_order': list(engines),
        'python_version': sys.version.split()[0],
        'platform': sys.platform,
        'temporary_directory': tempfile.gettempdir(),
        'authority_dir_parent': str(args.authority_dir_parent) if args is not None and args.authority_dir_parent else None,
        'tofudb': tofudb_info,
    })


def _witness_authority(engine) -> dict:
    """Transport, artifact and volume of one witness authority, joined to the receipt offline."""
    from scripts.tofudb_bench import _mount_type
    if isinstance(engine, TofuDbEngine):
        directory = engine._data_dir
        embedded = engine._client_mode == 'embedded'
        artifact = {'binary_sha256': _sha256(engine._binary)}
        if embedded:
            artifact['shared_library_sha256'] = _sha256(engine._binary.parent / 'libtofu_db.so')
        transport = 'embedded' if embedded else 'daemon'
    elif isinstance(engine, LegacyEngine):
        directory, artifact, transport = engine._project_root, None, 'sidecar'
    else:
        raise BenchError('charter witnesses need a native or sidecar authority')
    return {'engine': engine.name, 'transport': transport, 'artifact': artifact,
            'volume': {'filesystem': _mount_type(Path(directory)),
                       'device': Path(directory).stat().st_dev}}


def _witness_process_ids(engine) -> list[int]:
    """Separate authority processes; an embedded engine lives in the harness process."""
    if isinstance(engine, TofuDbEngine) and engine._process is not None:
        return [engine._process.pid]
    if isinstance(engine, LegacyEngine) and engine._child_pid is not None:
        return [engine._child_pid]
    return []


def _witness_failed(witness) -> bool:
    return bool(_call_rust('witness_failed', {'witness': witness}, sanitize=True))


def _charter_witnesses(names: list[str], engines: dict, args, scale: dict) -> dict:
    """Run the selected witnesses on fresh authorities with the measured artifact and volume."""
    from scripts.tofudb_workloads.witnesses import FORMAT, CharterWitnesses, WitnessPorts

    order = tuple(name for name in engines if name in ('tofudb', 'sqlite'))
    if set(order) != {'tofudb', 'sqlite'}:
        return {'format': FORMAT, **{name: {'error': 'charter witnesses need started tofudb and sqlite engines'}
                                     for name in names}}
    native = engines['tofudb']
    pinned = _sha256(native._binary)

    def fresh_engine(name, *, daemon=False):
        if name == 'tofudb':
            client = 'wire' if daemon and args.native_client == 'embedded' else args.native_client
            engine = TofuDbEngine(
                native._binary_source, durability=args.tofudb_durability,
                wal_flush_ms=args.tofudb_wal_flush_ms, client_mode=client,
                expected_sha256=pinned, authority_dir_parent=args.authority_dir_parent)
        else:
            engine = LegacyEngine(name, authority_dir_parent=args.authority_dir_parent)
        engine.start()
        return engine

    witnesses = CharterWitnesses(
        inputs=_workload_inputs(scale, _OWNER_ID, ''), ports=_workload_ports(),
        witness=WitnessPorts(fresh_engine=fresh_engine, describe=_witness_authority,
                             process_ids=_witness_process_ids, measure=measure_workload,
                             minimum_tail_samples=_MINIMUM_TAIL_SAMPLES),
        engine_order=order, specs=_CHARTER_WITNESS_SPECS)
    result = {'format': FORMAT}
    for name in names:
        try:
            result[name] = witnesses.run(name)
        except Exception as exc:  # noqa: BLE001 - one failed witness keeps the others
            result[name] = {'error': f'{type(exc).__name__}: {exc}'}
        print(f'[done] witness {name}', flush=True)
    return result


def _format_latency(milliseconds: float) -> str:
    return _call_rust('format_latency', {'milliseconds': float(milliseconds)})


def _print_report(report: dict) -> None:
    from scripts.tofudb_workloads.result_evidence import compare_results

    engines = report['engines']
    workloads = report['workloads']
    pair_fidelity: dict[str, dict[str, dict]] = {}
    for baseline in engines:
        if baseline == 'tofudb':
            continue
        pair_fidelity[baseline] = {
            name: compare_results({'tofudb': per.get('tofudb'), baseline: per.get(baseline)}, workload=name)
            for name, per in workloads.items()
        }
    slim_workloads = {
        name: {
            eng: ({k: v for k, v in stats.items() if k not in ('result_evidence', 'samples_ms', 'windows')}
                  if isinstance(stats, dict) else stats)
            for eng, stats in per.items()
        }
        for name, per in workloads.items()
    }
    slim_report = {
        'engines': engines, 'workloads': slim_workloads,
        'charter_witnesses': report.get('charter_witnesses'),
        'resources': report.get('resources'),
    }
    print(_call_rust('render_report', {'report': slim_report, 'pair_fidelity': pair_fidelity}, sanitize=True))


def _reset_postgres_database(dsn: str) -> None:
    """Drop/recreate/re-migrate the disposable benchmark database.

    Hard guard: only names that are unambiguously benchmark-owned
    (``tofu_perf*``/``tofu_bench*``) are eligible; system databases and
    anything else refuse before any connection is opened.
    """
    import psycopg
    from psycopg import sql

    info = psycopg.conninfo.conninfo_to_dict(dsn)
    dbname = info.get('dbname', '')
    if (not dbname or dbname in {'postgres', 'template0', 'template1'}
            or not dbname.startswith(('tofu_perf', 'tofu_bench'))):
        raise BenchError(
            '--postgres-reset requires a clearly disposable database name '
            '(tofu_perf*/tofu_bench*), never a live authority')
    maintenance = psycopg.conninfo.make_conninfo(**{**info, 'dbname': 'postgres'})
    with psycopg.connect(maintenance, autocommit=True,
                         connect_timeout=10) as connection:
        connection.execute(
            sql.SQL('DROP DATABASE IF EXISTS {} WITH (FORCE)').format(
                sql.Identifier(dbname)))
        connection.execute(
            sql.SQL('CREATE DATABASE {}').format(sql.Identifier(dbname)))
    from lib.storage.tofudb_migration.sql_schema import migrate_external_postgres
    migrate_external_postgres(dsn)


def _publish_report(path: Path, report) -> None:
    payload = json.dumps(report, indent=2, sort_keys=True)
    temporary = path.with_name(f'.perf-report-{uuid.uuid4().hex}.partial')
    stream = temporary.open('x', encoding='utf-8')
    try:
        with stream:
            stream.write(payload)
            stream.flush()
            os.fsync(stream.fileno())
        # An occupied name, including a concurrent winner, must never be replaced.
        os.link(temporary, path)
        directory = os.open(path.parent, os.O_RDONLY | os.O_DIRECTORY)
        try:
            os.fsync(directory)
        finally:
            os.close(directory)
    finally:
        temporary.unlink(missing_ok=True)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--large-turn-bytes', type=int, default=262144)
    parser.add_argument('--large-turn-pattern', choices=('repetitive', 'unique', 'escaped'), default='repetitive')
    parser.add_argument('--large-turn-writes', type=int)
    parser.add_argument('--large-turn-history', type=int, default=0)
    parser.add_argument('--observe-resources', action='store_true')

    parser.add_argument('--capture-provenance', action='store_true',
                        help='capture complete before/after source/artifact witnesses outside workload clocks for offline charter assessment')
    parser.add_argument('--binary', type=Path, help='explicit native executable; pinned for the whole run')
    parser.add_argument('--authority-dir-parent', type=Path, default=None,
                        help='parent directory for every disposable authority; point it at a network/FUSE mount to benchmark the degraded-filesystem case (the directory must already exist)')
    parser.add_argument('--expected-binary-sha256', default='', help='fail before measurement if the selected build differs')
    parser.add_argument('--scale', choices=sorted(_SCALES), default='small')
    parser.add_argument('--engines', default='tofudb,sqlite,rawsqlite',
                        help='comma subset of tofudb,sqlite,postgres,rawsqlite')
    parser.add_argument('--postgres-dsn', default='',
                        help='DSN for the optional postgres engine')
    parser.add_argument('--postgres-reset', action='store_true',
                        help='drop/recreate/re-migrate the disposable '
                             '--postgres-dsn database before measuring')
    parser.add_argument('--native-client', choices=('application', 'wire', 'embedded'), default='application',
                        help='production Tofu adapter by default; wire measures the raw session, embedded the in-process transport (no daemon)')
    parser.add_argument('--tofudb-durability', default='strict',
                        choices=('strict', 'normal'),
                        help='WAL durability mode for the tofu-db engine '
                             '(default strict; normal is bounded-RPO)')
    parser.add_argument('--tofudb-wal-flush-ms', type=int, default=10,
                        help='background WAL flush interval in ms when '
                             '--tofudb-durability=normal (1..1000)')
    parser.add_argument('--retry-backpressure', action='store_true',
                        help='retry classified retryable rejections with the '
                             'same command id (production-faithful), counted '
                             'and reported; default surfaces them as errors')
    parser.add_argument('--output', default='',
                        help='write one JSON report to a new path (must not exist)')
    parser.add_argument('--workloads', default='',
                        help='comma subset of workload names (default: all)')
    parser.add_argument('--charter-witnesses', default='',
                        help='comma subset of ' + ','.join(_CHARTER_WITNESS_SPECS)
                             + ' or "all": joined charter witnesses on fresh authorities '
                               'beside the measured ones (needs tofudb and sqlite)')
    args = parser.parse_args()
    if args.output and os.path.lexists(args.output):
        parser.error('--output path already exists; choose a new report path')

    cli = _call_rust('validate_cli_plan', {
        'engines_csv': args.engines, 'large_turn_bytes': args.large_turn_bytes,
        'large_turn_history': args.large_turn_history, 'large_turn_writes': args.large_turn_writes,
        'large_turn_pattern': args.large_turn_pattern, 'base_scale': _SCALES[args.scale],
        'charter_witnesses': args.charter_witnesses, 'available_witnesses': list(_CHARTER_WITNESS_SPECS),
    })
    if 'error' in cli:
        parser.error(cli['error'])
    selected, scale, witness_names = cli['selected'], cli['scale'], cli['witness_names']
    workloads = _workloads(scale, _OWNER_ID)
    if args.workloads:
        wf = _call_rust('filter_selected_workloads', {
            'available': [name for name, *_ in workloads], 'requested_csv': args.workloads})
        if 'error' in wf:
            parser.error(wf['error'])
        keep = set(wf['selected'])
        workloads = [entry for entry in workloads if entry[0] in keep]

    if args.retry_backpressure:
        os.environ['TOFUDB_PERF_RETRY_BACKPRESSURE'] = '1'
    if args.postgres_reset:
        if 'postgres' not in selected or not args.postgres_dsn:
            parser.error('--postgres-reset requires the postgres engine and '
                         '--postgres-dsn')
        _reset_postgres_database(args.postgres_dsn)

    before_sources = None
    declared, before_artifacts, runtime_before = {}, {}, {}
    if args.capture_provenance:
        from benchmarks.conversation_provenance import capture_sources, capture_declared_artifact, capture_artifact
        before_sources = capture_sources()

    engines: dict[str, object] = {}
    skipped: dict[str, str] = {}
    for name in selected:
        try:
            if name == 'tofudb':
                engine = TofuDbEngine(
                    _resolve_tofudb_binary(args.binary),
                    expected_sha256=args.expected_binary_sha256,
                    durability=args.tofudb_durability,
                    wal_flush_ms=args.tofudb_wal_flush_ms, client_mode=args.native_client,
                    authority_dir_parent=args.authority_dir_parent)
            elif name in ('sqlite', 'postgres'):
                engine = LegacyEngine(name, postgres_dsn=args.postgres_dsn,
                                      authority_dir_parent=args.authority_dir_parent)
            elif name == 'rawsqlite':
                engine = RawSqliteEngine(authority_dir_parent=args.authority_dir_parent)
            else:
                skipped[name] = 'unknown engine'
                continue
            if args.capture_provenance and name == 'tofudb':
                declared[name] = capture_declared_artifact(engine._binary, embedded=args.native_client == 'embedded')
            engine.start()
        except (BenchError, Exception) as exc:  # noqa: BLE001
            skipped[name] = f'{type(exc).__name__}: {exc}'
            continue
        engines[name] = engine


        if args.capture_provenance:
            try:
                before_artifacts[name] = capture_artifact(engine._binary,
                    embedded_build_identity=getattr(engine, '_embedded_build_identity', None)) if name == 'tofudb' else None
                runtime_before[name] = _operation_runtime_evidence(name, engine)
            except Exception as exc:
                # Preserve the workload error/report/teardown path; missing
                # provenance cannot later qualify as current performance.
                skipped[name + ':provenance'] = f'{type(exc).__name__}: {exc}'
    cpu_affinity = sorted(os.sched_getaffinity(0)) if hasattr(os, 'sched_getaffinity') else None
    try:
        import platform
        report = _call_rust('build_report_header', {
            'scale_name': args.scale, 'scale': scale, 'cpu_affinity': cpu_affinity,
            'engines': list(engines), 'skipped': skipped,
            'measurement': _measurement_metadata(engines, args), 'collection_id': _cid(),
            'workload_order': [row[0] for row in workloads],
            'node_name': platform.node(), 'platform': platform.platform(),
        })
        for entry in workloads:
            name, setup, operation, iterations = entry[:4]
            runner = entry[4] if len(entry) > 4 else measure_workload
            per_engine: dict[str, dict] = {}
            for engine_name, engine in engines.items():
                try:
                    with _observe_resources(engine, args.observe_resources) as resources:
                        per_engine[engine_name] = runner(engine, setup, operation, iterations)
                    per_engine[engine_name].update(resources)
                    retries = getattr(engine, 'client_retries', 0)
                    if retries and 'error' not in per_engine[engine_name]:
                        per_engine[engine_name]['client_retries'] = retries
                    stabilization = getattr(
                        engine, '_search_stabilization_s', None)
                    if (stabilization is not None
                            and name == 'conversation_search'
                            and 'error' not in per_engine[engine_name]):
                        per_engine[engine_name]['stabilization_seconds'] = (
                            stabilization)
                except Exception as exc:  # noqa: BLE001
                    message = f'{type(exc).__name__}: {exc}'
                    log_path = getattr(engine, 'log_path', None)
                    if log_path:
                        engine.retain_logs()
                        message += f' (daemon log: {log_path})'
                    per_engine[engine_name] = {'error': message}
            from scripts.tofudb_workloads.result_evidence import compare_results

            report['workloads'][name] = per_engine
            report.setdefault('operation_result_comparison', {})[name] = compare_results(per_engine, workload=name)
            print(f'[done] {name}', flush=True)
        report['resources'] = {}
        for engine_name, engine in engines.items():
            try:
                report['resources'][engine_name] = _engine_resource_report(
                    engine, {name: per_engine[engine_name]
                             for name, per_engine in report['workloads'].items()})
            except Exception as exc:  # noqa: BLE001
                report['resources'][engine_name] = {
                    'error': f'{type(exc).__name__}: {exc}'}
        if witness_names:
            # After every timed phase, before the closing source/artifact witness.
            report['charter_witnesses'] = _charter_witnesses(witness_names, engines, args, scale)
        if args.capture_provenance:
            try:
                _finish_operation_evidence(report, engines, before_sources, declared, before_artifacts, runtime_before)
            except Exception as exc:
                report['measurement']['provenance_error'] = f'{type(exc).__name__}: {exc}'
                skipped['provenance'] = report['measurement']['provenance_error']
    finally:
        for engine in engines.values():
            engine.stop()

    print('Scope: storage operation measurements; active-conversation capacity and latency NOT ASSESSED.')
    _print_report(report)
    if args.output:
        _publish_report(Path(args.output), report)
        print(f'report written to {args.output}')
    return int(_call_rust('compute_exit_code', {
        'skipped': skipped, 'workloads': report['workloads'],
        'charter_witnesses': report.get('charter_witnesses', {}),
    }, sanitize=True))


if __name__ == '__main__':
    sys.exit(main())
