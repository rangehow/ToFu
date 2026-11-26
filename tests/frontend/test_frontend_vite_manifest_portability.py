"""The delivered Vite graph must not carry checkout-local module ids.

A worktree build resolves ``node_modules`` to the shared installation's real
path and records a depth-dependent ``../../...node_modules/...`` prefix. That
graph cannot be committed or merged: the same source builds different ids in the
canonical checkout. Builds normalize to ``node_modules/...``; the canonical
checkout's historical ``../../../node_modules/...`` form stays readable, and
anything deeper (or absolute) is rejected before it reaches a delivery.
"""

from __future__ import annotations

import json
from pathlib import Path

import pytest


pytestmark = pytest.mark.unit
ROOT = Path(__file__).resolve().parents[2]
_CANONICAL_PREFIX = '../../../node_modules/'
_NORMALIZED_PREFIX = 'node_modules/'


def _portable(value: object) -> bool:
    if not isinstance(value, str) or 'node_modules/' not in value:
        return True
    return value.startswith((_NORMALIZED_PREFIX, _CANONICAL_PREFIX))


def _manifest_paths(manifest: dict) -> list[tuple[str, object]]:
    paths: list[tuple[str, object]] = []
    for key, row in manifest.items():
        paths.append(('key', key))
        if not isinstance(row, dict):
            continue
        paths.append(('src', row.get('src')))
        for field in ('imports', 'dynamicImports'):
            for reference in row.get(field) or ():
                paths.append((field, reference))
    return paths


@pytest.mark.parametrize('name', ['manifest.json', 'previous-manifest.json'])
def test_delivered_vite_manifests_have_no_checkout_local_node_modules_id(name: str) -> None:
    path = ROOT / 'static' / 'vite' / name
    assert path.is_file(), f'{name} is missing; the Vite graph was not built'
    manifest = json.loads(path.read_text(encoding='utf-8'))
    offenders = [
        (field, value) for field, value in _manifest_paths(manifest)
        if not _portable(value)
    ]
    assert not offenders, (
        f'{name} records checkout-local module ids; rebuild with '
        f'`npm run build:frontend` so generated ids stay portable: {offenders[:5]}')


def test_the_two_vite_manifests_are_registered_conflict_outputs() -> None:
    from lib.project_mod.generated_integration import (
        CONFLICT_GENERATORS, conflict_output_family, family_roots)

    for path in ('static/vite/manifest.json', 'static/vite/previous-manifest.json'):
        assert conflict_output_family(path) == 'vite', path
    assert conflict_output_family('static/vite/assets/main-abc123.js') == 'vite'
    assert CONFLICT_GENERATORS['vite'] == ('scripts/gen_vite_conflict_outputs.mjs',)
    assert (ROOT / 'scripts' / 'gen_vite_conflict_outputs.mjs').is_file()
    roots = family_roots(['vite'])
    for required in ('frontend', 'scripts', 'contracts', 'static/vendor',
                     'index.html', 'vite.config.mjs', 'package.json', 'package-lock.json'):
        assert required in roots, required
