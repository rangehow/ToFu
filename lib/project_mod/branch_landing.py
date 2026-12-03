"""Land a finished worktree branch on the shared checkout's current branch (Rust Git engine)."""
from __future__ import annotations

import argparse
import base64
import contextlib
import fcntl
import hashlib
import json
import os
from pathlib import Path
import sys
import tempfile
import time

if __package__ in (None, ''):
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from lib.git_runtime import GIT_STALL_SECONDS  # noqa: E402
from lib.project_mod import _rust_bridge  # noqa: E402
from lib.project_mod.checkout_landing import (  # noqa: E402
    IndexBusy, LandingError, Refused, Replan as _Replan, git as _git, git_paths as _git_paths,
    operations_in_progress as _operations_in_progress, plan as _plan, publish as _publish_plan,
    rev as _rev, revalidate as _revalidate)

PUBLISH_LOCK_WAIT_SECONDS = GIT_STALL_SECONDS


class VerificationRegressed(Refused):
    """The merged result newly failed tests; the branch is unchanged."""

    def __init__(self, verdict) -> None:
        self.verification = _verdict_dict(verdict)
        super().__init__('the merged result regressed tests', list(verdict.regressions),
                         verdict.evidence or verdict.reason)


def _env() -> dict[str, str]:
    from lib.tools.process_environment import inherited_child_environment
    return inherited_child_environment()


def _call_bl(op: str, payload: dict):
    try:
        return _rust_bridge.call(op, {'env': _env(), **payload})
    except RuntimeError as error:
        msg = str(error)
        if msg.startswith('LANDING_ERROR:'):
            raise LandingError(msg[len('LANDING_ERROR:'):]) from error
        raise LandingError(msg) from error


def _raise_if_refused(res: dict) -> None:
    if res.get('status') == 'refused':
        raise Refused(res['reason'], res.get('paths') or (), res.get('advice', ''))


def _common_dir(start: Path) -> Path:
    return Path(start, _git(start, 'rev-parse', '--git-common-dir').stdout.strip()).resolve()


def _main_checkout(start: Path) -> Path:
    from lib.project_mod import worktree_registry
    common = _common_dir(start)
    if not worktree_registry.has_main_checkout(common):
        raise Refused('the repository has no main checkout to land into',
                      advice='Pass --into CHECKOUT.')
    return worktree_registry.main_worktree(common)


def _worktree_of(top: Path, ref: str) -> Path | None:
    from lib.project_mod import worktree_registry
    return worktree_registry.worktree_with_branch(_common_dir(top), ref)


def _stale_residue(top: Path, head: str, candidates: dict) -> dict:
    from lib.project_mod import stale_residue
    return stale_residue.prove(top, head, candidates)


def _verdict_dict(verdict) -> dict:
    return _rust_bridge.call('bl_verdict_dict', {
        'status': verdict.status, 'reason': verdict.reason,
        'regressions': list(verdict.regressions), 'preexisting': list(verdict.preexisting),
        'flaky': list(verdict.flaky), 'selected': list(verdict.selected),
        'seconds': float(verdict.seconds), 'evidence': verdict.evidence or '',
    })


def _py_syntax_defect(path: str, b64: str) -> str:
    try:
        compile(base64.b64decode(b64).decode('utf-8'), path, 'exec')
        return ''
    except SyntaxError as error:
        return f'Python syntax error at line {error.lineno}: {error.msg}'


def _sanity_check_tree(top: Path, head: str, tree: str) -> None:
    res = _call_bl('w14e_bl_sanity_check_tree', {'top': str(top), 'head': head, 'tree': tree})
    _raise_if_refused(res)
    newly_broken = list(res.get('newly_broken') or ())
    for item in res.get('py_candidates') or ():
        defect = _py_syntax_defect(item['path'], item['new_b64'])
        if defect and not (item.get('old_b64') and _py_syntax_defect(item['path'], item['old_b64'])):
            newly_broken.append(f"{item['path']}: {defect}")
    if newly_broken:
        raise Refused(
            'the merged result failed fast structural checks', newly_broken,
            'Fix the syntax, JSON, or conflict-marker error in the branch, commit, and rerun.')


