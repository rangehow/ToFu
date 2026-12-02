"""End-to-end specifications for the Rust-backed Async Green Spine verifier.

Covers:
1. Multi-branch fast-land batched into a single verification pass advancing
   ``refs/tofu/verified`` via compare-and-swap.
2. Multi-branch batch with one bad merge: O(log N) first-parent bisect running
   ONLY the failing test nodeid, object-only ``mainline=1`` auto-revert
   preserving all innocent sibling merges AND live uncommitted edits on the
   shared checkout, repair branch creation pointing to ``culprit^2``, targeted
   repair Turn dispatch to the culprit's owning conversation/user_id, and
   clean ``refs/tofu/verified`` advancement on the next pass.
3. Pre-existing failure on ``base_sha`` aborts bisect without reverting any
   innocent merge commit.
4. ``lane.py green --json`` CLI integration.
"""
from __future__ import annotations

import json
from pathlib import Path
import shutil
import subprocess

import pytest

from lib.project_mod import (
    branch_landing,
    green_spine,
    lane_cli,
    lanes,
    workspace_binding,
)

pytestmark = pytest.mark.unit


def _git(cwd: Path, *args: str) -> str:
    proc = subprocess.run(
        ['git', *args], cwd=cwd, check=True, capture_output=True, text=True,
    )
    return proc.stdout.strip()


def _init_repo(tmp_path: Path) -> Path:
    if not shutil.which('git'):
        pytest.skip('git binary not available')
    repo = tmp_path / 'repo'
    repo.mkdir()
    _git(repo, 'init', '-q', '-b', 'main')
    _git(repo, 'config', 'user.email', 'test@tofu.local')
    _git(repo, 'config', 'user.name', 'Test Author')
    (repo / 'app.py').write_text('VALUE = 1\n', encoding='utf-8')
    _git(repo, 'add', 'app.py')
    _git(repo, 'commit', '-qm', 'initial commit')
    return repo


def _land_lane(repo: Path, branch: str, owner: str, user_id: int,
               files: dict[str, str]) -> dict:
    lane_path, _ = lanes.create_lane(repo, branch)
    workspace_binding.write_binding(repo, owner, lane_path, branch, user_id=user_id)
    for rel, content in files.items():
        target = lane_path / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content, encoding='utf-8')
    _git(lane_path, 'add', '-A')
    _git(lane_path, 'commit', '-qm', f'work on {branch}')
    return branch_landing.land(branch, into=str(repo), verify=False)


def test_batched_fast_lands_advance_verified_ref_in_one_pass(tmp_path):
    repo = _init_repo(tmp_path)
    base_sha = _git(repo, 'rev-parse', 'HEAD')

    # First pass bootstraps refs/tofu/verified at base_sha.
    boot = green_spine.run_once(repo)
    assert boot['status'] == 'up-to-date'
    assert boot['bootstrapped'] is True
    assert _git(repo, 'rev-parse', 'refs/tofu/verified') == base_sha

    # Fast-land 3 branches without blocking on tests.
    r1 = _land_lane(repo, 'feat/one', 'conv-1', 11, {'one.py': 'ONE = 1\n'})
    r2 = _land_lane(repo, 'feat/two', 'conv-2', 12, {'two.py': 'TWO = 2\n'})
    r3 = _land_lane(repo, 'feat/three', 'conv-3', 13, {'three.py': 'THREE = 3\n'})
    assert all(r['status'] == 'landed' for r in (r1, r2, r3))
    head_sha = _git(repo, 'rev-parse', 'HEAD')
    assert head_sha == r3['commit']

    seen_calls = []

    def verifier(top: Path, base: str, head: str, target_ref: str) -> dict:
        seen_calls.append((base, head, target_ref))
        return {'status': 'passed', 'summary': 'all green', 'failingNodeids': []}

    result = green_spine.run_once(repo, verifier=verifier)
    assert result['status'] == 'verified'
    assert result['commits'] == 3
    assert result['verifiedSha'] == head_sha
    assert seen_calls == [(base_sha, head_sha, 'refs/heads/main')]
    assert _git(repo, 'rev-parse', 'refs/tofu/verified') == head_sha

    snap = green_spine.status(repo)
    assert snap['unverifiedCount'] == 0
    assert snap['verifiedSha'] == head_sha


