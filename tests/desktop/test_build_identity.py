"""Build identity distinguishes two installers that share one VERSION.

Windows 0.19.3 crashed at startup; the rebuilt package that contains the fix
still reports ``version: 0.19.3``. The copyable diagnostics bundle therefore
prints the commit recorded when the bundle was frozen, and a source checkout
falls back to its own HEAD.

Run: pytest tests/desktop/test_build_identity.py -q
"""

from __future__ import annotations

import sys
from pathlib import Path

import pytest

from lib.runtime import build_identity

pytestmark = pytest.mark.unit


def test_the_bundled_marker_is_what_the_user_installed(monkeypatch, tmp_path):
    """A frozen bundle's own marker outranks the environment it inherited."""
    revision = 'a' * 40
    (tmp_path / 'BUILD_REVISION').write_text(revision + '\n', encoding='utf-8')
    monkeypatch.setattr(sys, '_MEIPASS', str(tmp_path), raising=False)
    monkeypatch.setenv('TOFU_BUILD_REVISION', 'b' * 40)
    monkeypatch.setattr(build_identity, '_checkout_revision',
                        lambda: 'c' * 40)

    assert build_identity.build_revision() == revision


def test_a_builder_can_declare_the_revision_of_a_git_less_snapshot(
        monkeypatch, tmp_path):
    """git-archive snapshots have no .git; the build states the commit."""
    monkeypatch.delattr(sys, '_MEIPASS', raising=False)
    monkeypatch.setenv('TOFU_BUILD_REVISION', 'd' * 40)
    monkeypatch.setattr(build_identity, '_checkout_revision',
                        lambda: 'e' * 40)

    assert build_identity.build_revision() == 'd' * 40


def test_a_source_checkout_reports_its_own_head(monkeypatch):
    monkeypatch.delattr(sys, '_MEIPASS', raising=False)
    monkeypatch.delenv('TOFU_BUILD_REVISION', raising=False)
    monkeypatch.setattr(build_identity, '_checkout_revision',
                        lambda: 'f' * 40)

    assert build_identity.build_revision() == 'f' * 40


def test_an_unknown_revision_is_empty_not_a_stale_guess(monkeypatch):
    monkeypatch.delattr(sys, '_MEIPASS', raising=False)
    monkeypatch.delenv('TOFU_BUILD_REVISION', raising=False)
    monkeypatch.setattr(build_identity, '_checkout_revision', lambda: '')

    assert build_identity.build_revision() == ''


def test_the_marker_writer_round_trips(tmp_path):
    assert build_identity.write_build_revision(
        str(tmp_path), 'abc123') == str(tmp_path / 'BUILD_REVISION')
    assert (tmp_path / 'BUILD_REVISION').read_text(encoding='utf-8') == (
        'abc123\n')


def test_the_frozen_spec_ships_the_revision_marker():
    spec = (Path(__file__).resolve().parents[2] / 'tofu.spec').read_text(
        encoding='utf-8')
    assert '_write_build_revision' in spec
    assert "BUILD_REVISION" in spec
    assert "_candidate_datas.append((_BUILD_REVISION_FILE, '.'))" in spec
