"""The monorepo search member must not shadow an installed distribution.

``server.py`` prepends ``packages/tofu-search`` so a source-only checkout works.
That tree has no ``_native.abi3.so`` (it is build output), so an unconditional
prepend beside an installation silently downgrades the serving process to the
Python kernels. These cases pin the boundary.
"""
import sys
from pathlib import Path

import pytest

pytestmark = pytest.mark.unit

ROOT = Path(__file__).resolve().parents[2]


def _source(project: Path, *, explicit: str = '', installed: bool):
    from lib.runtime.tofu_search_source import search_source_path
    return search_source_path(str(project), explicit=explicit, installed=installed)


def test_installed_distribution_keeps_the_member_out_of_sys_path(tmp_path):
    (tmp_path / 'packages' / 'tofu-search').mkdir(parents=True)
    assert _source(tmp_path, installed=True) == ''


def test_missing_installation_keeps_the_source_checkout_working(tmp_path):
    member = tmp_path / 'packages' / 'tofu-search'
    member.mkdir(parents=True)
    assert _source(tmp_path, installed=False) == str(member)


def test_explicit_override_still_wins(tmp_path):
    member = tmp_path / 'packages' / 'tofu-search'
    member.mkdir(parents=True)
    explicit = tmp_path / 'elsewhere'
    explicit.mkdir()
    assert _source(tmp_path, explicit=str(explicit), installed=True) == str(explicit)


def test_absent_member_names_nothing(tmp_path):
    assert _source(tmp_path, installed=False) == ''


def test_production_probe_sees_the_installed_distribution():
    """The real environment installs tofu-search, so the fallback stays off."""
    from lib.runtime.tofu_search_source import search_source_path
    if Path(sys.prefix).joinpath('lib').is_dir() and not any(
            (Path(entry) / 'tofu_search').is_dir() for entry in sys.path if entry):
        pytest.skip('this interpreter has no tofu-search installation')
    assert search_source_path(str(ROOT)) == ''
