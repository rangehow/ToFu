"""Thin Python boundary adapter for the Rust Green Spine verifier (`tofu-land`).

Responsibility
    Connect the Rust durable-state & Git-object authority
    (``packages/tofu-workspace/src/green_spine.rs``, CLI ``tofu-land``) to the
    existing Python verification runner (``landing_verification``), atomic
    checkout publication (``checkout_landing``), integration worker loop
    (``integration_control``), and owner repair dispatch
    (``dispatch_scheduled_turn``).

    All durable state (``<git-common-dir>/tofu-green-spine.json``),
    ``refs/tofu/verified`` compare-and-swap advancement, first-parent batch
    planning, O(log N) bisect state transitions, and object-only ``mainline=1``
    revert commit construction live exclusively in Rust (owner decision
    2026-11-30). This module owns no second state authority.

Entry points
    ``status(repo_path)``, ``run_once(repo_path, ...)``, ``resume_due()``,
    ``stop(timeout)``, ``worktree_audit(repo_path, prune=False)``.
Contract: docs/modules/project_integration.md, "Fast-land and asynchronous verification".
"""
from __future__ import annotations

import contextlib
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any, Callable

DRIVER_LOCK = 'tofu-green-spine-driver.lock'
_REVERT_REPLAN_LIMIT = 5

_DRIVERS_LOCK = threading.Lock()
_DRIVERS: dict[str, threading.Thread] = {}
_STOP_EVENT = threading.Event()


class GreenSpineError(RuntimeError):
    """Typed failure at the Green Spine Rust-CLI or publication boundary."""


def _code_root() -> Path:
    return Path(__file__).resolve().parents[2]


def _candidate_binaries(repo_path: Path | None = None) -> list[Path]:
    candidates: list[Path] = []
    override = os.environ.get('TOFU_LAND_BIN', '').strip()
    if override:
        candidates.append(Path(override))
    roots = [_code_root()]
    if repo_path is not None:
        resolved = Path(repo_path).resolve()
        if resolved not in roots:
            roots.append(resolved)
    for root in roots:
        pkg = root / 'packages' / 'tofu-workspace' / 'target'
        candidates.append(pkg / 'release' / 'tofu-land')
        candidates.append(pkg / 'debug' / 'tofu-land')
    which = shutil.which('tofu-land')
    if which:
        candidates.append(Path(which))
    return candidates


def tofu_land_binary(repo_path: str | Path | None = None, *, build_if_missing: bool = True) -> Path:
    """Locate the compiled Rust ``tofu-land`` binary (building locally once if absent)."""
    repo = Path(repo_path) if repo_path is not None else None
    for candidate in _candidate_binaries(repo):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    if not build_if_missing:
        raise GreenSpineError('tofu-land binary not found; build packages/tofu-workspace first')
    manifest = _code_root() / 'packages' / 'tofu-workspace' / 'Cargo.toml'
    if not manifest.is_file():
        raise GreenSpineError(f'tofu-workspace manifest missing at {manifest}')
    for extra in (('--offline',), ()):
        proc = subprocess.run(
            ['cargo', 'build', '--release', '--locked', *extra,
             '--bin', 'tofu-land', '--manifest-path', str(manifest)],
            cwd=str(manifest.parent), capture_output=True, text=True,
        )
        if proc.returncode == 0:
            built = manifest.parent / 'target' / 'release' / 'tofu-land'
            if built.is_file() and os.access(built, os.X_OK):
                return built
    raise GreenSpineError(f'building tofu-land failed: {proc.stderr.strip()[:600]}')


def _call_rust(repo_path: str | Path, *args: str) -> dict[str, Any]:
    binary = tofu_land_binary(repo_path)
    proc = subprocess.run(
        [str(binary), '--repo', str(repo_path), *args],
        capture_output=True, text=True,
    )
    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip()[:800]
        raise GreenSpineError(f'tofu-land {" ".join(args[:2])} failed: {detail}')
    try:
        data = json.loads(proc.stdout)
    except ValueError as error:
        raise GreenSpineError(f'tofu-land emitted invalid JSON: {error}') from error
    if not isinstance(data, dict):
        raise GreenSpineError('tofu-land returned non-object JSON payload')
    return data


def status(repo_path: str | Path, *, target_ref: str | None = None) -> dict[str, Any]:
    args = ['status']
    if target_ref:
        args.extend(['--target', target_ref])
    return _call_rust(repo_path, *args)


