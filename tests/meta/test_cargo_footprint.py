"""Executable specification of scripts/cargo_footprint.py: which directories are Cargo targets."""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'scripts'))

import cargo_footprint  # noqa: E402

pytestmark = pytest.mark.unit


def test_targets_are_found_by_cargo_markers_or_name_and_counted_without_descending(tmp_path: Path):
    marked = tmp_path / 'checkout' / 'scratch-out'
    (marked / 'debug' / 'deps').mkdir(parents=True)
    (marked / '.rustc_info.json').write_text('{}')
    (marked / 'debug' / 'deps' / 'a.rlib').write_bytes(b'x' * 10)
    named = tmp_path / 'checkout' / 'packages' / 'db' / 'target-differential'
    (named / 'release').mkdir(parents=True)
    (named / 'release' / 'db').write_bytes(b'y')
    source = tmp_path / 'checkout' / 'packages' / 'db' / 'src' / 'target'
    source.mkdir(parents=True)
    (source / 'mod.rs').write_text('not a build directory')

    found = sorted(cargo_footprint.find_targets(str(tmp_path)))

    assert found == sorted([str(marked), str(named)])
    assert cargo_footprint.measure_tree(str(marked))[0] == 4
    assert cargo_footprint.owner_checkout(
        '/tmp/w/u1/project-worker-abc/packages/x/target') == '/tmp/w/u1/project-worker-abc'
