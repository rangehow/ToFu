"""Out-of-band headless repair sessions."""
from __future__ import annotations

from dataclasses import dataclass
import fcntl
import functools
import os
from pathlib import Path
import signal
import subprocess
import time
from typing import Any, Callable

from serverctl_pkg import oob_relay
from serverctl_pkg._rust_bridge import call as _rust_call
from serverctl_pkg.oob_runtime import routing_envelope  # noqa: F401

SANDBOX_PREFIX = ('unshare', '--map-root-user', '--net', '--pid', '--kill-child')


@dataclass(frozen=True)
class RepairConfig:
    enabled: bool = False
    harness: tuple[str, ...] = ()
    branch_base: str = ''
    runner: Callable = None
    model: str = ''

    @classmethod
    def from_mapping(cls, raw: dict[str, Any], *, relay_socket: Path | None = None) -> RepairConfig:
        harness = raw.get('harness') or ()
        runner = (direct_runner if raw.get('runner') == 'direct'
                  else functools.partial(sandboxed_runner, relay_socket=relay_socket) if relay_socket is not None else sandboxed_runner)
        return cls(raw.get('enabled') is True and bool(harness), tuple(harness),
                   str(raw.get('branchBase') or ''), runner, str(raw.get('model') or ''))


minimal_env = lambda sd, ws: _rust_call('serverctl_oob_repair_minimal_env', {'session_dir': str(sd), 'workspace': str(ws), 'defpath': os.defpath})
sandbox_argv = lambda argv, *, relay_socket=None: list(_rust_call('serverctl_oob_repair_sandbox_argv', {'argv': list(oob_relay.bridge_argv(relay_socket, argv) if relay_socket is not None else argv)}))
_alive_group = lambda pid: bool(_rust_call('serverctl_oob_repair_alive_group', {'pid': int(pid)}))
_write = lambda p, rec: _rust_call('serverctl_oob_repair_write_json', {'path': str(p), 'record': rec}, sanitize=True)
build_prompt = lambda key, detail, ws, out: str(_rust_call('serverctl_oob_repair_build_prompt', {'key': key, 'detail': detail, 'workspace': str(ws), 'output': str(out)}, sanitize=True))


def _spawn_group(argv: list[str], *, env: dict[str, str], cwd: Path, stdout: Path) -> subprocess.Popen:
    with stdout.open('ab') as s:
        return subprocess.Popen(argv, env=env, cwd=str(cwd), stdin=subprocess.DEVNULL, stdout=s, stderr=subprocess.STDOUT, close_fds=True, start_new_session=True)


sandboxed_runner = lambda argv, *, env, cwd, stdout, relay_socket=None: _spawn_group(sandbox_argv(argv, relay_socket=relay_socket), env=env, cwd=cwd, stdout=stdout)
direct_runner = lambda argv, *, env, cwd, stdout: _spawn_group(argv, env=env, cwd=cwd, stdout=stdout)


def _signal_group(pid: int, number: int) -> bool:
    if not _alive_group(pid):
        return False
    os.killpg(pid, number)
    return True