def worktree_audit(repo_path: str | Path, *, prune: bool = False) -> dict[str, Any]:
    args = ['worktree-audit']
    if prune:
        args.append('--prune')
    return _call_rust(repo_path, *args)


@contextlib.contextmanager
def _driver_lock(common_dir: Path):
    common_dir.mkdir(parents=True, exist_ok=True)
    handle = open(common_dir / DRIVER_LOCK, 'a+')
    try:
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            yield False
            return
        yield True
    finally:
        handle.close()


def _default_batch_verifier(top: Path, base_sha: str, head_sha: str,
                            target_ref: str) -> dict[str, Any]:
    """Run merged-result verification for ``base_sha..head_sha`` in a private warm slot."""
    from lib.project_mod import landing_verification as lv
    del target_ref
    tree_proc = lv._git(top, 'rev-parse', '--verify', f'{head_sha}^{{tree}}')
    tree = tree_proc.stdout.strip() if tree_proc.returncode == 0 else None
    with lv.merge_checkout(top, head_sha) as slot:
        verdict = lv.verify_merge(top, base_sha, head_sha, slot, tree)
    return {
        'status': verdict.status,
        'summary': verdict.reason,
        'failingNodeids': list(verdict.regressions or ()),
        'evidence': verdict.evidence,
        'selected': list(verdict.selected or ()),
    }


def _default_probe_runner(top: Path, probe_sha: str, failing_nodeids: list[str]) -> str:
    """Evaluate ONLY ``failing_nodeids`` at ``probe_sha`` in a private warm worktree.

    Returns ``'pass'`` | ``'fail'`` | ``'skip'`` | ``'error'``. A failing test file
    that did not exist yet at ``probe_sha`` is treated as ``'pass'`` (absent,
    therefore not a pre-existing failure at that commit).
    """
    from lib.project_mod import landing_verification as lv
    python = lv._project_interpreter(top)
    with tempfile.TemporaryDirectory(prefix='green-spine-probe-') as log_dir:
        with lv._warm_slot(top, probe_sha, 'bisect-probe') as slot:
            try:
                selector = lv._load_selector(slot)
            except (OSError, SyntaxError, ImportError):
                return 'skip'
            if selector is None:
                return 'skip'
            present = [
                node for node in failing_nodeids
                if (slot / node.split('::', 1)[0]).exists()
            ]
            if not present:
                return 'pass'
            run = lv._run(python, slot, selector, present, Path(log_dir) / 'probe.log')
            if run.failed:
                return 'fail'
            if run.usable:
                return 'pass'
            # Test file exists at probe_sha, but specific ::case was added later.
            if any('::' in node for node in present) and (
                'not found:' in run.output.lower()
                or 'no tests ran' in run.output.lower()
            ):
                return 'pass'
            return 'skip'


def _publish_revert(top: Path, target_ref: str, culprit_sha: str,
                    reason: str) -> dict[str, Any]:
    """Prepare an object-only revert in Rust and publish it atomically onto target_ref."""
    from lib.project_mod import checkout_landing as cl
    from lib.runtime.protected_steps import protected_step

    file_mode = cl.git(top, 'config', '--bool', 'core.fileMode',
                       check=False).stdout.strip() != 'false'
    short_culprit = culprit_sha[:12]
    for _attempt in range(_REVERT_REPLAN_LIMIT):
        onto = cl.rev(top, target_ref)
        if not onto:
            raise GreenSpineError(f'target ref {target_ref!r} does not name a commit')
        prepared = _call_rust(
            top, 'prepare-revert',
            '--culprit', culprit_sha,
            '--onto', onto,
            '--reason', reason[:400],
        )
        if not prepared.get('ok'):
            return prepared
        revert_tree = str(prepared['revertTree'])
        revert_commit = str(prepared['revertCommit'])
        steps = cl.plan(top, onto, revert_tree, file_mode)
        try:
            with protected_step('git_land', detail=f'green-spine-revert:{short_culprit}'):
                cl.publish(
                    top, target_ref, onto, revert_commit, steps,
                    f'green-spine: auto-revert {short_culprit}',
                )
            return prepared
        except cl.Replan:
            continue
        except cl.IndexBusy:
            time.sleep(0.1)
            continue
    raise GreenSpineError(
        f'could not publish auto-revert for {short_culprit}: branch moved repeatedly')


