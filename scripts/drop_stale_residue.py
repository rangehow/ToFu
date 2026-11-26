#!/usr/bin/env python3
"""Discard the named paths whose uncommitted bytes are provably not live work.

A landing refuses to overwrite uncommitted edits because they may be another
writer's work in progress. Two kinds of bytes are not: content Git already
holds at that path, and the exact content of a delivery that can never publish
(a discarded work row, a cancelled/failed/closed receipt). This is the
self-service operation for those, so a coordinator never has to ask the owner
to run ``git checkout --`` by hand.

Scope is the named paths only. Each one is proved by blob identity before
anything is written, the write is a compare-and-swap against the bytes that
were proved, and every discard appends an audit entry. Nothing here proves a
staged change, a live writer's edit, a directory or a pattern, and an unproven
path is reported refused with its bytes untouched.

The receipt evidence is read from the live delivery store, or read-only from
the persisted authority when this process holds no Sidecar attachment (a
standalone tool cannot use the running Sidecar's process-private token and
port). If neither is readable, nothing is disposed: the refusal is a wait for
the evidence source, never a verdict about the bytes.

    python3 scripts/drop_stale_residue.py --path lib/project_mod/AGENTS.md
    python3 scripts/drop_stale_residue.py --into /path/to/checkout --path a --path b

Exit status: 0 when every named path was disposed or already clean, 1 when any
path was refused.
"""
from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys

if __package__ in (None, ''):
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from lib.project_mod.checkout_landing import git  # noqa: E402 - after the path setup above


def _root(into: str) -> Path:
    start = Path(into).expanduser().resolve() if into else Path.cwd()
    top = git(start, 'rev-parse', '--show-toplevel', check=False)
    if top.returncode or not top.stdout.strip():
        raise SystemExit(f'{start} is not inside a Git checkout')
    return Path(top.stdout.strip()).resolve()


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--path', action='append', required=True,
                        help='checkout-relative path to prove and discard (repeatable)')
    parser.add_argument('--into', default='', help='checkout to act on (default: the current one)')
    parser.add_argument('--user-id', type=int, default=1,
                        help='owner whose project deliveries are read for evidence (default: 1)')
    arguments = parser.parse_args(argv)

    from lib.project_mod import stale_residue
    from lib.project_mod.delivery import disposable_checkpoints_or_persisted

    root = _root(arguments.into)
    paths = list(dict.fromkeys(path.strip() for path in arguments.path if path.strip()))
    try:
        # The live store, or the persisted authority when this process holds no
        # Sidecar attachment; a proof still needs the exact recorded bytes.
        discarded = disposable_checkpoints_or_persisted(
            str(root), user_id=arguments.user_id)
    except Exception as error:  # noqa: BLE001 - reported, never guessed around
        print(f'warning: could not read unpublished deliveries ({error}); '
              'only history-held content can be proved; nothing was disposed for lack of '
              'evidence: retry when the delivery store is readable', file=sys.stderr)
        discarded = []
    results = stale_residue.discard(root, paths, discarded=discarded)
    print(json.dumps({'projectRoot': str(root), 'results': results}, indent=2, ensure_ascii=False))
    return 1 if any(result['status'] == 'refused' for result in results) else 0


if __name__ == '__main__':
    raise SystemExit(main())