def _resolve_generated_in_memory(top: Path, source: str, partial_tree: str,
                                 stage_records: list[str], remaining: list[str]) -> str:
    from lib.project_mod.generated_integration import GeneratedOutputError, resolve_generated_conflicts
    cplan = _rust_bridge.call('bl_conflict_plan', {
        'partial_tree': partial_tree, 'stage_records': stage_records,
    })
    with tempfile.TemporaryDirectory(prefix='git-land-merge-idx-') as directory:
        idx_env = {'GIT_INDEX_FILE': str(Path(directory) / 'index')}
        _git(top, 'read-tree', partial_tree, env=idx_env)
        if cplan['removals']:
            _git(top, 'update-index', '-z', '--index-info', stdin=cplan['removals'], env=idx_env)
        if cplan['stage_stdin']:
            _git(top, 'update-index', '-z', '--index-info', stdin=cplan['stage_stdin'], env=idx_env)
        if cplan['paths']:
            from lib.project_mod.insertion_conflicts import resolve_insertion_conflicts
            remaining = resolve_insertion_conflicts(
                cplan['paths'], lambda args: _git(top, *args, env=idx_env, check=False, binary=True))
            if not remaining:
                return _git(top, 'write-tree', env=idx_env).stdout.strip()
        try:
            if resolve_generated_conflicts(
                    top, remaining, source,
                    lambda _r, args, env=None, **kw: _git(top, *args, env={**idx_env, **(env or {})}, **kw),
                    source_root=top) is not None:
                return _git(top, 'write-tree', env=idx_env).stdout.strip()
        except GeneratedOutputError as error:
            raise Refused('generated outputs could not be rebuilt', remaining, str(error)) from error
        raise Refused('the branch conflicts with the current branch', remaining,
                      _rust_bridge.call('bl_conflict_advice', {'all_generated': False}))


def _verify_tree(top: Path, head: str, source: str, tree: str, result: dict) -> None:
    from lib.project_mod.landing_verification import invalidate_bytecode, merge_checkout, verify_merge
    with merge_checkout(top, head) as scratch:
        invalidate_bytecode(scratch, source)
        _git(scratch, 'read-tree', '-u', '--reset', tree)
        verdict = verify_merge(top, head, source, scratch, tree)
        result['verification'] = _verdict_dict(verdict)
        if verdict.status == 'regressed':
            raise VerificationRegressed(verdict)


def _merge_tree(top: Path, head: str, source: str, *, head_ref: str = '',
                verify: bool = False, result: dict | None = None) -> str:
    ff = _call_bl('w14e_bl_fast_forward_check', {
        'top': str(top), 'head': head, 'source': source, 'head_ref': head_ref,
    })
    _raise_if_refused(ff)
    if ff['status'] == 'ff':
        if verify and result is not None:
            result['verification'] = {'status': 'skipped', 'reason': 'fast-forward of the lane tip'}
        return str(ff['tree'])
    in_mem = _call_bl('w14e_bl_merge_tree_in_memory', {
        'top': str(top), 'head': head, 'source': source,
    })
    _raise_if_refused(in_mem)
    if in_mem['status'] in ('ok', 'need_generated'):
        tree = (str(in_mem['tree']) if in_mem['status'] == 'ok'
                else _resolve_generated_in_memory(
                    top, source, in_mem['partial_tree'], in_mem['stage_records'], in_mem['remaining']))
        if verify and result is not None:
            _verify_tree(top, head, source, tree, result)
        return tree
    from lib.project_mod.landing_verification import invalidate_bytecode, merge_checkout, verify_merge
    bases_res = _call_bl('w14e_bl_merge_recursive_bases', {
        'top': str(top), 'head': head, 'source': source,
    })
    _raise_if_refused(bases_res)
    with merge_checkout(top, head) as scratch:
        invalidate_bytecode(scratch, source)
        res = _call_bl('w14e_bl_merge_in_scratch', {
            'top': str(top), 'scratch': str(scratch), 'head': head, 'source': source,
            'bases': bases_res['bases'],
        })
        _raise_if_refused(res)
        if res['status'] == 'ok':
            tree = str(res['tree'])
        else:
            from lib.project_mod.generated_integration import GeneratedOutputError, resolve_generated_conflicts
            paths = list(res['paths'])
            idx_env = {'GIT_INDEX_FILE': str(_git_paths(scratch, 'index')[0])}
            try:
                if resolve_generated_conflicts(
                        scratch, paths, source,
                        lambda _r, args, env=None, **kw: _git(scratch, *args, env={**idx_env, **(env or {})}, **kw),
                        source_root=top) is None:
                    raise Refused('the branch conflicts with the current branch', paths,
                                  _rust_bridge.call('bl_conflict_advice', {'all_generated': False}))
            except GeneratedOutputError as error:
                raise Refused('generated outputs could not be rebuilt', paths, str(error)) from error
            tree = _git(scratch, 'write-tree').stdout.strip()
            for st in ('AUTO_MERGE', 'MERGE_HEAD', 'MERGE_MODE', 'MERGE_MSG'):
                _git_paths(scratch, st)[0].unlink(missing_ok=True)
        if verify and result is not None:
            _git(scratch, 'read-tree', '-u', '--reset', tree)
            verdict = verify_merge(top, head, source, scratch, tree)
            result['verification'] = _verdict_dict(verdict)
            if verdict.status == 'regressed':
                raise VerificationRegressed(verdict)
        return tree