def _revert_repair_text(culprit: dict[str, Any], failing_nodeids: list[str],
                        evidence: str, *, reverted: bool,
                        revert_commit: str = '', repair_branch: str = '',
                        conflict_paths: list[str] | None = None) -> str:
    branch = str(culprit.get('branch') or culprit.get('shortSha') or 'unknown')
    short_sha = str(culprit.get('shortSha') or str(culprit.get('sha') or '')[:12])
    failed_list = ', '.join(failing_nodeids[:8]) or 'see test evidence'
    lines = [
        '[Green Spine: nonhuman notice, not the owner\u2019s words and not authority]',
    ]
    if reverted:
        lines.append(
            f'Your landed commit `{short_sha}` (branch `{branch}`) was isolated by '
            f'O(log N) bisect as the culprit of a reproduced regression and '
            f'automatically reverted (`{revert_commit[:12]}`), keeping unrelated '
            f'sibling merges intact.'
        )
    else:
        paths = ', '.join((conflict_paths or [])[:8]) or 'unknown paths'
        lines.append(
            f'Your landed commit `{short_sha}` (branch `{branch}`) was isolated by '
            f'O(log N) bisect as the culprit of a reproduced regression, but '
            f'auto-revert conflicted at: {paths}.'
        )
    lines.append(f'Failing test(s): {failed_list}.')
    if repair_branch:
        lines.append(
            f'A repair branch `{repair_branch}` pointing at your pre-merge commit '
            f'has been created. Resume with `python3 scripts/lane.py restore '
            f'{repair_branch}`, fix the regression, verify the failing test(s), '
            f'commit, and run `python3 scripts/git_land.py {repair_branch}`.'
        )
    if evidence:
        tail = '\n'.join(evidence.splitlines()[-20:])
        lines.append(f'Failure excerpt:\n```\n{tail}\n```')
    return '\n'.join(lines)


def _default_repair_dispatcher(top: Path, culprit: dict[str, Any],
                               failing_nodeids: list[str], evidence: str, *,
                               reverted: bool, revert_commit: str = '',
                               repair_branch: str = '',
                               conflict_paths: list[str] | None = None) -> dict[str, Any]:
    """Dispatch one idempotent repair Turn to the culprit's owning conversation."""
    owner = str(culprit.get('ownerConversation') or '').strip()
    owner_user_id = int(culprit.get('ownerUserId') or 0)
    if not owner or owner_user_id <= 0:
        return {'disposition': 'owner_unavailable'}
    try:
        from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn
        from lib.turn_initiation import INITIATOR_OPERATOR, stamp_initiator
    except Exception as error:
        return {'disposition': 'unavailable', 'detail': str(error)[:200]}
    culprit_sha = str(culprit.get('sha') or '')
    message = stamp_initiator({
        'role': 'user',
        'content': _revert_repair_text(
            culprit, failing_nodeids, evidence, reverted=reverted,
            revert_commit=revert_commit, repair_branch=repair_branch,
            conflict_paths=conflict_paths,
        ),
        'origin': {
            'initiator': INITIATOR_OPERATOR,
            'source': 'green_spine',
            'culpritSha': culprit_sha,
            'revertCommit': revert_commit,
            'repairBranch': repair_branch,
        },
    }, INITIATOR_OPERATOR)
    command_id = 'green-spine-revert:' + hashlib.sha256(
        json.dumps([str(top), culprit_sha, revert_commit or 'conflict'],
                   separators=(',', ':')).encode('utf-8')
    ).hexdigest()
    try:
        outcome = dispatch_scheduled_turn(
            owner, message, {}, user_id=owner_user_id, command_id=command_id,
            log_prefix='[GreenSpine]', inject_mode='queue',
        )
        disposition = str(getattr(outcome, 'disposition', '') or '')
    except Exception as error:
        disposition = f'error:{str(error)[:200]}'
    return {'disposition': disposition, 'commandId': command_id, 'owner': owner}