def test_bisect_isolates_culprit_auto_reverts_preserving_siblings_and_dispatches_repair(tmp_path):
    repo = _init_repo(tmp_path)
    base_sha = _git(repo, 'rev-parse', 'HEAD')
    assert green_spine.run_once(repo)['bootstrapped'] is True

    # Fast-land 5 branches; branch #3 introduces a regression in bad.py!
    r1 = _land_lane(repo, 'feat/lane-1', 'conv-1', 101, {'good1.py': 'OK = 1\n'})
    r2 = _land_lane(repo, 'feat/lane-2', 'conv-2', 102, {'good2.py': 'OK = 2\n'})
    r3 = _land_lane(repo, 'feat/lane-3', 'conv-3', 103, {'bad.py': 'BROKEN = True\n'})
    r4 = _land_lane(repo, 'feat/lane-4', 'conv-4', 104, {'good4.py': 'OK = 4\n'})
    r5 = _land_lane(repo, 'feat/lane-5', 'conv-5', 105, {'good5.py': 'OK = 5\n'})
    assert all(r['status'] == 'landed' for r in (r1, r2, r3, r4, r5))
    culprit_tip = _git(repo, 'rev-parse', f"{r3['commit']}^2")

    # Simulate another engineer's uncommitted work on the live shared checkout.
    (repo / 'user_scratch.txt').write_text('do not lose my live edits\n', encoding='utf-8')

    def commit_is_broken(sha: str) -> bool:
        proc = subprocess.run(
            ['git', 'cat-file', '-e', f'{sha}:bad.py'],
            cwd=repo, capture_output=True,
        )
        return proc.returncode == 0

    def verifier(top: Path, base: str, head: str, target_ref: str) -> dict:
        if commit_is_broken(head):
            return {
                'status': 'regressed',
                'summary': '1 test regressed',
                'failingNodeids': ['tests/test_app.py::test_no_broken_module'],
                'evidence': 'AssertionError: bad.py is broken',
            }
        return {'status': 'passed', 'summary': 'green', 'failingNodeids': []}

    probed = []

    def probe_runner(top: Path, probe_sha: str, nodeids: list[str]) -> str:
        probed.append((probe_sha, tuple(nodeids)))
        return 'fail' if commit_is_broken(probe_sha) else 'pass'

    dispatched = []

    def repair_dispatcher(top: Path, culprit: dict, failing_nodeids: list[str],
                          evidence: str, **kwargs) -> dict:
        dispatched.append({
            'culprit': culprit,
            'failingNodeids': failing_nodeids,
            'evidence': evidence,
            **kwargs,
        })
        return {'disposition': 'queued', 'owner': culprit.get('ownerConversation')}

    # Pass 1: batch fails -> O(log N) bisect -> auto-revert lane-3 -> dispatch repair!
    outcome = green_spine.run_once(
        repo,
        verifier=verifier,
        probe_runner=probe_runner,
        repair_dispatcher=repair_dispatcher,
    )
    assert outcome['status'] == 'reverted'
    assert outcome['culprit']['sha'] == r3['commit']
    assert outcome['culprit']['branch'] == 'feat/lane-3'
    assert outcome['culprit']['ownerConversation'] == 'conv-3'
    assert outcome['culprit']['ownerUserId'] == 103
    # O(log2(5)) = 3 binary probes + 1 base check = 4 probes total (not 5 linear!).
    assert len(probed) <= 4
    assert all(nodes == ('tests/test_app.py::test_no_broken_module',) for _, nodes in probed)

    # Innocent sibling merges AND live uncommitted edits MUST survive on main!
    assert (repo / 'good1.py').read_text(encoding='utf-8') == 'OK = 1\n'
    assert (repo / 'good2.py').read_text(encoding='utf-8') == 'OK = 2\n'
    assert (repo / 'good4.py').read_text(encoding='utf-8') == 'OK = 4\n'
    assert (repo / 'good5.py').read_text(encoding='utf-8') == 'OK = 5\n'
    assert not (repo / 'bad.py').exists()
    assert (repo / 'user_scratch.txt').read_text(encoding='utf-8') == 'do not lose my live edits\n'

    # Repair branch points to lane-3's original pre-merge work for instant resume.
    repair_branch = outcome['repairBranch']
    assert repair_branch.startswith('repair/feat-lane-3-')
    assert _git(repo, 'rev-parse', f'refs/heads/{repair_branch}') == culprit_tip

    # Culprit's owning conversation & user_id received the targeted repair Turn.
    assert len(dispatched) == 1
    assert dispatched[0]['reverted'] is True
    assert dispatched[0]['repair_branch'] == repair_branch
    assert dispatched[0]['culprit']['ownerConversation'] == 'conv-3'
    assert dispatched[0]['culprit']['ownerUserId'] == 103

    # Pass 2: now main is clean again -> refs/tofu/verified advances to revert commit!
    second = green_spine.run_once(
        repo,
        verifier=verifier,
        probe_runner=probe_runner,
        repair_dispatcher=repair_dispatcher,
    )
    assert second['status'] == 'verified'
    revert_sha = outcome['revertCommit']
    assert second['verifiedSha'] == revert_sha
    assert _git(repo, 'rev-parse', 'refs/tofu/verified') == revert_sha
    assert _git(repo, 'rev-parse', 'HEAD') == revert_sha