def _open_holders(path: Path) -> list[str] | None:
    return _rust_bridge.call('bl_open_holders', {'path': str(path)})


def _busy_lock(lock_path: Path) -> tuple[Refused | None, bool]:
    try:
        info = lock_path.stat()
    except FileNotFoundError:
        return None, False
    res = _rust_bridge.call('bl_busy_lock_decision', {
        'lock_path': str(lock_path), 'now_s': time.time(), 'initial_ino': info.st_ino,
        'initial_mtime_ns': info.st_mtime_ns, 'initial_mtime_s': info.st_mtime,
        'holders': _open_holders(lock_path),
    })
    if res['action'] == 'replan':
        return None, False
    return Refused(res['reason'], advice=res['advice']), bool(res['live_holder'])


@contextlib.contextmanager
def _branch_land_lock(top: Path, label: str, *, common: Path | None = None):
    if common is None:
        common = Path(top, _git(top, 'rev-parse', '--git-common-dir').stdout.strip()).resolve()
    locks_dir = common / 'tofu-land-locks'
    locks_dir.mkdir(parents=True, exist_ok=True)
    lock_path = locks_dir / f'{hashlib.sha256(label.encode("utf-8")).hexdigest()[:24]}.lock'
    handle = open(lock_path, 'a+')
    try:
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise Refused(
                f'branch {label} is already being landed by another process',
                advice='Wait for the in-progress landing to finish.') from None
        yield
    finally:
        handle.close()


def _commit_message(top: Path, label: str, target: str, is_branch: bool,
                    checkout: Path | None) -> str:
    owner, owner_user_id = '', 0
    if is_branch:
        if checkout is not None:
            try:
                from lib.project_mod import workspace_binding
                binding = workspace_binding.binding_for_root(top, checkout)
                if binding is not None:
                    owner, owner_user_id = binding.conversation, binding.user_id
            except Exception:
                pass
        if not owner:
            try:
                from lib.project_mod import merge_queue
                queued = merge_queue.branch_state(top, label)
                if queued is not None:
                    owner, owner_user_id = queued.owner, owner_user_id or queued.owner_user_id
            except Exception:
                pass
        if not owner:
            owner = str(os.environ.get('TOFU_CONV_ID') or '').strip()
        if owner_user_id <= 0:
            try:
                owner_user_id = int(os.environ.get('TOFU_USER_ID') or 0)
            except ValueError:
                owner_user_id = 0
    return _rust_bridge.call('bl_commit_message', {
        'label': label, 'target': target, 'is_branch': bool(is_branch),
        'owner': owner, 'owner_user_id': int(owner_user_id),
    })


def _publish(top: Path, branch_ref: str, head: str, commit: str, steps, reflog: str,
             *, detail: str = '', on_wait=None) -> None:
    from lib.runtime.protected_steps import protected_step
    while True:
        try:
            with protected_step('git_land', detail=detail, on_wait=on_wait):
                _publish_plan(top, branch_ref, head, commit, steps, reflog)
            return
        except IndexBusy as busy:
            refusal, live_holder = _busy_lock(busy.lock_path)
            if refusal is None:
                raise _Replan() from None
            if not live_holder:
                raise refusal from None
            deadline = time.monotonic() + PUBLISH_LOCK_WAIT_SECONDS
            while True:
                if not busy.lock_path.exists():
                    raise _Replan() from None
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise refusal from None
                time.sleep(min(0.05, remaining))


def _cleanup(top: Path, source_ref: str, tip: str) -> list[str]:
    from lib.project_mod import lanes
    from serverctl_pkg.local_placement import has_free_space
    repo = lanes.repository(top)
    root = Path(os.path.realpath(lanes.lane_root(repo)))
    res = _call_bl('w14e_bl_cleanup', {
        'top': str(top), 'source_ref': source_ref, 'tip': tip, 'lane_root': str(root),
        'lane_parents': [str(p) for p in lanes._lane_parents(repo)],
        'has_free_space': bool(has_free_space(root)),
    })
    for retired_path in res.get('clear_bindings') or ():
        lanes._retire_binding(repo, Path(retired_path), True, '')
    return list(res['notes'])


