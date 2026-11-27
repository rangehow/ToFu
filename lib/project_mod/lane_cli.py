#!/usr/bin/env python3
"""Command-line front door for lanes (``python -m lib.project_mod.lane_cli``).

Responsibility
    Parse one lane command, apply the bound-Worker guard, and delegate to the
    single ``lib.project_mod.lanes`` owner. ``scripts/lane.py`` is a thin
    wrapper so the command spelling in AGENTS.md keeps working, but the
    runtime's detached spare preparation spawns THIS module directly: a CLI
    the opensource export drops must never own a live runtime dependency.

Entry points
    ``main(argv=None, *, cwd=None, environ=None) -> int``. Commands: ``new``,
    ``restore``, ``use``, ``release``, ``status``, ``save``, ``remove``, ``list``,
    ``prepare-spare``. When the command runs under a task command environment
    (``TOFU_CONV_ID``), ``new``/``restore``/``use`` also record the lane as that
    conversation's workspace; the task layer restores it on the next tool call.

Dependencies: standard library; ``lib.project_mod.lanes`` (lazily imported so
    ``--help`` costs no Git work).
Contract: docs/modules/project_integration.md, "Lanes".
"""
from __future__ import annotations

import argparse
import os
import sys
from pathlib import Path
from typing import Any, Mapping

_BOUND_COMMANDS = frozenset({'new', 'restore', 'save', 'use'})


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog='lane.py',
        description='Create, restore, save, list, remove and pre-warm lanes.')
    commands = parser.add_subparsers(dest='command', required=True)

    new = commands.add_parser('new', help='create a lane for one unit of work')
    new.add_argument('branch', help='new branch name')
    new.add_argument('--base', help='commit to branch from (default: trunk)')

    restore = commands.add_parser('restore', help='rebuild a lane checkout')
    restore.add_argument('branch', help='existing lane branch')

    use = commands.add_parser('use', help='bind this conversation to an existing lane')
    use.add_argument('target', help='lane branch or checkout path')

    commands.add_parser(
        'release', help='return this conversation to the shared checkout')
    commands.add_parser('status', help="show this conversation's bound lane")

    save = commands.add_parser('save', help='save uncommitted work at its WIP ref')
    save.add_argument('checkout', nargs='?', help='lane checkout (default: cwd)')

    remove = commands.add_parser('remove', help='remove a lane that holds no work')
    remove.add_argument('branch', help='lane branch to remove')

    commands.add_parser('list', help='show divergence and uncommitted files')
    commands.add_parser('prepare-spare', help='prepare the next lane checkout')
    return parser


def _format_lanes(rows: list[dict[str, Any]], bound: str = '') -> list[str]:
    if not rows:
        return ['no lanes']
    return [
        f"{'*' if bound and row['checkout'] == bound else ' '}"
        f"{row['branch']}  ahead={row['ahead']} behind={row['behind']} "
        f"uncommitted={row['uncommitted']} "
        f"saved={row['savedWork'] or '-'}  {row['checkout']}"
        for row in rows
    ]


def _conversation(environ: Mapping[str, str]) -> str:
    return str(environ.get('TOFU_CONV_ID') or environ.get('TOFU_CONVERSATION_ID') or '')


def _bind(cwd: Path, checkout: Path, branch: str,
          environ: Mapping[str, str], lanes: Any) -> Path | None:
    """Record CHECKOUT as this conversation's lane; no-op outside a task command."""
    conversation = _conversation(environ)
    if not conversation:
        return None
    from lib.project_mod import workspace_binding
    try:
        repo = lanes.repository(cwd)
        record = workspace_binding.write_binding(
            repo.top, conversation, checkout, branch)
        print(f'bound this conversation to {checkout}', file=sys.stderr)
        return record
    except Exception as error:  # a lane exists; binding is the recoverable part
        print(f'lane: could not bind this conversation to {checkout}: {error}',
              file=sys.stderr)
        return None


def _clear_path(cwd: Path, checkout: Path, lanes: Any, repo=None) -> int:
    """Drop older conversation records for a lane path before it is rebound."""
    from lib.project_mod import workspace_binding
    try:
        repository = repo or lanes.repository(cwd)
        return workspace_binding.clear_path_bindings(repository.top, checkout)
    except Exception:
        return 0


def _bound_root(cwd: Path, environ: Mapping[str, str], lanes: Any) -> str:
    conversation = _conversation(environ)
    if not conversation:
        return ''
    from lib.project_mod import workspace_binding
    try:
        repo = lanes.repository(cwd)
    except Exception:
        return ''
    binding = workspace_binding.read_binding(repo.top, conversation)
    return str(binding.root) if binding is not None else ''


