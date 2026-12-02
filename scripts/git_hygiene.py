#!/usr/bin/env python3
"""Inventory and conservatively reclaim merged Git branches and worktree debris.

Thin CLI & Python facade backed by ``tofu-ops-tools`` (`scripts.git_hygiene.*`).
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from pathlib import Path
from typing import Any

_REPO_ROOT = Path(__file__).resolve().parents[1]
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))

from serverctl_pkg.local_placement import local_workspace_roots  # noqa: E402

FORMAT = 'tofu.git-hygiene/v1'
GIT_TIMEOUT_SECONDS = 900


class HygieneError(RuntimeError):
    """A precondition failed; nothing was changed by the failing step."""


def _call(op: str, payload: dict[str, Any]) -> Any:
    from tofu_db import _ops_rust_bridge

    try:
        return _ops_rust_bridge.call(f'scripts.git_hygiene.{op}', payload)
    except _ops_rust_bridge.RustRpcError as error:
        if error.error_type == 'HygieneError':
            raise HygieneError(error.message) from None
        raise


def _environment() -> dict[str, str]:
    env = {k: v for k, v in os.environ.items() if not k.upper().startswith('GIT_')}
    env.update(GIT_OPTIONAL_LOCKS='0', LC_ALL='C')
    return env


def _git(cwd, *args: str, stdin: str | None = None, check: bool = True) -> subprocess.CompletedProcess:
    res = subprocess.run(
        ['git', '-c', 'core.fsmonitor=false', '-c', 'core.quotePath=false', *args],
        cwd=str(cwd), input=stdin, env=_environment(), capture_output=True, text=True,
        encoding='utf-8', errors='surrogateescape', timeout=GIT_TIMEOUT_SECONDS, check=False)
    if check and res.returncode:
        raise HygieneError(f'git {" ".join(args[:2])} failed: {(res.stderr or res.stdout).strip()[:500]}')
    return res


def _repository(path: str) -> dict:
    raw = _call('repository', {'path': str(path)})
    return {'top': Path(raw['top']), 'common': Path(raw['common']),
            'head': raw['head'], 'currentBranch': raw['currentBranch']}


def _pool_roots(pool_dir: str | None, top: Path) -> list[str]:
    pool = Path(pool_dir).resolve() if pool_dir else top / 'data' / 'integration' / 'worktrees'
    return [str(p) for p in dict.fromkeys([pool, *local_workspace_roots(pool.parent.parent)])]


def inventory(repo: str, also_merged_into=(), pool_dir: str | None = None,
              include_worktrees: bool = False) -> dict:
    return _call('inventory', {
        'repo': str(repo), 'also_merged_into': list(also_merged_into),
        'pool_roots': _pool_roots(pool_dir, _repository(repo)['top']),
        'include_worktrees': bool(include_worktrees), 'caller_pid': os.getpid(),
    })


def apply(report: dict, also=()) -> dict:
    res = _call('apply', {
        'report': report, 'also': list(also), 'python_executable': sys.executable,
        'script_path': str(Path(__file__).resolve()), 'caller_pid': os.getpid(),
    })
    print(f'Restore manifest: {res["manifest"]}\nRestore command: {res["restoreCommand"]}', file=sys.stderr)
    return res


def restore(repo: str, manifest_path: str) -> dict:
    return _call('restore', {'repo': str(repo), 'manifest_path': str(manifest_path)})


def _failures(applied: dict) -> int:
    return sum(len(applied[k]['failed']) for k in ('branches', 'poolDirectories', 'worktrees'))


def main(argv: list[str] | None = None) -> int:
    p = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    p.add_argument('--repo', required=True, help='main worktree of the repository')
    p.add_argument('--also-merged-into', action='append', default=[], metavar='REV')
    p.add_argument('--pool-dir', help='integration worktree pool of the data root')
    p.add_argument('--apply', action='store_true', help='write restore manifest, then delete plan')
    p.add_argument('--remove-clean-worktrees', action='store_true')
    p.add_argument('--restore', metavar='MANIFEST', help='recreate what MANIFEST recorded')
    p.add_argument('--index-locks', action='store_true', help='only report index.lock census')
    p.add_argument('--json', action='store_true', help='print the full JSON report')
    args = p.parse_args(argv)
    try:
        if args.index_locks:
            res = _call('index_locks', {'repo': args.repo, 'caller_pid': os.getpid()})
            print(json.dumps(res['census'], indent=2) if args.json else res['rendered'])
            return 0
        if args.restore:
            result = restore(args.repo, args.restore)
            print(json.dumps(result, indent=2))
            return 1 if _failures(result) else 0
        report = inventory(args.repo, args.also_merged_into, args.pool_dir, args.remove_clean_worktrees)
        report['mode'] = 'apply' if args.apply else 'dry-run'
        if args.apply:
            report['applied'] = apply(report, report['alsoMergedInto'])
    except (HygieneError, OSError, ValueError, subprocess.TimeoutExpired) as error:
        print(json.dumps({'status': 'error', 'error': str(error)}))
        return 2
    print(json.dumps(report, indent=2) if args.json else _call('render', {'report': report}))
    return 1 if args.apply and _failures(report['applied']) else 0


if __name__ == '__main__':
    raise SystemExit(main())