def _checkpoint_lane(top: Path, branch: str, checkout: Path | None) -> str | None:
    if checkout is None:
        return None
    from lib.project_mod import lanes
    repo = lanes.repository(top)
    if not lanes.is_lane(repo, checkout):
        return None
    try:
        return lanes.commit_checkpoint(checkout, message=f'Lane submission: {branch}')
    except lanes.StaleCheckoutError as error:
        raise Refused(
            'the lane working tree is stale and would revert its own history',
            [str(checkout)], str(error),
            'Restore the lane checkout to HEAD, or commit the intended revert '
            'explicitly, then rerun.') from error
    except (lanes.LaneError, OSError) as error:
        detail = str(error)[:600]
        raise Refused(_rust_bridge.call('bl_classify_checkpoint_error', {'detail': detail}),
                      [str(checkout)], detail) from error


def _retriable(refusal: Refused) -> bool:
    return bool(_rust_bridge.call('bl_is_retriable', {
        'is_verification_regressed': isinstance(refusal, VerificationRegressed),
        'reason': refusal.reason,
    }))


def land(branch: str, *, into: str | None = None, keep: bool = False,
         check: bool = False, cwd: str | os.PathLike = '.',
         verify: bool = False, from_queue: bool = False,
         submit_on_refusal: bool = False, on_wait=None) -> dict:
    meta = _call_bl('w14e_bl_resolve_top_and_label', {
        'into': into, 'cwd': str(cwd), 'branch': branch,
    })
    _raise_if_refused(meta)
    top, common = Path(meta['top']), Path(meta['common'])
    is_branch, label, source_ref = bool(meta['is_branch']), str(meta['label']), str(meta['source_ref'])
    lock = contextlib.nullcontext() if check else _branch_land_lock(top, label, common=common)
    try:
        with lock:
            result = _land_now(branch, into=into, keep=keep, check=check, cwd=cwd,
                               verify=verify, on_wait=on_wait, _top=top)
    except Refused as refusal:
        if not submit_on_refusal or check or from_queue or not is_branch or not _retriable(refusal):
            raise
        try:
            from lib.project_mod import merge_queue
            record = merge_queue.submit(
                top, label, source_tip=_rev(top, source_ref),
                checkout=str(meta.get('worktree') or ''), reason=refusal.reason)
        except Exception as error:
            print(f'Merge queue submission failed: {error}', file=sys.stderr)
            raise
        return {'status': 'queued', 'branch': label, 'into': meta['target_short'],
                'checkout': str(top), 'reason': refusal.reason,
                'paths': list(refusal.paths), 'queue': record.as_dict()}
    if is_branch and not check:
        try:
            from lib.project_mod import merge_queue
            merge_queue.clear(
                top, label,
                through=str(result.get('commit') or result.get('preIntegration')
                            or result.get('source') or ''))
        except Exception:
            pass
    return result