def _dispatch(args: argparse.Namespace, cwd: Path, lanes: Any,
              environ: Mapping[str, str]) -> int:
    if args.command == 'new':
        # One invocation resolves its Repository once: creation and the next
        # spare preparation share that identity (docs/modules/project_integration.md).
        repo = lanes.repository(cwd)
        checkout, _recycled = lanes.create_lane(
            repo.top, args.branch, base=args.base, repo=repo)
        _clear_path(cwd, checkout, lanes, repo)
        _bind(cwd, checkout, args.branch, environ, lanes)
        lanes.ensure_next_spare(repo.top, repo=repo)
        print(checkout)
        return 0
    if args.command == 'restore':
        checkout, outcome = lanes.restore_lane(cwd, args.branch)
        _clear_path(cwd, checkout, lanes)
        _bind(cwd, checkout, args.branch, environ, lanes)
        lanes.ensure_next_spare(cwd)
        print(checkout)
        print(outcome)
        return 0
    if args.command == 'use':
        repo = lanes.repository(cwd)
        target = Path(args.target).expanduser()
        branch = args.target
        checkout = None
        if target.is_dir():
            candidate = target.resolve()
            if not lanes.is_lane(repo, candidate):
                raise lanes.LaneError(
                    f'{candidate} is not a lane of {repo.top}; use `lane.py new` first')
            match = next((item for item in lanes.checkouts(repo)
                          if item.path.resolve() == candidate), None)
            if match is None:
                raise lanes.LaneError(f'{candidate} is not a registered lane checkout')
            checkout, branch = match.path, match.branch
        else:
            match = next((item for item in lanes.checkouts(repo)
                          if item.branch == branch), None)
            if match is not None:
                checkout = match.path
            else:
                checkout, _outcome = lanes.restore_lane(cwd, branch)
        if not lanes.is_lane(repo, checkout):
            raise lanes.LaneError(
                f'{checkout} is not a lane of {repo.top}; use `lane.py new` first')
        _clear_path(cwd, checkout, lanes, repo)
        _bind(cwd, checkout, branch, environ, lanes)
        print(checkout)
        return 0
    if args.command == 'release':
        repo = lanes.repository(cwd)
        conversation = _conversation(environ)
        from lib.project_mod import workspace_binding
        removed = (workspace_binding.clear_binding(repo.top, conversation)
                   if conversation else False)
        print(f'released {repo.top}' if removed else f'not bound: {repo.top}')
        return 0
    if args.command == 'status':
        repo = lanes.repository(cwd)
        conversation = _conversation(environ)
        from lib.project_mod import workspace_binding
        binding = (workspace_binding.read_binding(repo.top, conversation)
                   if conversation else None)
        if binding is None:
            print(f'workspace: shared checkout {repo.top}')
        else:
            print(f'workspace: lane {binding.branch or "?"} {binding.root}')
            print(f'canonical: {binding.canonical}')
        return 0
    if args.command == 'save':
        checkout = Path(args.checkout) if args.checkout else cwd
        print(lanes.save_wip(checkout) or 'no uncommitted work')
        return 0
    if args.command == 'remove':
        checkout, outcome = lanes.remove_lane(cwd, args.branch)
        _clear_path(cwd, checkout, lanes)
        conversation = _conversation(environ)
        if conversation:
            from lib.project_mod import workspace_binding
            repo = lanes.repository(cwd)
            binding = workspace_binding.read_binding(repo.top, conversation)
            if binding is not None and binding.root == Path(checkout).resolve():
                workspace_binding.clear_binding(repo.top, conversation)
        print(f'{checkout}: {outcome}')
        return 0
    if args.command == 'list':
        for line in _format_lanes(lanes.list_lanes(cwd), _bound_root(cwd, environ, lanes)):
            print(line)
        return 0
    if args.command == 'prepare-spare':
        print(lanes.prepare_spare(cwd))
        return 0
    return 2


def main(argv: list[str] | None = None, *, cwd: Any = None,
         environ: Mapping[str, str] | None = None) -> int:
    """Run one lane command; return 0 on success, 1 on a typed lane refusal."""
    from lib.project_mod import lanes

    args = _parser().parse_args(argv)
    here = Path(cwd) if cwd is not None else Path.cwd()
    env = environ if environ is not None else os.environ
    try:
        if args.command in _BOUND_COMMANDS:
            bound = lanes.bound_task_checkout(here, env)
            if bound is not None:
                raise lanes.BoundWorktreeError(bound)
        return _dispatch(args, here, lanes, env)
    except (lanes.LaneError, OSError) as error:
        print(f'lane: {error}', file=sys.stderr)
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
