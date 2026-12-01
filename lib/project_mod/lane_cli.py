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
    ``restore``, ``use``, ``release``, ``status``, ``save``, ``remove``, ``cleanup``,
    ``list``, ``queue``, ``prepare-spare``. When the command runs under a task command
    environment (``TOFU_CONV_ID``/``TOFU_USER_ID``), ``new``/``restore``/``use`` also
    record the lane as that conversation's workspace and its owner; the task layer
    restores it on the next tool call, and the merge queue uses the owner for one
    automatic repair Turn.

Dependencies: standard library; ``lib.project_mod.lanes`` (lazily imported so
    ``--help`` costs no Git work).
Contract: docs/modules/project_integration.md, "Lanes".
"""
from __future__ import annotations

import argparse
import json
import os
import sys
from pathlib import Path
from typing import Any, Mapping

_BOUND_COMMANDS = frozenset({'cleanup', 'new', 'restore', 'save', 'use'})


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

    cleanup = commands.add_parser(
        'cleanup', help='retire lanes whose work is already merged')
    cleanup.add_argument('--dry-run', action='store_true',
                         help='report the plan without changing anything')
    cleanup.add_argument('--force', action='store_true',
                         help='also sweep lanes still bound to a conversation')
    cleanup.add_argument('--json', action='store_true', help='print the full report as JSON')

    commands.add_parser('list', help='show divergence and uncommitted files')
    commands.add_parser('queue', help='show durable landing intents')
    green = commands.add_parser(
        'green', help='show or advance asynchronous Green Spine verification status')
    green.add_argument('--run', action='store_true',
                       help='run one synchronous Green Spine verification pass now')
    green.add_argument('--audit-worktrees', action='store_true',
                       help='audit registered Git worktrees via native tofu-land')
    green.add_argument('--prune-orphans', action='store_true',
                       help='prune only provably safe missing/merged orphan worktrees')
    green.add_argument('--json', action='store_true',
                       help='print the full report as JSON')
    commands.add_parser('prepare-spare', help='prepare the next lane checkout')
    return parser


def _format_lanes(rows: list[dict[str, Any]], bound: str = '') -> list[str]:
    if not rows:
        return ['no lanes']
    lines = []
    for row in rows:
        checkout = row['checkout'] or (
            f"(saved only; lane.py restore {row['branch']})")
        landing = f" landing={row['landing']}" if row.get('landing') else ''
        lines.append(
            f"{'*' if bound and row['checkout'] == bound else ' '}"
            f"{row['branch']}  ahead={row['ahead']} behind={row['behind']} "
            f"uncommitted={row['uncommitted']} "
            f"saved={row['savedWork'] or '-'}{landing}  {checkout}")
    return lines


def _format_cleanup(result: dict[str, Any]) -> list[str]:
    if result.get('busy'):
        return ['lane cleanup: another sweep is running; nothing changed']
    dry = bool(result.get('dryRun'))
    lines = []
    for item in result.get('cleaned') or ():
        action = item.get('outcome') or 'cleaned'
        lines.append(f"{'would clean' if dry else 'cleaned'} {item['branch']}: {action}")
    for item in result.get('saved') or ():
        where = item.get('checkout') or 'saved ref only'
        kept = '; checkout kept' if item.get('kept') else ''
        lines.append(
            f"{'would save' if dry else 'saved'} {item['branch']} at "
            f"{item.get('wip') or '?'} ({where}){kept}; restore with "
            f"`lane.py restore {item['branch']}`")
    for item in result.get('kept') or ():
        extra = f" ({item['ahead']} ahead)" if item.get('ahead') else ''
        lines.append(f"kept {item['branch']}: {item.get('reason')}{extra}")
    return lines or ['lane cleanup: nothing to clean']


def _conversation(environ: Mapping[str, str]) -> str:
    return str(environ.get('TOFU_CONV_ID') or environ.get('TOFU_CONVERSATION_ID') or '')


def _user(environ: Mapping[str, str]) -> int:
    try:
        return max(0, int(environ.get('TOFU_USER_ID') or 0))
    except (TypeError, ValueError):
        return 0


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
            repo.top, conversation, checkout, branch, user_id=_user(environ))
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
        try:
            sweep = lanes.cleanup_merged_lanes(
                repo.top, repo=repo, active_conversation=_conversation(environ))
            if sweep.get('cleaned') or sweep.get('saved') or sweep.get('kept'):
                for line in _format_cleanup(sweep):
                    print(f'lane sweep: {line}', file=sys.stderr)
        except Exception:  # a sweep is advice; lane creation remains primary
            pass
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
    if args.command == 'cleanup':
        result = lanes.cleanup_merged_lanes(
            cwd, dry_run=args.dry_run, force=args.force,
            active_conversation=_conversation(environ))
        if args.json:
            print(json.dumps(result, ensure_ascii=False, sort_keys=True))
        else:
            for line in _format_cleanup(result):
                print(line)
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
    if args.command == 'queue':
        from lib.project_mod import merge_queue
        rows = merge_queue.queue_summary(cwd)
        if not rows:
            print('merge queue: empty')
            return 0
        for row in rows:
            detail = (', '.join(row.get('paths') or ()) or row.get('error')
                      or row.get('reason') or '-')
            progress = ''
            if row.get('state') == 'processing':
                progress = (f"  elapsed={int(row.get('elapsedSeconds') or 0)}s"
                            f" attempts={int(row.get('attempts') or 0)}")
            print(f"{row['state']:10} {row['branch']}  owner={row['owner'] or '-'}"
                  f"{progress}  {detail}")
        return 0
    if args.command == 'green':
        from lib.project_mod import green_spine
        if args.audit_worktrees or args.prune_orphans:
            report = green_spine.worktree_audit(cwd, prune=bool(args.prune_orphans))
            if args.json:
                print(json.dumps(report, ensure_ascii=False, sort_keys=True))
            else:
                classes = ', '.join(f'{k}={v}' for k, v in sorted((report.get('byClass') or {}).items()))
                print(f"worktrees: total={report['total']} pruned={report['prunedCount']} "
                      f"kept={report['keptCount']} ({classes})")
            return 0
        payload = green_spine.run_once(cwd) if args.run else green_spine.status(cwd)
        if args.json:
            print(json.dumps(payload, ensure_ascii=False, sort_keys=True))
        elif args.run:
            print(f"green-spine: {payload.get('status')} "
                  f"verified={(payload.get('verifiedSha') or payload.get('revertCommit') or '-')[:12]}")
        else:
            verified = (payload.get('verifiedSha') or '-')[:12]
            head = (payload.get('headSha') or '-')[:12]
            state_name = (payload.get('state') or {}).get('status') or 'idle'
            print(f"green-spine: status={state_name} verified={verified} head={head} "
                  f"unverified={int(payload.get('unverifiedCount') or 0)}")
        return 0
    if args.command == 'prepare-spare':
        print(lanes.prepare_spare(cwd))
        return 0
    return 2


def main(argv: list[str] | None = None, *, cwd: Any = None,
         environ: Mapping[str, str] | None = None) -> int:
    """Run one lane command; return 0 on success, 1 on a typed lane refusal."""
    from lib.project_mod import green_spine, lanes, merge_queue

    args = _parser().parse_args(argv)
    here = Path(cwd) if cwd is not None else Path.cwd()
    env = environ if environ is not None else os.environ
    try:
        if args.command in _BOUND_COMMANDS:
            bound = lanes.bound_task_checkout(here, env)
            if bound is not None:
                raise lanes.BoundWorktreeError(bound)
        return _dispatch(args, here, lanes, env)
    except (lanes.LaneError, merge_queue.MergeQueueError, green_spine.GreenSpineError, OSError) as error:
        print(f'lane: {error}', file=sys.stderr)
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
