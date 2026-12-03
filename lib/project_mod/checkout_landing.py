"""Publish a commit on a shared checkout's branch, carrying uncommitted edits forward (Rust Git engine)."""
from __future__ import annotations

import base64
import contextlib
import dataclasses
import os
from pathlib import Path
import subprocess
import sys

from lib.project_mod import _rust_bridge

_MODES = frozenset({'100644', '100755', '120000'})
_IN_PROGRESS = ('MERGE_HEAD', 'CHERRY_PICK_HEAD', 'REVERT_HEAD', 'rebase-merge',
                'rebase-apply', 'BISECT_LOG')
_OVERLAP_ADVICE = str(_rust_bridge.call('w14e_bl_overlap_advice', {}))


class Refused(Exception):
    """Landing would overwrite or lose work; nothing was changed."""

    def __init__(self, reason: str, paths=(), advice: str = '') -> None:
        super().__init__(reason)
        self.reason = reason
        self.paths = list(paths)
        self.advice = advice


class LandingError(RuntimeError):
    """Git or the filesystem failed unexpectedly."""


class Replan(Exception):
    """The branch or a planned path moved before publication."""


class IndexBusy(Exception):
    """Another Git process holds the checkout's ``index.lock``; nothing was changed."""

    def __init__(self, lock_path: Path) -> None:
        super().__init__(f'{lock_path} exists')
        self.lock_path = lock_path


@dataclasses.dataclass(frozen=True)
class _Entry:
    mode: str
    oid: str


@dataclasses.dataclass
class _Current:
    kind: str
    fingerprint: tuple
    data: bytes = b''
    executable: bool = False
    blocker: str = ''


@dataclasses.dataclass
class _Step:
    path: str
    old: _Entry | None
    new: _Entry | None
    current: _Current
    action: str = 'keep'
    data: bytes = b''
    executable: bool = False
    carried: bool = False
    disposed: str = ''


class _Plan(list):
    def __init__(self, tree):
        super().__init__()
        self.tree = tree
        self.observed = {}
        self.roots = []
        self.untracked = set()


def _env() -> dict[str, str]:
    from lib.tools.process_environment import inherited_child_environment
    return inherited_child_environment()


def _call_cl(op: str, payload: dict):
    try:
        return _rust_bridge.call(op, {'env': _env(), **payload})
    except RuntimeError as error:
        msg = str(error)
        if msg.startswith('LANDING_ERROR:'):
            raise LandingError(msg[len('LANDING_ERROR:'):]) from error
        raise LandingError(msg) from error


def _raise_if_status(res: dict) -> None:
    st = res.get('status')
    if st == 'refused':
        raise Refused(res['reason'], res.get('paths') or (), res.get('advice', ''))
    if st == 'replan':
        raise Replan()


def _to_fp_tuple(val):
    return tuple(_to_fp_tuple(x) if isinstance(x, list) else x for x in val)


def _to_fp_list(val):
    return [_to_fp_list(x) if isinstance(x, tuple) else x for x in val]


def _decode_current(raw: dict) -> _Current:
    return _Current(
        raw['kind'], _to_fp_tuple(raw['fingerprint']),
        base64.b64decode(raw['data_b64']) if raw.get('data_b64') else b'',
        bool(raw['executable']), str(raw.get('blocker', '')),
    )


def _encode_current_meta(cur: _Current) -> dict:
    return {
        'kind': cur.kind, 'fingerprint': _to_fp_list(cur.fingerprint),
        'executable': bool(cur.executable), 'blocker': cur.blocker,
    }


def _b64_map(mapping):
    return {k: base64.b64encode(v).decode('ascii') for k, v in mapping.items()}


