"""Prove that a checkout's uncommitted bytes are disposable residue.

A landing refuses to replace uncommitted edits because they may be another
writer's live work. Some uncommitted bytes are provably not live, and those
must not block a landing forever:

- ``superseded``: the same content is already committed in a revision the
  branch reaches, so replacing or deleting the working copy loses nothing —
  the exact bytes stay reachable through that commit.
- ``discarded_delivery``: the same content is exactly what a delivery that can
  never publish recorded as its own (a discarded work row, a cancelled, failed
  or closed receipt). Another assignment's abandoned result is not a
  concurrent writer's work.

Both proofs are blob identities against a named commit, so nothing here reads a
clock, a size, an age or a count, and nothing here is a switch. A path no proof
disposes stays refused: without positive evidence the concurrent-work
protection is unchanged, which is the property this module exists to keep.

Entry points: ``prove`` (the adjudicator ``checkout_landing.plan`` accepts),
``discard`` (the explicit, audited disposal behind
``scripts/drop_stale_residue.py``) and ``EvidenceUnavailable`` (no proof source
could be read, so a landing waits instead of holding or disposing). Contract:
docs/modules/project_integration.md, "Stale residue never blocks a landing".
"""
from __future__ import annotations

import contextlib
import os
from pathlib import Path
import stat

from lib.log import audit_log
from lib.project_mod.checkout_landing import git

SUPERSEDED = 'superseded'
DISCARDED_DELIVERY = 'discarded_delivery'


class EvidenceUnavailable(RuntimeError):
    """No proof source could be read, so no path may be disposed or refused on it.

    Raised by the evidence readers (``delivery.disposable_checkpoints_or_
    persisted``) when neither the live delivery store nor its persisted rows
    answer. A landing records this as a recoverable wait, never as a conflict
    hold: an unreadable store is not evidence about the bytes.
    """

_REGULAR_MODES = frozenset({'100644', '100755'})


def superseded(top: Path, head: str, path: str, oid: str) -> dict | None:
    """Proof the working bytes at PATH are already committed under HEAD.

    Every revision ``HEAD`` reaches that touched PATH is asked for its entry at
    exactly PATH, and only a ``blob`` entry with that object id proves it. A
    pathspec alone would not do: ``git log --find-object -- foo`` also matches
    ``foo/bar``, which says nothing about the file ``foo``.
    """
    if not oid or not head:
        return None
    revisions = git(top, 'rev-list', head, '--', path, check=False).stdout.split()
    if not revisions:
        return None
    answer = git(top, 'cat-file', '--batch-check', binary=True,
                 stdin=''.join(f'{revision}:{path}\n' for revision in revisions).encode())
    for revision, line in zip(revisions, answer.stdout.decode().splitlines()):
        fields = line.split()
        if len(fields) >= 2 and fields[1] == 'blob' and fields[0] == oid:
            return {'kind': SUPERSEDED,
                    'evidence': f'blob {oid[:12]} is committed at {revision[:12]}'}
    return None


def prove(top: Path, head: str, candidates: dict[str, str], *,
          discarded=()) -> dict[str, dict]:
    """``{path: proof}`` for each candidate (#path -> working blob) a proof disposes.

    Paths with no proof are absent, which is how a caller keeps refusing them.
    ``discarded`` entries are mappings with ``checkpoint``, ``source_head``,
    ``source_snapshot`` and ``label`` (see ``delivery.disposable_checkpoints``).
    """
    proofs = {}
    for path, oid in candidates.items():
        found = superseded(top, head, path, oid)
        if found is not None:
            proofs[path] = found
    rest = {path: oid for path, oid in candidates.items() if path not in proofs}
    if rest and discarded:
        proofs.update(_discarded_proofs(top, rest, discarded))
    return proofs


def _discarded_proofs(top: Path, candidates: dict[str, str], discarded) -> dict[str, dict]:
    """Blob equality with a delivery that can never publish, at a path it wrote itself."""
    queries = ''.join(f"{entry['checkpoint']}:{path}\n"
                      for path in candidates for entry in discarded)
    answer = git(top, 'cat-file', '--batch-check', stdin=queries.encode(), binary=True)
    records = [line.split() for line in answer.stdout.decode().splitlines()]
    proofs = {}
    index = 0
    for path, oid in candidates.items():
        for entry in discarded:
            fields = records[index] if index < len(records) else []
            index += 1
            if len(fields) < 2 or fields[1] != 'blob' or fields[0] != oid:
                continue
            if not _wrote_it(top, entry, path):
                continue
            proofs[path] = {
                'kind': DISCARDED_DELIVERY,
                'evidence': f"{entry['label']} recorded it at {entry['checkpoint'][:12]}"}
            break
    return proofs