class Repairs:
    def __init__(self, config: RepairConfig, state_dir: Path, tofu_root: Path, *,
                 workspace: Callable[[str], Path] | None = None, runner: Callable | None = None,
                 owner_lock: Path | None = None, clock: Callable[[], float] = time.time):
        self.config, self.root = config, state_dir / 'repair'
        self.handoff, self.tofu_root, self.owner_lock, self.clock = tofu_root / 'logs/self-repair', tofu_root, owner_lock, clock
        self.runner = runner or config.runner or sandboxed_runner
        self._workspace = workspace or (lambda key: default_workspace(tofu_root, key))
        self._sessions: dict[str, dict[str, Any]] = {}
        self._processes: dict[str, subprocess.Popen] = {}
        self.refusals: dict[str, str] = {}

    def _owner_active(self) -> bool:
        if self.owner_lock is None:
            return False
        try:
            with self.owner_lock.open('a') as h:
                try:
                    fcntl.flock(h.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                except BlockingIOError:
                    return True
        except OSError:
            pass
        return False

    pending_escalations = lambda self: self.escalations(unclaimed_only=True)
    escalations = lambda self, *, unclaimed_only=False: list(_rust_call('serverctl_oob_repair_escalations', {
        'root': str(self.root), 'handoff': str(self.handoff), 'now': float(self.clock()), 'unclaimed_only': bool(unclaimed_only)}))
    running = lambda self: {k: r for k, r in self._sessions.items() if r.get('status') == 'running'}

    def _record(self, key: str, *, status: str) -> dict[str, Any]:
        rec = _rust_call('serverctl_oob_repair_read_session', {'directory': str(self.root / key), 'key': key, 'status': status})
        self._sessions[key] = rec
        return rec

    def start(self, key: str, detail: dict[str, Any]) -> dict[str, Any] | None:
        if not self.config.enabled or not _rust_call('serverctl_oob_repair_valid_key', {'key': key}):
            return None
        if (existing := self._sessions.get(key)) is not None:
            return existing
        if (self.root / key / 'outcome.json').exists():
            return self._record(key, status='finished')
        if (self.root / key / 'claim.json').exists() or (self.handoff / f'oob-{key}.claim').exists():
            return self._record(key, status='running')
        if ref := _rust_call('serverctl_oob_repair_lease_until', {'handoff': str(self.handoff), 'key': key, 'now': float(self.clock())})['refusal']:
            self.refusals[key] = ref
            return None
        if self._owner_active():
            self.refusals[key] = "the owner's storage_recover.sh run holds its lock"
            return None
        claimed = _rust_call('serverctl_oob_repair_claim', {'root': str(self.root), 'handoff': str(self.handoff), 'key': key, 'now': float(self.clock()), 'detail': detail}, sanitize=True)
        if claimed is None:
            return self._record(key, status='running')
        directory, workspace = Path(claimed), self._workspace(key)
        prep = _rust_call('serverctl_oob_repair_prepare_session', {
            'directory': claimed, 'key': key, 'detail': detail, 'workspace': str(workspace),
            'harness': list(self.config.harness), 'model': self.config.model, 'defpath': os.defpath}, sanitize=True)
        try:
            child = self.runner(prep['argv'], env=prep['env'], cwd=workspace, stdout=directory / 'harness.out')
        except OSError as err:
            rec = {'key': key, 'directory': claimed, 'status': 'launch_failed', 'error': f'{type(err).__name__}: {err}', 'argv': prep['argv']}
            self._sessions[key] = rec
            _write(directory / 'outcome.json', {**rec, 'reason': 'the harness could not start'})
            return rec
        self._processes[key] = child
        rec = {'key': key, 'directory': claimed, 'pid': child.pid, 'status': 'running', 'workspace': str(workspace), 'startedAt': self.clock()}
        self._sessions[key] = rec
        _write(directory / 'session.json', rec)
        return rec

    def _finish(self, key: str, *, status: str, reason: str, exit_code: int | None = None) -> dict[str, Any]:
        rec = _rust_call('serverctl_oob_repair_finish_record', {
            'directory': str(self.root / key), 'record': self._sessions.get(key) or self._record(key, status=status),
            'status': status, 'reason': reason, 'finished_at': float(self.clock()), 'exit_code': exit_code}, sanitize=True)
        self._sessions[key] = rec
        self._processes.pop(key, None)
        return rec

    def poll(self, open_keys: set[str]) -> list[dict[str, Any]]:
        outcomes = []
        for key, rec in list(self._sessions.items()):
            if rec.get('status') != 'running':
                continue
            child = self._processes.get(key)
            exited = child.poll() if child is not None else None
            still_alive = (exited is None) if child is not None else _alive_group(rec['pid'])
            if still_alive:
                if key not in open_keys:
                    _signal_group(rec['pid'], signal.SIGTERM)
                    rec['closing'] = True
                continue
            if key not in open_keys:
                if rec.get('closing'):
                    _signal_group(rec['pid'], signal.SIGKILL)
                outcomes.append(self._finish(key, status='stopped', reason='incident closed'))
            else:
                outcomes.append(self._finish(key, status='finished', exit_code=exited, reason=f'harness exit {exited if exited is not None else "unknown"}'))
        return outcomes


def default_workspace(tofu_root: Path, key: str) -> Path:
    d = tofu_root / 'logs/self-repair/lanes' / key
    d.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run(['git', '-C', str(tofu_root), 'worktree', 'add', '--detach', str(d), 'HEAD'], check=True, capture_output=True, timeout=300)
    return d


__all__ = ['RepairConfig', 'Repairs', 'build_prompt', 'default_workspace', 'direct_runner', 'minimal_env', 'sandbox_argv', 'sandboxed_runner']