def git(cwd, *args, stdin=None, env=None, check=True, binary=False):
    environment = {k: v for k, v in _env().items()
                   if not k.upper().startswith('GIT_')
                   or k.upper().startswith(('GIT_AUTHOR_', 'GIT_COMMITTER_'))}
    environment.update(LC_ALL='C', GIT_OPTIONAL_LOCKS='0', GIT_LITERAL_PATHSPECS='1', **(env or {}))
    argv = ['git', '-c', 'core.hooksPath=/dev/null', '-c', 'core.fsmonitor=false',
            '-c', 'gc.auto=0', '-c', 'maintenance.auto=false', *args]
    text = {} if binary else {'encoding': 'utf-8', 'errors': 'surrogateescape'}
    process = subprocess.run(argv, cwd=str(cwd), input=stdin, env=environment,
                             capture_output=True, **text)
    if check and process.returncode:
        detail = process.stderr if not binary else process.stderr.decode('utf-8', 'replace')
        raise LandingError(f'git {args[0]} failed: {detail.strip()[:800]}')
    return process


def rev(top: Path, revision: str) -> str:
    return git(top, 'rev-parse', '--verify', '--quiet', f'{revision}^{{commit}}',
               check=False).stdout.strip()


def git_paths(top: Path, *names: str) -> list[Path]:
    arguments = [part for name in names for part in ('--git-path', name)]
    return [top / line for line in git(top, 'rev-parse', *arguments).stdout.splitlines()]


def operations_in_progress(top: Path) -> list[str]:
    return [name for name, path in zip(_IN_PROGRESS, git_paths(top, *_IN_PROGRESS))
            if path.exists()]


def _current(top: Path, path: str, *, read: bool = True) -> _Current:
    return _decode_current(_rust_bridge.call('cl_read_current', {
        'top': str(top), 'path': path, 'read': bool(read),
    }))


def _tree_files(top, revision, roots):
    res = _call_cl('w14e_cl_tree_files', {'top': str(top), 'revision': revision, 'roots': list(roots)})
    if not res['ok']:
        raise Refused(res['reason'], res['paths'])
    entries = {p: _Entry(e['mode'], e['oid']) for p, e in res['entries'].items()}
    files = {p: base64.b64decode(v) for p, v in res['files_b64'].items()}
    return entries, files


def _generated_tree(top, tree, outputs, old_outputs):
    return str(_call_cl('w14e_cl_generated_tree', {
        'top': str(top), 'tree': tree, 'outputs_b64': _b64_map(outputs),
        'old_modes': {p: e.mode for p, e in old_outputs.items()},
    }))


def plan(top: Path, head: str, tree: str, file_mode: bool, *, residue=None) -> _Plan:
    from lib.project_mod.generated_integration import GeneratedOutputError
    try:
        return _plan_files(top, head, tree, file_mode, residue)
    except GeneratedOutputError as error:
        raise Refused('generated outputs could not be rebuilt', advice=str(error)) from error


