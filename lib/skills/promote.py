"""Promote project skill packages into the owner-global store (Rust-backed)."""

from __future__ import annotations

import argparse
import json
import os
import sys
from typing import Any

from lib.knowledge import _rust_bridge as _rb
from lib.skills.installer import InstallerError, install_skill_package
from lib.skills.paths import owner_global_skills_dir

_REFUSALS = {
    'differs': ('a different global package already owns this id; '
                'compare them, then pass --replace to overwrite it'),
    'global-edited': ('the global package was edited after it was installed from '
                      'content identical to this source, so this source is the older '
                      'copy and --replace would discard those edits; copy them into '
                      'the source or remove the global package first'),
}


def recorded_origin(package_dir: str) -> dict[str, str]:
    return dict(_rb.call('skills_promote_recorded_origin', {'package_dir': package_dir}))


def project_packages(project_path: str) -> list[str]:
    return list(_rb.call('skills_promote_project_packages', {'project_path': project_path}))


def inspect_package(source: str, *, owner_user_id: int) -> dict[str, Any]:
    return dict(_rb.call('skills_promote_inspect_package', {
        'source': source, 'global_skills_dir': owner_global_skills_dir(owner_user_id)}))


def promote(sources: list[str], *, owner_user_id: int, apply: bool, replace: bool) -> list[dict[str, Any]]:
    rows = []
    for source in sources:
        row = inspect_package(os.path.abspath(source), owner_user_id=owner_user_id)
        status = row['status']
        if apply and (status == 'missing' or (status == 'differs' and replace)):
            try:
                res = install_skill_package(
                    row['source'], scope='global', owner_user_id=owner_user_id,
                    overwrite=status == 'differs', exclude_source_origin_markers=True,
                    expected_content_sha256=row['digest'], **row.get('provenance', {}))
                row['action'] = 'replaced' if res['replaced'] else 'installed'
                row['installed_id'] = (res.get('memory') or {}).get('id')
            except InstallerError as exc:
                row.update(action='failed', error=str(exc))
        elif apply and status in _REFUSALS:
            row.update(action='refused', error=_REFUSALS[status])
        else:
            row['action'] = 'none'
        rows.append(row)
    return rows


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        prog='python -m lib.skills.promote',
        description='Promote project skill packages into the owner-global store.')
    parser.add_argument('--owner', type=int, required=True)
    parser.add_argument('--scan', action='store_true')
    parser.add_argument('--apply', action='store_true')
    parser.add_argument('--check', action='store_true')
    parser.add_argument('--replace', action='store_true')
    parser.add_argument('paths', nargs='+')
    args = parser.parse_args(argv)
    sources = ([p for proj in args.paths for p in project_packages(proj)]
               if args.scan else list(args.paths))
    rows = promote(sources, owner_user_id=args.owner,
                   apply=args.apply if args.scan else not args.check, replace=args.replace)
    for row in rows:
        print(json.dumps(row, ensure_ascii=False, sort_keys=True))
    return 1 if any(r.get('action') in ('failed', 'refused') or r['status'] == 'invalid' for r in rows) else 0


if __name__ == '__main__':
    sys.exit(main())
