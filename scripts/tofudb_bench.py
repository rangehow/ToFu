"""Reproducible performance benchmark: Tofu-DB vs the legacy SQLite sidecar.

This harness is the launch-gate performance evidence for Tofu-DB as the
database for agent harnesses.  It replays identical *semantic-operation*
workloads — agent-harness shaped — against both authorities:

* the pre-authority engine — a real ``tofu-db serve`` process speaking the
  storage.v2 wire protocol (``scripts/tofudb_v2_client.py``), and
* the live authority — a real SQLite-backed Sidecar
  (``lib.storage`` client/service contract, as in ``tests._chat_sidecar``),

and records machine-readable JSON results: ops/s, p50/p99/max latency,
daemon RSS / fd count / on-disk footprint, plus exact environment witnesses
(git commit, probe-derived resource budget, CPU/memory observed, mount type).

Methodology discipline (same spirit as certify-filesystem observations):

* fixed seed (``--seed``, default 20260904) derives every payload;
* each cell runs a warmup phase before measurement;
* scale factors are explicit, bounded, and recorded per cell;
* comparisons are only ever between identical semantic workloads — the same
  operation, payload shape, and size class driven through both drivers;
* every workload is bounded and all fixture data is removed after the run
  unless ``--keep-data`` is passed.

This harness MEASURES ONLY: it never modifies engine code, semantic modules,
or contracts.  Engine-level bottlenecks observed here belong in the report.

Usage::

    python3 scripts/tofudb_bench.py --profile smoke --mount native
    python3 scripts/tofudb_bench.py --profile full --mount both \
        --output benchmarks/tofudb_bench_full.json
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import platform
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

_REPO_ROOT = Path(__file__).resolve().parent.parent
_PROJECT_ROOT = _REPO_ROOT
sys.path.insert(0, str(_PROJECT_ROOT))


def _call_rust(op: str, payload: dict[str, Any]) -> Any:
    if str(_REPO_ROOT) not in sys.path:
        sys.path.insert(0, str(_REPO_ROOT))
    from tofu_db import _ops_rust_bridge
    return _ops_rust_bridge.call(f'scripts.tofudb_bench.{op}', payload)


from scripts.tofudb_v2_client import (  # noqa: E402
    StorageV2Error,
    StorageV2Session,
)

# ── Constants ────────────────────────────────────────────────────────────
_DEFAULT_SEED = 20260904
_TEST_SECRET = b'tofudb-bench-secret-00000000000001'  # 34 ASCII bytes
_OWNER_ID = 11
_TENANT_ID = 7
_TURN_TS = 1_800_000_000_000
_CONV_TS = 1_700_000_000_000
# request deadlines generous enough for the 64 MiB checkpoint cells
_RPC_DEADLINE_S = 180.0
# latency sample reservoir cap per cell (keeps JSON + memory bounded)
_MAX_LATENCY_SAMPLES = 200_000

_CARGO_BUILD_TIMEOUT_SECONDS = 1800

KIB = 1024
MIB = 1024 * 1024


# ── Environment witnesses ────────────────────────────────────────────────
def _mount_type(path: Path) -> str:
    """Return the filesystem type for the longest /proc/mounts prefix."""
    target = os.path.realpath(str(path))
    try:
        with open('/proc/mounts', encoding='utf-8') as handle:
            text = handle.read()
    except OSError:
        return 'unknown'
    return _call_rust('parse_proc_mounts', {'text': text, 'target': target})


def _memory_total_bytes() -> int | None:
    try:
        with open('/proc/meminfo', encoding='utf-8') as handle:
            return _call_rust('parse_proc_kb', {'text': handle.read(), 'prefix': 'MemTotal:'})
    except OSError:
        return None


def _git_commit() -> str:
    try:
        result = subprocess.run(
            ['git', 'rev-parse', 'HEAD'], cwd=_PROJECT_ROOT,
            check=True, capture_output=True, text=True, timeout=30,
        )
        return result.stdout.strip()
    except (OSError, subprocess.CalledProcessError):
        return 'unknown'


# ── Process / directory sampling ─────────────────────────────────────────
def _proc_rss_bytes(pid: int) -> int | None:
    try:
        with open(f'/proc/{pid}/status', encoding='utf-8') as handle:
            return _call_rust('parse_proc_kb', {'text': handle.read(), 'prefix': 'VmRSS:'})
    except OSError:
        return None


def _proc_fd_count(pid: int) -> int | None:
    try:
        return len(os.listdir(f'/proc/{pid}/fd'))
    except OSError:
        return None


def _dir_bytes(path: Path) -> int:
    total = 0
    for root, _dirs, files in os.walk(path):
        for name in files:
            try:
                total += os.lstat(os.path.join(root, name)).st_size
            except OSError:
                pass
    return total


# ── Deterministic content ────────────────────────────────────────────────
_CONTENT_BLOCK_CACHE: dict[str, str] = {}
_CONTENT_CACHE_LOCK = threading.Lock()


def _content_block(label: str) -> str:
    """64 KiB deterministic printable block derived from the seed label."""
    with _CONTENT_CACHE_LOCK:
        block = _CONTENT_BLOCK_CACHE.get(label)
        if block is None:
            block = _call_rust('content_block', {'label': label})
            _CONTENT_BLOCK_CACHE[label] = block
        return block


def sized_content(label: str, size_bytes: int) -> str:
    """Deterministic ASCII document of exactly ``size_bytes`` characters."""
    block = _content_block(label)
    return (block * (size_bytes // len(block) + 1))[:size_bytes]


# ── Drivers ──────────────────────────────────────────────────────────────
@dataclass
class Outcome:
    ok: bool
    value: Any = None
    error_code: str = ''
    error_message: str = ''


class TofuDbDriver:
    """One storage.v2 connection; create one per worker thread."""

    def __init__(self, host: str, port: int, timeout: float = _RPC_DEADLINE_S):
        self._session = StorageV2Session(
            host, port, _TEST_SECRET,
            owner_id=_OWNER_ID, tenant_id=_TENANT_ID, timeout=timeout,
        )

    def execute(
        self, operation: str, payload: dict[str, Any], command_id: str | None,
    ) -> Outcome:
        deadline = int(time.time() * 1000) + int(_RPC_DEADLINE_S * 1000)
        try:
            response = self._session.request(
                operation, payload,
                command_id=command_id, deadline_unix_ms=deadline,
            )
        except StorageV2Error as exc:
            return Outcome(ok=False, error_code=exc.code,
                           error_message=exc.message)
        except (OSError, ValueError) as exc:
            return Outcome(ok=False, error_code=f'client:{type(exc).__name__}',
                           error_message=str(exc)[:200])
        if response.status != 0:
            return Outcome(ok=False,
                           error_code=response.error_code or 'unknown',
                           error_message=(response.error_message or '')[:200])
        return Outcome(ok=True, value=response.json())

    def close(self) -> None:
        self._session.close()


class LegacyDriver:
    """Drives the real Python storage authority (thread-safe client)."""

    def __init__(self):
        from lib.storage import get_storage_client

        self._client = get_storage_client(write=True)

    def execute(
        self, operation: str, payload: dict[str, Any], command_id: str | None,
    ) -> Outcome:
        from lib.storage.errors import StorageError

        try:
            if command_id is None:
                result = self._client.query(
                    operation, payload, deadline=_RPC_DEADLINE_S)
            else:
                result = self._client.command(
                    operation, payload, command_id, deadline=_RPC_DEADLINE_S)
        except StorageError as exc:
            return Outcome(ok=False, error_code=exc.code,
                           error_message=str(exc)[:200])
        except (OSError, ValueError) as exc:
            return Outcome(ok=False, error_code=f'client:{type(exc).__name__}',
                           error_message=str(exc)[:200])
        return Outcome(ok=True, value=result)

    def close(self) -> None:
        pass


# ── Authority lifecycle ──────────────────────────────────────────────────
def cargo_target_directory(root: Path, name: str) -> Path:
    from serverctl_pkg import native_engine
    return native_engine.cargo_target_directory(root, name)


def _discover_cargo() -> tuple[str | None, dict[str, str]]:
    from serverctl_pkg import native_engine
    return native_engine.resolve_cargo(os.environ, root=_PROJECT_ROOT)


def _resolve_tofudb_binary() -> Path:
    override = os.environ.get('TOFUDB_BENCH_BIN', '').strip() or os.environ.get(
        'TOFUDB_DIFFERENTIAL_BIN', '').strip()
    if override:
        binary = Path(override)
        if binary.is_file() and os.access(binary, os.X_OK):
            return binary
        raise RuntimeError(f'TOFUDB_BENCH_BIN is not executable: {override}')
    manifest = _PROJECT_ROOT / 'packages/tofu-db/Cargo.toml'
    cargo, env = _discover_cargo()
    if cargo is not None:
        target = cargo_target_directory(_PROJECT_ROOT, 'target-bench')
        env['CARGO_TARGET_DIR'] = str(target)
        from lib.project_mod.process_group import retire_process_group

        # cargo forks rustc, cc and the linker. subprocess.run kills only cargo
        # on a timeout or an exception raised into the wait (pytest-timeout),
        # leaving the toolchain running under PID 1; retire the whole session.
        process = subprocess.Popen(
            [str(cargo), 'build', '--manifest-path', str(manifest)],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            env=env, start_new_session=True,
        )
        try:
            process.communicate(timeout=_CARGO_BUILD_TIMEOUT_SECONDS)
        except subprocess.TimeoutExpired:
            pass
        finally:
            try:
                retire_process_group(
                    process.pid, wait_leader=lambda seconds: process.wait(timeout=seconds))
            finally:
                process.stdout.close()
                process.stderr.close()
        built = target / 'debug/tofu-db'
        if process.returncode == 0 and built.is_file():
            return built
    for candidate in (
        cargo_target_directory(_PROJECT_ROOT, 'target-bench') / 'debug/tofu-db',
        cargo_target_directory(_PROJECT_ROOT, 'target-differential') / 'debug/tofu-db',
        _PROJECT_ROOT / 'packages/tofu-db/target/debug/tofu-db',
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    raise RuntimeError(
        'no tofu-db binary available (set TOFUDB_BENCH_BIN or install cargo)')


class TofuDbAuthority:
    """One fresh-authority ``tofu-db serve`` rooted at a chosen directory."""

    kind = 'tofudb'

    def __init__(self, root: Path):
        self.data_dir = root / 'tofudb-data'
        self.data_dir.mkdir(parents=True, exist_ok=True)
        search_parent = root / 'tofudb-search-parent'
        search_parent.mkdir(parents=True, exist_ok=True)
        # The daemon initializes a missing projection authority; an existing
        # empty directory is treated as invalid/corrupt.
        self._search_projection_dir = search_parent / 'projection'
        self._process: subprocess.Popen | None = None
        self.readiness: dict[str, Any] = {}
        self._port = 0
        binary = _resolve_tofudb_binary()
        self.binary = str(binary)
        subprocess.run(
            [str(binary), 'init', '--data-dir', str(self.data_dir)],
            check=True, capture_output=True, text=True, timeout=300,
        )
        env = dict(os.environ)
        env['TOFU_STORAGE_TOKEN'] = _TEST_SECRET.decode('ascii')
        self._process = subprocess.Popen(
            [
                str(binary), 'serve',
                '--data-dir', str(self.data_dir),
                '--owner-id', str(_OWNER_ID),
                '--tenant-id', str(_TENANT_ID),
                '--search-projection-dir', str(self._search_projection_dir),
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=env,
            text=True,
        )
        readiness_line = self._process.stdout.readline().strip()
        if not readiness_line:
            raise RuntimeError('tofu-db serve exited before readiness')
        self.readiness = json.loads(readiness_line)
        self._port = int(self.readiness['port'])

    @property
    def pid(self) -> int:
        assert self._process is not None
        return self._process.pid

    @property
    def dirt_root(self) -> Path:
        return self.data_dir

    def driver_factory(self) -> Callable[[], Any]:
        return lambda: TofuDbDriver('127.0.0.1', self._port)

    def witness(self) -> dict[str, Any]:
        return {
            'binary': self.binary,
            'readiness': self.readiness,
        }

    def stop(self) -> None:
        if self._process is None:
            return
        if self._process.stdin:
            self._process.stdin.close()  # EOF is the supervised shutdown signal
        try:
            self._process.wait(timeout=60)
        except subprocess.TimeoutExpired:
            self._process.kill()
            self._process.wait(timeout=10)
        self._process = None


class LegacyAuthority:
    """One real SQLite-backed Sidecar rooted at a chosen directory."""

    kind = 'legacy_sqlite_sidecar'

    def __init__(self, root: Path):
        from lib.storage import StorageRuntime, StorageSupervisor
        from lib.storage.service import install_runtime_for_test

        self._root = root / 'legacy-sidecar' / uuid.uuid4().hex[:8]
        self._root.mkdir(parents=True, exist_ok=True)
        self._runtime = StorageRuntime(
            StorageSupervisor(
                project_root=self._root, backend='sqlite', startup_timeout=120),
            auto_restart=False,
        )
        self._install = install_runtime_for_test
        self._install(self._runtime)
        self._runtime.start()

    @property
    def pid(self) -> int | None:
        status = self._runtime.status()
        pid = status.get('pid')
        return int(pid) if pid else None

    @property
    def dirt_root(self) -> Path:
        return self._root

    def driver_factory(self) -> Callable[[], Any]:
        return LegacyDriver

    def witness(self) -> dict[str, Any]:
        status = dict(self._runtime.status())
        status.pop('token', None)
        return {'backend': 'sqlite', 'status': status}

    def stop(self) -> None:
        try:
            self._runtime.stop()
        except Exception:  # noqa: BLE001 - teardown must not mask results
            pass
        self._install(None)


# ── Measurement helpers ──────────────────────────────────────────────────
@dataclass
class CellResult:
    name: str
    workload: str
    authority: str
    mount: str
    params: dict[str, Any]
    measured_ops: int = 0
    warmup_ops: int = 0
    wall_s: float = 0.0
    latencies_ms: list[float] = field(default_factory=list)
    errors: dict[str, int] = field(default_factory=dict)
    error_samples: list[dict[str, str]] = field(default_factory=list)
    rss_bytes: dict[str, int | None] = field(default_factory=dict)
    fd_count_max: int | None = None
    data_bytes_end: int | None = None
    notes: list[str] = field(default_factory=list)

    def to_json(self) -> dict[str, Any]:
        return _call_rust('cell_to_json', {
            'name': self.name, 'workload': self.workload, 'authority': self.authority,
            'mount': self.mount, 'params': self.params, 'warmup_ops': self.warmup_ops,
            'measured_ops': self.measured_ops, 'wall_s': self.wall_s,
            'latencies_ms': self.latencies_ms, 'errors': self.errors,
            'error_samples': self.error_samples, 'rss_bytes': self.rss_bytes,
            'fd_count_max': self.fd_count_max, 'data_bytes_end': self.data_bytes_end,
            'notes': self.notes,
        })


def _record_error(cell: CellResult, outcome: Outcome) -> None:
    code = outcome.error_code or 'unknown'
    cell.errors[code] = cell.errors.get(code, 0) + 1
    if len(cell.error_samples) < 3 and outcome.error_message:
        cell.error_samples.append(
            {'code': code, 'message': outcome.error_message[:200]})


class _Sampler:
    """Background RSS/fd sampler for one authority process."""

    def __init__(self, pid: int | None, interval_s: float = 0.25):
        self._pid = pid
        self._interval = interval_s
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None
        self.rss_samples: list[int] = []
        self.fd_samples: list[int] = []

    def __enter__(self) -> '_Sampler':
        if self._pid is not None:
            self._thread = threading.Thread(target=self._run, daemon=True)
            self._thread.start()
        return self

    def _run(self) -> None:
        while not self._stop.is_set():
            rss = _proc_rss_bytes(self._pid)
            if rss is not None:
                self.rss_samples.append(rss)
            fds = _proc_fd_count(self._pid)
            if fds is not None:
                self.fd_samples.append(fds)
            self._stop.wait(self._interval)

    def __exit__(self, *exc: object) -> None:
        self._stop.set()
        if self._thread is not None:
            self._thread.join(timeout=5)


def run_cell(
    name: str,
    workload: str,
    authority: Any,
    mount: str,
    params: dict[str, Any],
    body: Callable[[CellResult, Callable[[], Any]], None],
    *,
    sample: bool = True,
) -> CellResult:
    """Run one measured cell against one authority and collect witnesses."""
    cell = CellResult(
        name=name, workload=workload, authority=authority.kind,
        mount=mount, params=params,
    )
    pid = authority.pid
    rss_start = _proc_rss_bytes(pid) if pid else None
    with _Sampler(pid) as sampler:
        body(cell, authority.driver_factory())
    rss_end = _proc_rss_bytes(pid) if pid else None
    res = _call_rust('summarize_cell_resources', {
        'sample': sample, 'rss_start': rss_start, 'rss_end': rss_end,
        'rss_samples': sampler.rss_samples, 'fd_samples': sampler.fd_samples,
    })
    cell.rss_bytes, cell.fd_count_max = res['rss_bytes'], res['fd_count_max']
    cell.data_bytes_end = _dir_bytes(authority.dirt_root)
    return cell


def measure_sequential(
    cell: CellResult,
    driver: Any,
    operations: list[tuple[str, dict[str, Any], str | None]],
    warmup: int,
) -> None:
    """Measure one-op-at-a-time latency over a prebuilt operation list."""
    latencies: list[float] = []
    measured = 0
    for index, (operation, payload, command_id) in enumerate(operations):
        started = time.perf_counter()
        outcome = driver.execute(operation, payload, command_id)
        elapsed_ms = (time.perf_counter() - started) * 1000.0
        if not outcome.ok:
            _record_error(cell, outcome)
            continue
        if index < warmup:
            cell.warmup_ops += 1
            continue
        measured += 1
        if len(latencies) < _MAX_LATENCY_SAMPLES:
            latencies.append(elapsed_ms)
    cell.latencies_ms = latencies
    cell.measured_ops = measured


def measure_concurrent(
    cell: CellResult,
    driver_factory: Callable[[], Any],
    per_thread: Callable[[Any, int, int], int],
    writers: int,
    ops_per_writer: int,
    warmup_per_writer: int,
) -> None:
    """Measure aggregate throughput of ``writers`` concurrent worker threads.

    ``per_thread(driver, writer_index, ops_per_writer)`` returns the number of
    successful measured ops; errors are reported through ``cell.errors`` via
    the closure.  Wall time spans the join of all workers, so ops/s is true
    aggregate throughput (the group-commit observable).
    """
    lock = threading.Lock()
    latencies: list[float] = []

    def worker(writer_index: int) -> int:
        driver = driver_factory()
        local_lat: list[float] = []
        try:
            for op_index in range(ops_per_writer + warmup_per_writer):
                started = time.perf_counter()
                outcome = per_thread(driver, writer_index, op_index)
                elapsed_ms = (time.perf_counter() - started) * 1000.0
                if isinstance(outcome, Outcome):
                    if not outcome.ok:
                        with lock:
                            _record_error(cell, outcome)
                        continue
                if op_index >= warmup_per_writer:
                    local_lat.append(elapsed_ms)
            return len(local_lat)
        finally:
            driver.close()
            with lock:
                if len(latencies) < _MAX_LATENCY_SAMPLES:
                    take = min(
                        len(local_lat), _MAX_LATENCY_SAMPLES - len(latencies))
                    latencies.extend(local_lat[:take])
                cell.warmup_ops += warmup_per_writer

    started = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=writers) as pool:
        futures = [pool.submit(worker, index) for index in range(writers)]
        cell.measured_ops = sum(future.result() for future in futures)
    cell.wall_s = time.perf_counter() - started
    cell.latencies_ms = latencies


# ── Payload builders (identical semantic operations on both authorities) ──
def _turn_append_payload(
    conv: str, turn: str, ordinal: int, content: str,
) -> dict[str, Any]:
    payload = _call_rust('turn_append_payload', {
        'conv': conv, 'turn': turn, 'ordinal': ordinal, 'content': '',
    })
    payload['projection']['content'] = content
    return payload


def _conversation_create_payload(conv: str, ordinal: int) -> dict[str, Any]:
    return _call_rust('conversation_create_payload', {'conv': conv, 'ordinal': ordinal})


def _event_append_payload(task: str, sequence: int, text: str) -> dict[str, Any]:
    return _call_rust('event_append_payload', {'task': task, 'sequence': sequence, 'text': text})


# ── Workloads ────────────────────────────────────────────────────────────
def workload_turn_ingest(
    cell: CellResult, driver_factory: Callable[[], Any],
    *, size_label: str, content_bytes: int, writers: int, ops_per_writer: int,
    warmup_per_writer: int, seed_label: str,
) -> None:
    """1. turn.append_settled — the hot write path of every agent run."""
    content = sized_content(f'turn:{size_label}', content_bytes)
    run_id = f'{seed_label}-{uuid.uuid4().hex[:6]}'
    if writers == 1:
        conv = f'bench-turn-{size_label}-seq-{run_id}'
        operations = [
            (
                'turn.append_settled',
                _turn_append_payload(conv, f'{conv}_t{index}', index, content),
                f'bench-turn-{size_label}-{run_id}-{index}',
            )
            for index in range(ops_per_writer + warmup_per_writer)
        ]
        measure_sequential(
            cell, driver_factory(), operations, warmup_per_writer)
        cell.wall_s = sum(cell.latencies_ms) / 1000.0
        return

    convs = [
        f'bench-turn-{size_label}-w{writer}-{run_id}'
        for writer in range(writers)
    ]

    def per_thread(driver: Any, writer: int, op_index: int) -> Outcome:
        conv = convs[writer]
        return driver.execute(
            'turn.append_settled',
            _turn_append_payload(
                conv, f'{conv}_t{op_index}', op_index, content),
            f'bench-turn-{size_label}-{run_id}-w{writer}-{op_index}',
        )

    measure_concurrent(
        cell, driver_factory, per_thread, writers, ops_per_writer,
        warmup_per_writer,
    )


def workload_turn_size_ceiling_probe(
    cell: CellResult, driver_factory: Callable[[], Any],
    *, probe_sizes: list[int], seed_label: str,
) -> None:
    """1b. Evidence probe: where does one large turn stop being accepted?

    Rejections here are the OBSERVATION, not harness errors: each probe
    size's outcome code is recorded under params.  Both authorities are
    probed with byte-identical documents.
    """
    driver = driver_factory()
    for size in probe_sizes:
        conv = f'bench-probe-{size}-{seed_label}-{uuid.uuid4().hex[:6]}'
        content = sized_content(f'probe:{size}', size)
        started = time.perf_counter()
        outcome = driver.execute(
            'turn.append_settled',
            _turn_append_payload(conv, f'{conv}_t0', 0, content),
            f'bench-probe-{size}-{seed_label}')
        elapsed_ms = (time.perf_counter() - started) * 1000.0
        cell.params[f'probe_{size}_bytes'] = (
            'ok' if outcome.ok else f'rejected:{outcome.error_code}')
        cell.measured_ops += 1
        cell.latencies_ms.append(elapsed_ms)
    cell.wall_s = sum(cell.latencies_ms) / 1000.0
    cell.notes.append(
        'observed outcomes measure complete request demand; shared receipts and '
        'IR literals have no private byte quotas, while remaining domain and '
        'physical storage-format checks stay distinct')


def workload_event_append_single(
    cell: CellResult, driver_factory: Callable[[], Any],
    *, ops: int, warmup: int, seed_label: str,
) -> None:
    """2a. event.append single — per-token streaming hot path."""
    task = f'bench-event-{seed_label}-{uuid.uuid4().hex[:8]}'
    text = sized_content(f'event:{seed_label}', 64)
    operations = [
        (
            'event.append',
            _event_append_payload(task, index, text),
            f'bench-event-single-{seed_label}-{index}',
        )
        for index in range(ops + warmup)
    ]
    measure_sequential(cell, driver_factory(), operations, warmup)
    cell.wall_s = sum(cell.latencies_ms) / 1000.0


def workload_event_append_batch(
    cell: CellResult, driver_factory: Callable[[], Any],
    *, batches: int, batch_size: int, warmup: int, seed_label: str,
) -> None:
    """2b. event.append_batch(N) — burst ingest of one agent step."""
    task = f'bench-event-batch-{seed_label}-{uuid.uuid4().hex[:8]}'
    text = sized_content(f'eventbatch:{seed_label}', 64)
    plan = _call_rust('build_event_batch_plan', {
        'task': task, 'batches': batches, 'batch_size': batch_size,
        'warmup': warmup, 'text': text, 'seed_label': seed_label,
    })
    measure_sequential(cell, driver_factory(), [tuple(op) for op in plan['operations']], warmup)
    cell.wall_s = sum(cell.latencies_ms) / 1000.0
    cell.params['events_written'] = plan['sequence']
    cell.params['events_per_s'] = _call_rust('compute_events_per_s', {
        'measured_ops': cell.measured_ops, 'batch_size': batch_size, 'wall_s': cell.wall_s,
    })


def workload_event_list_tail(
    cell: CellResult, driver_factory: Callable[[], Any],
    *, seed_events: int, scans: int, limit: int, warmup: int,
    seed_label: str,
) -> None:
    """2c. event.list tail scans over a pre-seeded stream."""
    task = f'bench-event-tail-{seed_label}-{uuid.uuid4().hex[:8]}'
    driver = driver_factory()
    text = sized_content(f'eventtail:{seed_label}', 64)
    for sequence in range(seed_events):
        outcome = driver.execute(
            'event.append', _event_append_payload(task, sequence, text),
            f'bench-tail-seed-{seed_label}-{sequence}')
        if not outcome.ok:
            _record_error(cell, outcome)
            return
    operations = [tuple(op) for op in _call_rust('build_event_tail_plan', {
        'task': task, 'seed_events': seed_events, 'scans': scans, 'limit': limit, 'warmup': warmup,
    })]
    measure_sequential(cell, driver, operations, warmup)
    cell.wall_s = sum(cell.latencies_ms) / 1000.0


def workload_queue_claim(
    cell: CellResult, driver_factory: Callable[[], Any],
    *, rounds: int, warmup: int, seed_label: str,
) -> None:
    """3a. queue enqueue + worker claim (dequeue) + finalize rounds."""
    conv = f'bench-queue-{seed_label}-{uuid.uuid4().hex[:8]}'
    driver = driver_factory()
    outcome = driver.execute(
        'conversation.create', _conversation_create_payload(conv, 0),
        f'bench-queue-conv-{seed_label}')
    if not outcome.ok:
        _record_error(cell, outcome)
        cell.notes.append('conversation.create seed failed; cell aborted')
        return
    latencies: list[float] = []
    for round_index in range(rounds + warmup):
        spec = _call_rust('build_queue_round_payloads', {
            'conv': conv, 'seed_label': seed_label, 'round_index': round_index})
        started = time.perf_counter()
        enqueue = driver.execute('queue.enqueue', spec['enqueue_payload'], spec['enqueue_cid'])
        if not enqueue.ok:
            _record_error(cell, enqueue)
            continue
        claim = driver.execute('queue.dequeue', spec['dequeue_payload'], spec['dequeue_cid'])
        if not claim.ok:
            _record_error(cell, claim)
            continue
        finalize = driver.execute('queue.finalize', spec['finalize_payload'], spec['finalize_cid'])
        elapsed_ms = (time.perf_counter() - started) * 1000.0
        if not finalize.ok:
            _record_error(cell, finalize)
            continue
        if round_index < warmup:
            cell.warmup_ops += 1
            continue
        cell.measured_ops += 1
        if len(latencies) < _MAX_LATENCY_SAMPLES:
            latencies.append(elapsed_ms)
    cell.latencies_ms = latencies
    cell.wall_s = sum(latencies) / 1000.0
    cell.notes.append('one op = enqueue + dequeue(claim) + finalize round')


def workload_worker_job_cycle(
    cell: CellResult, driver_factory: Callable[[], Any],
    *, rounds: int, warmup: int, seed_label: str,
) -> None:
    """3b. worker_job enqueue / claim_next / complete cycles."""
    namespace = f'benchwj{seed_label}{uuid.uuid4().hex[:6]}'
    driver = driver_factory()
    latencies: list[float] = []
    for round_index in range(rounds + warmup):
        spec = _call_rust('build_worker_job_round_payloads', {
            'namespace': namespace, 'seed_label': seed_label, 'round_index': round_index})
        started = time.perf_counter()
        enqueue = driver.execute('worker_job.enqueue', spec['enqueue_payload'], spec['enqueue_cid'])
        if not enqueue.ok:
            _record_error(cell, enqueue)
            continue
        claim = driver.execute('worker_job.claim_next', spec['claim_payload'], spec['claim_cid'])
        if not claim.ok:
            _record_error(cell, claim)
            continue
        complete_payload = dict(spec['complete_base'], fencing_token=(claim.value or {}).get('fencingToken', 1))
        complete = driver.execute('worker_job.complete', complete_payload, spec['complete_cid'])
        elapsed_ms = (time.perf_counter() - started) * 1000.0
        if not complete.ok:
            _record_error(cell, complete)
            continue
        if round_index < warmup:
            cell.warmup_ops += 1
            continue
        cell.measured_ops += 1
        if len(latencies) < _MAX_LATENCY_SAMPLES:
            latencies.append(elapsed_ms)
    cell.latencies_ms = latencies
    cell.wall_s = sum(latencies) / 1000.0
    cell.notes.append('one op = enqueue + claim_next + complete cycle')


def workload_task_results(
    cell: CellResult, driver_factory: Callable[[], Any],
    *, size_label: str, content_bytes: int, writes: int, warmup: int,
    seed_label: str,
) -> None:
    """4. task_results.checkpoint writes + terminal replay_get reads."""
    driver = driver_factory()
    content = sized_content(f'taskresult:{size_label}', content_bytes)
    latencies: list[float] = []
    keys: list[str] = []
    for write in range(writes + warmup):
        key = f'bench-tr-{seed_label}-{uuid.uuid4().hex[:8]}-{write}'
        started = time.perf_counter()
        outcome = driver.execute('task_results.checkpoint', {
            'key': key,
            'value': {
                'user_id': _OWNER_ID, 'task_id': key, 'status': 'completed',
                'content': content,
            },
            'expected_version': 0,
        }, f'bench-tr-put-{seed_label}-{size_label}-{write}')
        elapsed_ms = (time.perf_counter() - started) * 1000.0
        if not outcome.ok:
            _record_error(cell, outcome)
            continue
        keys.append(key)
        if write < warmup:
            cell.warmup_ops += 1
            continue
        cell.measured_ops += 1
        if len(latencies) < _MAX_LATENCY_SAMPLES:
            latencies.append(elapsed_ms)
    # terminal replay reads (include the heavy terminal payload)
    for key in keys[warmup:]:
        started = time.perf_counter()
        outcome = driver.execute('task_results.replay_get', {
            'key': key, 'user_id': _OWNER_ID,
            'include_terminal_payload': True,
        }, None)
        elapsed_ms = (time.perf_counter() - started) * 1000.0
        if not outcome.ok:
            _record_error(cell, outcome)
            continue
        cell.measured_ops += 1
        if len(latencies) < _MAX_LATENCY_SAMPLES:
            latencies.append(elapsed_ms)
    cell.latencies_ms = latencies
    cell.wall_s = sum(latencies) / 1000.0
    cell.notes.append(
        'measured ops mix checkpoint writes (first half) and '
        'replay_get terminal reads (second half)')


def workload_read_planes(
    cell: CellResult, driver_factory: Callable[[], Any],
    *, conversations: int, turns_per_conv: int, pages: int, warmup: int,
    seed_label: str,
) -> None:
    """5. conversation.list pages + turn.list_delta + credential.authenticate."""
    driver = driver_factory()
    prefix = f'bench-rp-{seed_label}-{uuid.uuid4().hex[:8]}'
    conv_ids: list[str] = []
    content = sized_content(f'readplane:{seed_label}', 256)
    for ordinal in range(conversations):
        conv = f'{prefix}_c{ordinal}'
        outcome = driver.execute(
            'conversation.create', _conversation_create_payload(conv, ordinal),
            f'bench-rp-conv-{seed_label}-{ordinal}')
        if not outcome.ok:
            _record_error(cell, outcome)
            return
        conv_ids.append(conv)
        for turn in range(turns_per_conv):
            outcome = driver.execute(
                'turn.append_settled',
                _turn_append_payload(conv, f'{conv}_t{turn}', turn, content),
                f'bench-rp-turn-{seed_label}-{ordinal}-{turn}')
            if not outcome.ok:
                _record_error(cell, outcome)
                return
    cred_spec = _call_rust('build_credential_payload', {'prefix': prefix, 'seed_label': seed_label})
    credential = driver.execute('credential.create', cred_spec['payload'], cred_spec['command_id'])
    if not credential.ok:
        _record_error(cell, credential)
        cell.notes.append('credential.create seed failed; auth cell skipped')

    latencies: dict[str, list[float]] = {
        'conversation.list': [], 'turn.list_delta': [], 'credential.authenticate': [],
    }
    read_ops = _call_rust('build_read_plane_plan', {
        'conv_ids': conv_ids, 'turns_per_conv': turns_per_conv, 'pages': pages, 'warmup': warmup,
        'secret_hash': cred_spec['secret_hash'], 'seed_label': seed_label, 'include_auth': credential.ok,
    })
    for operation, payload, command_id, index in read_ops:
        started = time.perf_counter()
        outcome = driver.execute(operation, payload, command_id)
        elapsed_ms = (time.perf_counter() - started) * 1000.0
        if not outcome.ok:
            _record_error(cell, outcome)
            continue
        if index < warmup:
            cell.warmup_ops += 1
            continue
        cell.measured_ops += 1
        samples = latencies[operation]
        if len(samples) < _MAX_LATENCY_SAMPLES:
            samples.append(elapsed_ms)

    summary = _call_rust('summarize_read_planes', {'latencies': latencies})
    cell.params.update(summary['params'])
    cell.latencies_ms = summary['latencies_ms']
    cell.wall_s = summary['wall_s']
    cell.notes.append(summary['note'])


def workload_group_commit(
    cell: CellResult, driver_factory: Callable[[], Any],
    *, writers: int, ops_per_writer: int, warmup_per_writer: int,
    seed_label: str,
) -> None:
    """6. Group-commit scaling: concurrent event.append writers."""
    text = sized_content(f'groupcommit:{seed_label}', 64)

    def per_thread(driver: Any, writer: int, op_index: int) -> Outcome:
        task = f'bench-gc-{seed_label}-w{writer}'
        return driver.execute(
            'event.append', _event_append_payload(task, op_index, text),
            f'bench-gc-{seed_label}-w{writer}-{op_index}',
        )

    measure_concurrent(
        cell, driver_factory, per_thread, writers, ops_per_writer,
        warmup_per_writer,
    )


def workload_footprint(
    cell: CellResult, driver_factory: Callable[[], Any],
    *, duration_s: float, writers: int, seed_label: str,
) -> None:
    """7. Sustained mixed load; RSS/fd/dirt witnesses come from run_cell."""
    content = sized_content(f'footprint:{seed_label}', KIB)
    stop_at = time.monotonic() + duration_s
    counters = [0] * writers
    lock = threading.Lock()

    def worker(writer: int) -> None:
        driver = driver_factory()
        conv = f'bench-fp-{seed_label}-w{writer}-{uuid.uuid4().hex[:6]}'
        task = f'bench-fp-ev-{seed_label}-w{writer}'
        try:
            while time.monotonic() < stop_at:
                index = counters[writer]
                outcome = driver.execute(
                    'turn.append_settled',
                    _turn_append_payload(
                        conv, f'{conv}_t{index}', index, content),
                    f'bench-fp-turn-{seed_label}-w{writer}-{index}')
                if not outcome.ok:
                    with lock:
                        _record_error(cell, outcome)
                    return
                outcome = driver.execute(
                    'event.append',
                    _event_append_payload(task, index, 'x' * 32),
                    f'bench-fp-ev-{seed_label}-w{writer}-{index}')
                if not outcome.ok:
                    with lock:
                        _record_error(cell, outcome)
                    return
                counters[writer] += 1
                with lock:
                    cell.measured_ops += 2
        finally:
            driver.close()

    started = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=writers) as pool:
        futures = [pool.submit(worker, index) for index in range(writers)]
        for future in futures:
            future.result()
    cell.wall_s = time.perf_counter() - started
    cell.notes.append(
        'sustained turn.append_settled(1KiB) + event.append mixed load; '
        'rss_bytes/fd_count_max/data_bytes_end are the cell output')


# ── Suite definition ─────────────────────────────────────────────────────
_WORKLOAD_DISPATCH: dict[str, Callable[..., None]] = {
    'workload_turn_ingest': workload_turn_ingest,
    'workload_turn_size_ceiling_probe': workload_turn_size_ceiling_probe,
    'workload_event_append_single': workload_event_append_single,
    'workload_event_append_batch': workload_event_append_batch,
    'workload_event_list_tail': workload_event_list_tail,
    'workload_queue_claim': workload_queue_claim,
    'workload_worker_job_cycle': workload_worker_job_cycle,
    'workload_task_results': workload_task_results,
    'workload_read_planes': workload_read_planes,
    'workload_group_commit': workload_group_commit,
    'workload_footprint': workload_footprint,
}


def _suite(profile: str) -> list[dict[str, Any]]:
    return [
        {'name': row['name'], 'workload': row['workload'],
         'fn': _WORKLOAD_DISPATCH[row['fn_name']], 'params': row['params']}
        for row in _call_rust('suite', {'profile': profile})
    ]


# ── Runner ───────────────────────────────────────────────────────────────
def _run_authority_cells(
    authority: Any,
    mount: str,
    plan: list[dict[str, Any]],
    seed: int,
    only: set[str] | None,
) -> list[dict[str, Any]]:
    results: list[dict[str, Any]] = []
    for spec in plan:
        if only and spec['workload'] not in only and spec['name'] not in only:
            continue
        params = dict(spec['params'])
        params['seed_label'] = f'{seed}-{mount}'

        def body(cell: CellResult, factory: Callable[[], Any],
                 _spec: dict[str, Any] = spec, _params: dict[str, Any] = params,
                 ) -> None:
            _spec['fn'](cell, factory, **_params)

        recorded = dict(params)
        recorded.pop('seed_label', None)
        cell = run_cell(spec['name'], spec['workload'], authority, mount, recorded, body)
        cell_json = cell.to_json()
        results.append(cell_json)
        print(_call_rust('format_cell_progress', {
            'authority_kind': authority.kind, 'mount': mount, 'cell_json': cell_json,
        }), flush=True)
    return results


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--profile', choices=('smoke', 'full'),
                        default='smoke')
    parser.add_argument('--mount', choices=('native', 'fuse', 'both'),
                        default='native')
    parser.add_argument(
        '--fuse-root', default=None,
        help='directory for FUSE-resident authorities '
             '(default: a temp dir under the repository worktree)')
    parser.add_argument('--seed', type=int, default=_DEFAULT_SEED)
    parser.add_argument('--output', default=None)
    parser.add_argument('--workload', action='append', default=None,
                        help='restrict to a workload/cell name (repeatable)')
    parser.add_argument('--keep-data', action='store_true')
    parser.add_argument('--authority', choices=('tofudb', 'legacy', 'both'),
                        default='both')
    args = parser.parse_args(argv)

    mounts = ['native', 'fuse'] if args.mount == 'both' else [args.mount]
    only = set(args.workload) if args.workload else None
    plan = _suite(args.profile)

    report: dict[str, Any] = _call_rust('build_report_skeleton', {
        'seed': args.seed, 'profile': args.profile,
        'started_at': time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime()),
        'git_commit': _git_commit(), 'python': platform.python_version(),
        'platform': platform.platform(), 'cpu_count': os.cpu_count(),
        'memory_total_bytes': _memory_total_bytes(),
    })

    for mount in mounts:
        if mount == 'native':
            root = Path(tempfile.mkdtemp(prefix='tofudb-bench-native-'))
        else:
            fuse_base = (
                Path(args.fuse_root) if args.fuse_root else _PROJECT_ROOT)
            root = Path(tempfile.mkdtemp(
                prefix='tofudb-bench-fuse-', dir=fuse_base))
        report['environment']['mounts'][mount] = {
            'path': str(root),
            'fstype': _mount_type(root),
        }
        print(f'== mount={mount} root={root} '
              f'fstype={report["environment"]["mounts"][mount]["fstype"]}',
              flush=True)
        try:
            authorities: list[Any] = []
            if args.authority in ('tofudb', 'both'):
                authorities.append(TofuDbAuthority(root))
            if args.authority in ('legacy', 'both'):
                authorities.append(LegacyAuthority(root))
            for authority in authorities:
                if authority.kind == 'tofudb':
                    report['environment']['tofudb'] = authority.witness()
                else:
                    report['environment'].setdefault(
                        'legacy', authority.witness())
                print(f'-- authority={authority.kind} pid={authority.pid}',
                      flush=True)
                try:
                    report['cells'].extend(_run_authority_cells(
                        authority, mount, plan, args.seed, only))
                finally:
                    authority.stop()
        finally:
            if not args.keep_data:
                shutil.rmtree(root, ignore_errors=True)

    output = args.output
    if output is None:
        output = str(_PROJECT_ROOT / 'benchmarks' / (
            f'tofudb_bench_{args.profile}_'
            f'{time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())}.json'))
    output_path = Path(output)
    output_path.parent.mkdir(parents=True, exist_ok=True)
    output_path.write_text(json.dumps(report, indent=2) + '\n')
    print(f'wrote {output_path} ({len(report["cells"])} cells)', flush=True)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