def _plan_files(top: Path, head: str, tree: str, file_mode: bool, residue=None) -> _Plan:
    from lib.project_mod.generated_integration import build_outputs, output_family

    steps = _Plan(tree)
    prep = _call_cl('w14e_cl_prepare_generated', {'top': str(top), 'head': head, 'tree': tree})
    _raise_if_status(prep)
    families = set(prep.get('families') or ())
    observed_raw: dict = {}
    before_entries: dict[str, dict] = {}
    before_b64: dict[str, str] = {}
    if families:
        steps.roots = list(prep['roots'])
        steps.untracked = set(prep['untracked'])
        before_entries = dict(prep['before_entries'])
        before_b64 = dict(prep['before_b64'])
        observed_raw = dict(prep['observed'])
        for p, raw in observed_raw.items():
            steps.observed[p] = _decode_current(raw)
        merged = {p: base64.b64decode(v) for p, v in prep['merged_b64'].items()}
        clean_outputs = build_outputs(top, families, merged, committed=True)
        for p in ({k for k in steps.observed if output_family(k) in families} | clean_outputs.keys()) - steps.observed.keys():
            raw = _rust_bridge.call('cl_read_current', {'top': str(top), 'path': p, 'read': True})
            observed_raw[p] = raw
            steps.observed[p] = _decode_current(raw)
        old_modes = {p: e['mode'] for p, e in prep['merged_entries'].items() if output_family(p) in families}
        steps.tree = str(_call_cl('w14e_cl_generated_tree', {
            'top': str(top), 'tree': tree, 'outputs_b64': _b64_map(clean_outputs), 'old_modes': old_modes,
        }))

    planned = _call_cl('w14e_cl_plan_steps', {
        'top': str(top), 'head': head, 'plan_tree': steps.tree, 'file_mode': bool(file_mode),
        'families': sorted(families), 'observed': observed_raw,
        'changes': None if families else prep.get('changes'),
    })
    for row in planned['steps']:
        steps.append(_Step(
            row['path'],
            None if row['old'] is None else _Entry(row['old']['mode'], row['old']['oid']),
            None if row['new'] is None else _Entry(row['new']['mode'], row['new']['oid']),
            steps.observed.get(row['path']) or _decode_current(row['current']),
            row['action'],
            base64.b64decode(row['data_b64']) if row['data_b64'] else b'',
            bool(row['executable']), bool(row['carried']), str(row['disposed']),
        ))
    refusals = [(r[0], r[1]) for r in planned['refusals']]
    if residue is not None and refusals:
        hashed = planned['hashed']
        by_path = {s.path: s for s in steps if s.current.kind == 'file' and s.path in hashed}
        disputed = {p: hashed[p] for p, _ in refusals if p in by_path}
        if disputed:
            proofs = residue(top, head, disputed)
            to_smudge = [{'path': p, 'mode': by_path[p].new.mode, 'oid': by_path[p].new.oid}
                         for p in proofs if by_path[p].new is not None]
            smudged = _call_cl('w14e_cl_smudge_batch', {'top': str(top), 'items': to_smudge}) if to_smudge else {}
            for p, proof in proofs.items():
                step = by_path[p]
                if step.new is None:
                    step.action = 'delete'
                else:
                    step.action, step.data = 'write', base64.b64decode(smudged[p])
                    step.executable = step.new.mode == '100755'
                step.carried = False
                step.disposed = f"{proof['kind']}: {proof['evidence']}"
            refusals = [(p, r) for p, r in refusals if p not in proofs]
    if refusals:
        raise Refused('the checkout has uncommitted work this landing would overwrite',
                      [f'{p}: {r}' for p, r in refusals], _OVERLAP_ADVICE)
    if families:
        _finish_generated(top, steps, before_entries, before_b64, families, observed_raw)
    return steps


def _finish_generated(top, steps, before_entries, before_b64, families, observed_raw):
    from lib.project_mod.generated_integration import build_outputs, output_family

    current = {p: st.data for p, st in steps.observed.items() if st.kind == 'file'}
    cur_b64 = _b64_map(current)
    prep = _rust_bridge.call('cl_finish_generated_prep', {
        'observed_files_b64': cur_b64,
        'observed_in_families': [p for p in steps.observed if output_family(p) in families],
        'steps': [
            {'path': s.path, 'action': s.action, 'in_families': output_family(s.path) in families,
             'in_observed': s.path in steps.observed,
             'data_b64': base64.b64encode(s.data).decode('ascii') if s.action == 'write' else ''}
            for s in steps
        ], 'before_b64': before_b64,
    })
    if prep['dirty_outputs']:
        reproduced = build_outputs(top, families, current, committed=False)
        unexplained = sorted(p for p in prep['dirty_outputs'] if current.get(p) != reproduced.get(p))
        if unexplained:
            raise Refused('uncommitted generated edits are not reproducible from their sources',
                          unexplained, 'Preserve those edits in their authored sources, regenerate, and rerun.')
    combined = {k: base64.b64decode(v) for k, v in prep['combined_b64'].items()}
    outputs = build_outputs(top, families, combined, committed=False)
    by_path = {s.path: s for s in steps}
    output_paths = sorted({p for p in steps.observed if output_family(p) in families} | outputs.keys())
    fin = _call_cl('w14e_cl_finish_generated_finalize', {
        'top': str(top), 'plan_tree': steps.tree, 'roots': steps.roots,
        'output_paths': output_paths, 'observed': observed_raw,
        'existing_steps': {p: {'old_mode': s.old.mode if s.old else None, 'new_mode': s.new.mode if s.new else None}
                           for p, s in by_path.items()},
        'before_entries': before_entries, 'outputs_b64': _b64_map(outputs),
        'current_b64': cur_b64, 'before_b64': before_b64,
    })
    _raise_if_status(fin)
    for p, raw in fin['extra_observed'].items():
        steps.observed[p] = _decode_current(raw)
    committed_entries = fin['committed_entries']
    for act in fin['actions']:
        p = act['path']
        if act['is_new']:
            be = before_entries.get(p)
            ce = committed_entries.get(p)
            step = _Step(p, _Entry(be['mode'], be['oid']) if be else None,
                         _Entry(ce['mode'], ce['oid']) if ce else None, steps.observed[p])
            steps.append(step)
        else:
            step = by_path[p]
        step.executable, step.carried, step.action = act['executable'], act['carried'], act['action']
        step.data = base64.b64decode(act['data_b64']) if act['data_b64'] else b''