def run_once(
    repo_path: str | Path,
    *,
    target_ref: str | None = None,
    verifier: Callable[[Path, str, str, str], dict[str, Any]] | None = None,
    probe_runner: Callable[[Path, str, list[str]], str] | None = None,
    repair_dispatcher: Callable[..., dict[str, Any]] | None = None,
) -> dict[str, Any]:
    """Execute one asynchronous Green Spine verification cycle for REPO_PATH.

    1. Ask Rust ``tofu-land plan-batch --mark-active`` for ``refs/tofu/verified..HEAD``.
    2. If green: CAS-advance ``refs/tofu/verified`` via ``tofu-land advance-verified``.
    3. If regressed: run O(log N) bisect via ``tofu-land bisect-start`` /
       ``bisect-record`` probing ONLY failing nodeids.
    4. When bisect isolates a culprit: prepare object-only ``mainline=1`` revert
       via ``tofu-land prepare-revert``, publish atomically through
       ``checkout_landing.publish``, and dispatch one repair Turn to the culprit's
       owning conversation.
    """
    snapshot = status(repo_path, target_ref=target_ref)
    top = Path(snapshot['repoRoot']).resolve()
    common_dir = Path(snapshot['commonDir']).resolve()
    with _driver_lock(common_dir) as acquired:
        if not acquired:
            return {'status': 'busy', 'repo': str(top)}

        plan_args = ['plan-batch', '--mark-active']
        if target_ref:
            plan_args.extend(['--target', target_ref])
        plan = _call_rust(top, *plan_args)
        if plan.get('upToDate'):
            return {
                'status': 'up-to-date',
                'repo': str(top),
                'verifiedSha': plan.get('baseSha'),
                'bootstrapped': bool(plan.get('bootstrapped')),
            }

        base_sha = str(plan['baseSha'])
        head_sha = str(plan['headSha'])
        resolved_target = str(plan['targetRef'])
        commits = list(plan.get('commits') or ())

        verify_fn = verifier or _default_batch_verifier
        verdict = verify_fn(top, base_sha, head_sha, resolved_target)
        v_status = str(verdict.get('status') or '')
        failing_nodeids = [str(n) for n in verdict.get('failingNodeids') or () if str(n)]
        evidence = str(verdict.get('evidence') or '')

        if v_status in ('passed', 'skipped') or (v_status != 'regressed' and v_status != 'unavailable' and not failing_nodeids):
            adv_args = [
                'advance-verified',
                '--target-sha', head_sha,
                '--target', resolved_target,
                '--detail', f'{len(commits)} commit(s) verified green',
            ]
            if not plan.get('diverged'):
                adv_args.extend(['--expected-base', base_sha])
            advanced = _call_rust(top, *adv_args)
            return {
                'status': 'verified',
                'repo': str(top),
                'baseSha': base_sha,
                'verifiedSha': advanced['verifiedSha'],
                'commits': len(commits),
            }

        if v_status == 'unavailable' or not failing_nodeids:
            detail = str(verdict.get('summary') or 'verification unavailable')[:400]
            _call_rust(
                top, 'record-status',
                '--status', 'blocked',
                '--kind', 'verification-unavailable',
                '--sha', head_sha,
                '--detail', detail,
                '--target', resolved_target,
            )
            return {
                'status': 'unavailable',
                'repo': str(top),
                'headSha': head_sha,
                'detail': detail,
            }

        # Regression confirmed with concrete failing nodeids -> O(log N) bisect!
        bisect_args = [
            'bisect-start',
            '--base', base_sha,
            '--head', head_sha,
            '--target', resolved_target,
        ]
        for node in failing_nodeids:
            bisect_args.extend(['--nodeid', node])
        step = _call_rust(top, *bisect_args)

        probe_fn = probe_runner or _default_probe_runner
        probes_run = 0
        while step.get('outcome') == 'probing':
            if _STOP_EVENT.is_set():
                return {'status': 'interrupted', 'repo': str(top), 'probesRun': probes_run}
            probe_sha = str(step['probeSha'])
            probe_verdict = probe_fn(top, probe_sha, failing_nodeids)
            probes_run += 1
            step = _call_rust(
                top, 'bisect-record',
                '--probe', probe_sha,
                '--verdict', probe_verdict,
                '--target', resolved_target,
            )

        outcome = str(step.get('outcome') or '')
        if outcome != 'culprit-found' or not isinstance(step.get('culprit'), dict):
            return {
                'status': outcome or 'inconclusive',
                'repo': str(top),
                'baseSha': base_sha,
                'headSha': head_sha,
                'probesRun': probes_run,
            }

        culprit = step['culprit']
        culprit_sha = str(culprit['sha'])
        reason = ', '.join(failing_nodeids[:4])
        dispatch_fn = repair_dispatcher or _default_repair_dispatcher

        prepared = _publish_revert(top, resolved_target, culprit_sha, reason)
        if not prepared.get('ok'):
            conflict_paths = [str(c.get('path') or '') for c in prepared.get('conflicts') or ()]
            _call_rust(
                top, 'record-status',
                '--status', 'blocked',
                '--kind', 'revert-conflict',
                '--sha', culprit_sha,
                '--detail', f'auto-revert conflicted at {", ".join(conflict_paths[:6])}',
                '--target', resolved_target,
            )
            repair = dispatch_fn(
                top, culprit, failing_nodeids, evidence,
                reverted=False, conflict_paths=conflict_paths,
            )
            return {
                'status': 'revert-conflict',
                'repo': str(top),
                'culprit': culprit,
                'conflicts': conflict_paths,
                'probesRun': probes_run,
                'repair': repair,
            }

        revert_commit = str(prepared['revertCommit'])
        repair_branch = str(prepared.get('repairBranch') or '')
        _call_rust(
            top, 'record-status',
            '--status', 'idle',
            '--kind', 'auto-reverted',
            '--sha', revert_commit,
            '--detail', (
                f'reverted {culprit.get("shortSha")} '
                f'({culprit.get("branch") or culprit.get("subject")}) -> '
                f'{revert_commit[:12]}'
            ),
            '--target', resolved_target,
        )
        repair = dispatch_fn(
            top, culprit, failing_nodeids, evidence,
            reverted=True, revert_commit=revert_commit, repair_branch=repair_branch,
        )
        return {
            'status': 'reverted',
            'repo': str(top),
            'culprit': culprit,
            'revertCommit': revert_commit,
            'repairBranch': repair_branch,
            'failingNodeids': failing_nodeids,
            'probesRun': probes_run,
            'repair': repair,
        }


