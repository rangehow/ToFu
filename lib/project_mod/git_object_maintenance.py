"""Supervised Git object maintenance for one repository, and when it is due (pure-Rust Git engine)."""
from __future__ import annotations

import os
import subprocess
import threading
import time
from pathlib import Path

from lib.git_checkpoint_policy import git_policy_environment
from lib.git_runtime import git_executable
from lib.log import get_logger
from lib.project_mod import _rust_bridge
from lib.tools.process_environment import inherited_child_environment
from lib.project_mod.workspace_lease import (
    WorkspaceBusyError, workspace_git_metadata_lease, workspace_lease_fds,
)

logger = get_logger(__name__)

MINIMUM_EXPIRE_DAYS = 1
LEASE_BUSY_EXIT = 3
RECORD_NAME = 'tofu-maintenance.json'
_GIT_DEFAULTS = {'gc.auto': 6700, 'gc.autoPackLimit': 50}
_RUNNING: set[str] = set()
_RUNNING_GUARD = threading.Lock()


class MaintenanceError(RuntimeError):
    """A Git step failed; later steps did not run."""


def _git(repo: Path, *args: str) -> subprocess.CompletedProcess[str]:
    process = subprocess.run(
        [git_executable(), '-C', str(repo), *args], env=git_policy_environment(),
        text=True, capture_output=True, check=False, pass_fds=workspace_lease_fds())
    if process.returncode:
        detail = (process.stderr or process.stdout).strip()[-2000:]
        raise MaintenanceError(f'git {" ".join(args)} exited {process.returncode}: {detail}')
    return process


def _object_counts(repo: Path) -> dict[str, int]:
    return _rust_bridge.call('gom_parse_object_counts', {'stdout': _git(repo, 'count-objects', '-v').stdout})


def _report_counts(label: str, counts: dict[str, int], emit=print) -> None:
    emit(_rust_bridge.call('gom_format_counts', {'label': label, 'counts': counts}))


def _shallow(repo: Path) -> bool:
    return _git(repo, 'rev-parse', '--is-shallow-repository').stdout.strip() == 'true'


def _remove_unused_commit_graph(common: Path) -> list[str]:
    return _rust_bridge.call('gom_remove_unused_commit_graph', {'common_dir': str(common)})


def _report(repo: Path, expiry: str) -> None:
    try:
        lines = _rust_bridge.call('w14e_gom_report', {
            'git_bin': git_executable(), 'repo': str(repo),
            'expiry': expiry, 'env': git_policy_environment(),
        })
    except RuntimeError as error:
        raise MaintenanceError(str(error)) from error
    for line in lines:
        print(line)


def _apply(repo: Path, common: Path, expiry: str, *, fsck: bool, emit=print) -> dict[str, int]:
    try:
        res = _rust_bridge.call('w14e_gom_apply', {
            'git_bin': git_executable(), 'repo': str(repo), 'common': str(common),
            'expiry': expiry, 'fsck': bool(fsck), 'env': git_policy_environment(),
        })
    except RuntimeError as error:
        raise MaintenanceError(str(error)) from error
    for line in res['lines']:
        emit(line)
    return res['after']


def _git_threshold(repo: Path, name: str) -> int:
    return int(_rust_bridge.call('w14e_gom_threshold', {
        'git_bin': git_executable(), 'repo': str(repo), 'name': name,
        'default': _GIT_DEFAULTS[name], 'env': inherited_child_environment(),
    }))


def read_record(common: Path) -> dict | None:
    return _rust_bridge.call('gom_read_record', {'common_dir': str(common)})


def record_pass(common: Path, after: dict[str, int], expire_days: int, *,
                now: float | None = None) -> None:
    _rust_bridge.call('gom_record_pass', {
        'common_dir': str(common), 'after': after, 'expire_days': int(expire_days),
        'now_s': float(time.time() if now is None else now), 'pid': os.getpid(),
    })


def due_reason(counts: dict[str, int], record: dict | None, *, loose_limit: int,
               pack_limit: int, now: float) -> str:
    return _rust_bridge.call('gom_due_reason', {
        'counts': counts, 'record': record, 'loose_limit': int(loose_limit),
        'pack_limit': int(pack_limit), 'now_s': float(now),
        'min_expire_days': MINIMUM_EXPIRE_DAYS,
    })


def run_when_due(root: Path, *, expire_days: int = MINIMUM_EXPIRE_DAYS) -> bool:
    try:
        common = Path(root, _git(Path(root), 'rev-parse', '--git-common-dir').stdout.strip()).resolve()
    except (MaintenanceError, OSError):
        return False
    key = str(common)
    with _RUNNING_GUARD:
        if key in _RUNNING:
            return False
        _RUNNING.add(key)

    def run() -> None:
        try:
            repo = Path(root)
            reason = due_reason(_object_counts(repo), read_record(common),
                                loose_limit=_git_threshold(repo, 'gc.auto'),
                                pack_limit=_git_threshold(repo, 'gc.autoPackLimit'),
                                now=time.time())
            if not reason or (common / 'gc.pid').exists():
                return
            logger.info('[GitMaintenance] %s: pass due (%s)', repo, reason)
            with workspace_git_metadata_lease(str(repo), timeout=0.0):
                after = _apply(repo, common, f'{expire_days}.days.ago', fsck=False,
                               emit=lambda line: logger.info('[GitMaintenance] %s', line))
            record_pass(common, after, expire_days)
        except WorkspaceBusyError:
            logger.info('[GitMaintenance] %s: metadata lease busy; the next event decides again', root)
        except Exception as error:
            logger.warning('[GitMaintenance] pass over %s failed: %s', root, error)
        finally:
            with _RUNNING_GUARD:
                _RUNNING.discard(key)

    threading.Thread(target=run, name=f'tofu-git-maintenance-{common.parent.name}', daemon=True).start()
    return True