def _wrote_it(top: Path, entry: dict, path: str) -> bool:
    """The discarded delivery changed PATH itself, rather than borrowing its bytes.

    A whole-checkout capture holds every writer's dirty file. Only a path the
    delivery's own delta changed — and that was not already another writer's
    uncommitted input when it started (``sourceHead..sourceSnapshot``) — counts
    as that delivery's own content.
    """

    def changed(base: str, tip: str) -> bool:
        if not base or not tip:
            return False
        listed = git(top, 'diff', '--no-renames', '--name-only', '-z', base, tip,
                     '--', path).stdout
        return bool(listed.strip('\0'))

    snapshot = str(entry.get('source_snapshot') or '')
    return (changed(snapshot, str(entry['checkpoint']))
            and not changed(str(entry.get('source_head') or ''), snapshot))


def discard(top: Path, paths, *, discarded=()) -> list[dict]:
    """Discard the named paths whose current bytes a proof disposes; nothing else.

    The caller names paths explicitly; this never widens to a directory, a
    pattern or the checkout. Each path is one of:

    ``clean`` nothing is there and nothing is committed at the path;
    ``restored`` the working file was replaced by its committed content;
    ``removed`` an untracked file the discarded delivery recorded was deleted;
    ``refused`` a ``reason`` says why no proof applies, or why the bytes moved
    while they were being proved (a concurrent writer moved it; it stays). A
    deletion at a committed path is refused too: restoring it is its owner's
    decision, not residue disposal.
    """
    head = git(top, 'rev-parse', '--verify', 'HEAD', check=False).stdout.strip()
    if not head:
        return [{'path': path, 'status': 'refused',
                 'reason': 'the checkout has no committed branch to compare against'}
                for path in paths]
    return [_discard_one(top, head, path, discarded) for path in paths]


def _discard_one(top: Path, head: str, path: str, discarded) -> dict:
    target = top / path
    entry = _head_entry(top, head, path)
    try:
        info = os.lstat(target)
    except (FileNotFoundError, NotADirectoryError):
        if entry is not None:
            return {'path': path, 'status': 'refused',
                    'reason': 'the checkout deleted this path; restoring it is its owner\'s '
                              'decision, not residue disposal'}
        return {'path': path, 'status': 'clean'}
    if not stat.S_ISREG(info.st_mode):
        return {'path': path, 'status': 'refused',
                'reason': 'only a regular file can hold disposable residue'}
    if _staged(top, head, path):
        return {'path': path, 'status': 'refused',
                'reason': 'the index has this path staged; a staged change is its owner\'s '
                          'deliberate intent and no proof covers it'}
    oid = _oid(top, path)
    proof = prove(top, head, {path: oid}, discarded=discarded).get(path)
    if proof is None:
        return {'path': path, 'status': 'refused',
                'reason': 'no proof disposes these bytes: they are not committed anywhere the '
                          'branch reaches and no unpublished delivery recorded them'}
    if _oid(top, path) != oid or _stat_key(os.lstat(target)) != _stat_key(info):
        return {'path': path, 'status': 'refused',
                'reason': 'the bytes changed while they were being proved; rerun'}
    result = {'path': path, 'status': 'restored' if entry else 'removed', 'proof': proof}
    if entry is None:
        os.unlink(target)
    else:
        _replace(target, _checkout_bytes(top, path, entry['oid']),
                 executable=entry['mode'] == '100755')
    audit_log('checkout_residue_disposed', project_path=str(top), path=path,
              status=result['status'], proof=f"{proof['kind']}: {proof['evidence']}")
    return result


def _oid(top: Path, path: str) -> str:
    return git(top, 'hash-object', '--stdin-paths', stdin=(path + '\n').encode(),
               binary=True).stdout.decode().strip()


def _head_entry(top: Path, head: str, path: str) -> dict | None:
    for record in git(top, 'ls-tree', '-z', head, '--', path).stdout.split('\0'):
        if '\t' not in record:
            continue
        meta, listed = record.split('\t', 1)
        if listed != path:
            continue
        mode, kind, oid = meta.split()
        if kind == 'blob' and mode in _REGULAR_MODES:
            return {'mode': mode, 'oid': oid}
        return None
    return None


def _staged(top: Path, head: str, path: str) -> bool:
    listed = git(top, 'ls-files', '-s', '-z', '--', path).stdout
    entry = _head_entry(top, head, path)
    for record in listed.split('\0'):
        if '\t' not in record:
            continue
        meta, listed_path = record.split('\t', 1)
        if listed_path != path:
            continue
        mode, oid, stage = meta.split(' ')
        return stage != '0' or entry is None or (mode, oid) != (entry['mode'], entry['oid'])
    return False


def _checkout_bytes(top: Path, path: str, oid: str) -> bytes:
    return git(top, 'cat-file', '--filters', f'--path={path}', oid, binary=True).stdout


def _stat_key(info: os.stat_result) -> tuple:
    return (info.st_mode, info.st_size, info.st_mtime_ns, info.st_ctime_ns,
            info.st_ino, info.st_dev)


def _replace(target: Path, data: bytes, *, executable: bool) -> None:
    temporary = target.with_name(f'.{target.name}.discard-{os.getpid()}')
    descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC,
                         0o777 if executable else 0o666)
    with os.fdopen(descriptor, 'wb') as stream:
        stream.write(data)
    try:
        os.replace(temporary, target)
    except OSError:
        with contextlib.suppress(OSError):
            os.unlink(temporary)
        raise