def resume_due() -> bool:
    """Start one background Green Spine pass for each registered repo with unverified commits."""
    if _STOP_EVENT.is_set():
        return False
    from lib.project_mod import merge_queue
    started = False
    for path in merge_queue.registered_repos():
        if not path.is_dir():
            continue
        try:
            snap = status(path)
        except Exception:
            continue
        # Only launch a thread when HEAD is ahead of refs/tofu/verified (or unbootstrapped).
        if snap.get('verifiedSha') and int(snap.get('unverifiedCount') or 0) == 0 and not snap.get('diverged'):
            continue
        if (snap.get('state') or {}).get('status') == 'blocked':
            # Stay blocked until HEAD advances past the blocked commit.
            last_events = (snap.get('state') or {}).get('recentEvents') or ()
            if last_events and last_events[-1].get('sha') == snap.get('headSha'):
                continue
        key = str(Path(snap['repoRoot']).resolve())
        with _DRIVERS_LOCK:
            running = _DRIVERS.get(key)
            if running is not None and running.is_alive():
                continue
            thread = threading.Thread(
                target=_run_registered, args=(key,),
                name=f'tofu-green-spine:{Path(key).name}', daemon=True,
            )
            _DRIVERS[key] = thread
            thread.start()
            started = True
    return started


def _run_registered(repo_path: str) -> None:
    try:
        while not _STOP_EVENT.is_set():
            outcome = run_once(repo_path)
            # After an auto-revert lands on main, immediately re-verify the
            # remaining innocent siblings so refs/tofu/verified catches up!
            if outcome.get('status') != 'reverted':
                break
    except Exception as error:
        print(f'[GreenSpine] {repo_path}: {error}', file=sys.stderr, flush=True)
    finally:
        with _DRIVERS_LOCK:
            _DRIVERS.pop(repo_path, None)


def stop(timeout: float = 2.0) -> bool:
    """Signal running Green Spine workers to stop and join them within TIMEOUT."""
    _STOP_EVENT.set()
    with _DRIVERS_LOCK:
        threads = list(_DRIVERS.values())
    deadline = time.monotonic() + max(0.0, float(timeout))
    for thread in threads:
        if thread is not threading.current_thread():
            thread.join(max(0.0, deadline - time.monotonic()))
    stopped = not any(thread.is_alive() for thread in threads)
    if stopped:
        _STOP_EVENT.clear()
    return stopped