def revalidate(top: Path, branch_ref: str, head: str, steps: list[_Step]) -> None:
    res = _call_cl('w14e_cl_revalidate', {
        'top': str(top), 'branch_ref': branch_ref, 'head': head,
        'steps': [
            {
                'path': s.path,
                'old': None if s.old is None else {'mode': s.old.mode, 'oid': s.old.oid},
                'new': None if s.new is None else {'mode': s.new.mode, 'oid': s.new.oid},
                'current_kind': s.current.kind,
                'current_fingerprint': _to_fp_list(s.current.fingerprint),
            }
            for s in steps
        ],
        'observed': {p: _encode_current_meta(obs) for p, obs in steps.observed.items()},
        'roots': list(steps.roots), 'untracked': sorted(steps.untracked),
    })
    _raise_if_status(res)


def publish(top: Path, branch_ref: str, head: str, commit: str,
            steps: list[_Step], reflog: str) -> None:
    index_path = git_paths(top, 'index')[0]
    lock_path = index_path.with_name(index_path.name + '.lock')
    try:
        descriptor = os.open(lock_path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o666)
    except FileExistsError:
        raise IndexBusy(lock_path) from None
    with os.fdopen(descriptor, 'wb'):
        try:
            revalidate(top, branch_ref, head, steps)
            res = _call_cl('w14e_cl_prepare_index_and_apply', {
                'index_path': str(index_path), 'top': str(top), 'oid_length': len(head),
                'pid': os.getpid(),
                'index_steps': [
                    {'path': s.path, 'new_mode': s.new.mode if s.new else None,
                     'new_oid': s.new.oid if s.new else None}
                    for s in steps
                ],
                'apply_steps': [
                    {'path': s.path, 'action': s.action,
                     'data_b64': base64.b64encode(s.data).decode('ascii') if s.action == 'write' else '',
                     'executable': bool(s.executable),
                     'new_mode': s.new.mode if s.new is not None else None}
                    for s in steps if s.action in ('delete', 'write')
                ],
            })
            _raise_if_status(res)
            moved = git(top, 'update-ref', '-m', reflog, branch_ref, commit, head, check=False)
            if moved.returncode:
                raise LandingError(
                    f'the files and index carry merge {commit}, but {branch_ref} did not move '
                    f'from {head}: {moved.stderr.strip()[:400]}')
        finally:
            with contextlib.suppress(FileNotFoundError):
                os.unlink(lock_path)
    announce_branch_moved()
    from lib.project_mod.frontend_refresh import refresh_after_landing
    refresh_after_landing(top, [step.path for step in steps])


def announce_branch_moved() -> None:
    delivery = sys.modules.get('lib.project_mod.delivery')
    if delivery is not None:
        delivery.canonical_branch_moved()