def _land_now(branch: str, *, into: str | None = None, keep: bool = False,
              check: bool = False, cwd: str | os.PathLike = '.',
              verify: bool = False, on_wait=None, _top: Path | None = None) -> dict:
    if _top is None:
        meta = _call_bl('w14e_bl_resolve_top_and_label', {
            'into': into, 'cwd': str(cwd), 'branch': branch,
        })
        _raise_if_refused(meta)
        top = Path(meta['top'])
    else:
        top = _top
    pre = _call_bl('w14e_bl_land_now_preflight', {'top': str(top), 'branch': branch})
    _raise_if_refused(pre)
    branch_ref, target = str(pre['branch_ref']), str(pre['target'])
    source_ref, is_branch, label = str(pre['source_ref']), bool(pre['is_branch']), str(pre['label'])
    wt = Path(pre['worktree']) if pre.get('worktree') else None
    if is_branch and not check:
        _checkpoint_lane(top, label, wt)
    val = _call_bl('w14e_bl_land_now_validate', {
        'top': str(top), 'branch': branch, 'branch_ref': branch_ref, 'source_ref': source_ref,
    })
    _raise_if_refused(val)
    source, file_mode = str(val['source']), bool(val['file_mode'])
    message = _commit_message(top, label, target, is_branch, wt)
    result: dict = {'branch': label, 'into': target, 'checkout': str(top), 'source': source}
    merged_for = tree = None
    while True:
        state = _call_bl('w14e_bl_loop_head_state', {
            'top': str(top), 'branch_ref': branch_ref, 'source': source,
        })
        _raise_if_refused(state)
        head = str(state['head'])
        result['preIntegration'] = head
        if state['status'] == 'already-merged':
            result['status'] = 'already-merged'
            break
        if merged_for != head:
            tree = _merge_tree(top, head, source, head_ref=branch_ref,
                               verify=verify and not check, result=result)
        merged_for = head
        if tree == state['head_tree']:
            result['status'] = 'already-merged'
            break
        _sanity_check_tree(top, head, tree)
        try:
            steps = _plan(top, head, tree, file_mode, residue=_stale_residue)
            result.update(paths=len(steps), carried=[s.path for s in steps if s.carried],
                          disposed=[f'{s.path}: {s.disposed}' for s in steps if s.disposed])
            if check:
                _revalidate(top, branch_ref, head, steps)
                result['status'] = 'landable'
                return result
            commit = str(_call_bl('w14e_bl_commit_tree', {
                'top': str(top), 'tree': steps.tree, 'head': head, 'source': source, 'message': message,
            }))
            _publish(top, branch_ref, head, commit, steps,
                     f'merge {label}: landed by scripts/git_land.py', detail=label, on_wait=on_wait)
        except _Replan:
            continue
        result.update(status='landed', commit=commit)
        break
    if check:
        return result
    if result['status'] == 'landed':
        result['notified'] = _notify_concurrent_writers(
            top, head, result['commit'], label, source_ref if is_branch else '')
        try:
            from lib.project_mod import merge_queue
            merge_queue.register_repo(top)
        except Exception:
            pass
    if not keep and is_branch:
        result['cleanup'] = _cleanup(top, source_ref, result.get('commit') or head)
    result['laneSweep'] = _sweep_lanes(top, skip={label} if keep else ())
    return result


def _sweep_lanes(top: Path, *, skip=()) -> list[str]:
    try:
        from lib.project_mod import lanes
        result = lanes.cleanup_merged_lanes(top, skip_branches=set(skip), save_dirty=False)
    except Exception as error:
        return [f'lane sweep skipped: {error}']
    return _rust_bridge.call('bl_format_sweep_notes', {'result': result})


def _notify_concurrent_writers(top: Path, head: str, commit: str, label: str,
                               source_ref: str) -> list[dict]:
    try:
        from lib.project_mod.integration_radar import notify_landing
        info = _call_bl('w14e_bl_notify_diff', {
            'top': str(top), 'head': head, 'commit': commit, 'source_ref': source_ref,
        })
        lr = Path(info['landed_root']) if info.get('landed_root') else None
        return notify_landing(top, list(info['paths']), commit=commit,
                              subject=str(info['subject']), branch=label, landed_root=lr)
    except Exception as error:
        print(f'Integration radar notices skipped: {error}', file=sys.stderr)
        return []


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description='Land a finished worktree branch on the shared checkout without '
                    'locking on other writers\' uncommitted edits.')
    parser.add_argument('branch', help='branch (or commit) to land')
    parser.add_argument('--into', help='checkout whose current branch receives the merge')
    parser.add_argument('--keep', action='store_true', help='keep the worktree and branch after landing')
    parser.add_argument('--check', action='store_true', help='preview the landing without changing anything')
    parser.add_argument('--verify', action='store_true', help='opt in to synchronous verification')
    parser.add_argument('--json', action='store_true', help='print the landing result as JSON')
    parser.add_argument('--from-queue', action='store_true', help=argparse.SUPPRESS)
    args = parser.parse_args(argv)
    try:
        result = land(
            args.branch, into=args.into, keep=args.keep, check=args.check,
            verify=bool(args.verify and not args.check), from_queue=args.from_queue,
            submit_on_refusal=not args.from_queue,
            on_wait=lambda msg: print(msg, file=sys.stderr, flush=True))
    except Refused as refusal:
        print(f'Refused: {refusal.reason}. Nothing was changed.')
        for path in refusal.paths:
            print(f'  {path}')
        if refusal.advice:
            print(refusal.advice)
        return 1
    except LandingError as error:
        print(f'Error: {error}', file=sys.stderr)
        return 2
    if args.json:
        print(json.dumps(result, ensure_ascii=False, sort_keys=True))
        return 0
    for line in _rust_bridge.call('bl_format_cli_lines', {'result': result}):
        print(line)
    return 0


if __name__ == '__main__':
    sys.exit(main())