def test_preexisting_failure_aborts_without_reverting_innocent_commits(tmp_path):
    repo = _init_repo(tmp_path)
    assert green_spine.run_once(repo)['bootstrapped'] is True
    r1 = _land_lane(repo, 'feat/innocent', 'conv-ok', 7, {'innocent.py': 'GOOD = True\n'})
    head_before = _git(repo, 'rev-parse', 'HEAD')
    assert head_before == r1['commit']

    outcome = green_spine.run_once(
        repo,
        verifier=lambda *a: {
            'status': 'regressed',
            'summary': 'flaky external failure',
            'failingNodeids': ['tests/test_env.py::test_flaky'],
        },
        probe_runner=lambda *a: 'fail',  # Base commit ALSO fails!
    )
    assert outcome['status'] == 'preexisting-failure'
    # HEAD must NOT have been reverted; innocent.py stays intact.
    assert _git(repo, 'rev-parse', 'HEAD') == head_before
    assert (repo / 'innocent.py').exists()
    assert green_spine.status(repo)['state']['status'] == 'blocked'


_AUDIT_SYNTHETIC_REPO_PATHS = {'tests/test_app.py', 'tests/test_env.py'}

_MINIMAL_SELECTOR = '''\
import ast, os, sys

def build_index(tests_dir, cache_path=None):
    index = {}
    for name in sorted(os.listdir(tests_dir)):
        if name.startswith('test_') and name.endswith('.py'):
            with open(os.path.join(tests_dir, name), encoding='utf-8') as handle:
                tree = ast.parse(handle.read())
            refs = set()
            for node in ast.walk(tree):
                if isinstance(node, ast.ImportFrom) and node.module:
                    refs.add(node.module.replace('.', '/') + '.py')
            index['tests/' + name] = {'refs': sorted(refs)}
    return index

BLAST_RADIUS = {}

def select_tests(index, changed):
    chosen = {test: 'direct' for test, record in index.items()
              if test in changed or set(record['refs']) & set(changed)}
    return set(chosen), chosen

def build_pytest_command(existing, jobs):
    return [sys.executable, '-m', 'pytest', '-p', 'no:cacheprovider', *existing, '-q']
'''


def _init_pytest_repo(tmp_path: Path) -> Path:
    repo = _init_repo(tmp_path)
    (repo / 'scripts').mkdir()
    (repo / 'scripts' / 'test_select.py').write_text(_MINIMAL_SELECTOR, encoding='utf-8')
    (repo / 'tests').mkdir()
    (repo / 'tests' / 'test_app.py').write_text(
        'from app import VALUE\n\ndef test_value_positive():\n    assert VALUE > 0\n',
        encoding='utf-8',
    )
    _git(repo, 'add', 'scripts/test_select.py', 'tests/test_app.py')
    _git(repo, 'commit', '-qm', 'add selector and test')
    return repo


def test_lane_cli_green_subcommand_reports_json_status(tmp_path, capsys):
    repo = _init_repo(tmp_path)
    assert lane_cli.main(['green', '--json'], cwd=repo, environ={}) == 0
    payload = json.loads(capsys.readouterr().out)
    assert payload['targetRef'] == 'refs/heads/main'
    assert payload['verifiedRef'] == 'refs/tofu/verified'


def test_default_verifier_and_probe_runner_verify_and_bisect_real_pytest(tmp_path):
    """Exercise the real default verifier and bisect probe runner with no mocks."""
    repo = _init_pytest_repo(tmp_path)
    assert green_spine.run_once(repo)['bootstrapped'] is True

    # 1. Passing batch advances refs/tofu/verified using _default_batch_verifier.
    ok_land = _land_lane(repo, 'feat/good', 'conv-good', 21, {'app.py': 'VALUE = 2\n'})
    assert ok_land['status'] == 'landed'
    verified = green_spine.run_once(repo)
    assert verified['status'] == 'verified'
    assert verified['verifiedSha'] == ok_land['commit']

    # 2. Multi-commit batch with a real pytest regression triggers _default_probe_runner
    #    during O(log N) bisect, isolates the culprit, and auto-reverts only it.
    r1 = _land_lane(repo, 'feat/sibling-a', 'conv-a', 22, {'sibling_a.py': 'A = 1\n'})
    r2 = _land_lane(repo, 'feat/breaks-value', 'conv-bad', 23, {'app.py': 'VALUE = -1\n'})
    r3 = _land_lane(repo, 'feat/sibling-b', 'conv-b', 24, {'sibling_b.py': 'B = 2\n'})
    assert all(r['status'] == 'landed' for r in (r1, r2, r3))

    dispatched = []
    outcome = green_spine.run_once(
        repo,
        repair_dispatcher=lambda top, culprit, failing, ev, **kw: dispatched.append(
            (culprit, failing, kw)) or {'disposition': 'queued'},
    )
    assert outcome['status'] == 'reverted'
    assert outcome['culprit']['sha'] == r2['commit']
    assert outcome['culprit']['branch'] == 'feat/breaks-value'
    assert (repo / 'sibling_a.py').exists()
    assert (repo / 'sibling_b.py').exists()
    assert 'VALUE = 2' in (repo / 'app.py').read_text(encoding='utf-8')
    assert len(dispatched) == 1
    assert 'tests/test_app.py::test_value_positive' in dispatched[0][1]

    # 3. Subsequent default verification advances refs/tofu/verified to the revert commit.
    after = green_spine.run_once(repo)
    assert after['status'] == 'verified'
    assert after['verifiedSha'] == outcome['revertCommit']
