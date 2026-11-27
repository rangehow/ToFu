"""Chaos fault injection starts only in a fresh private temporary directory."""

import tempfile

import pytest

from tests.chaos.instance import ChaosInstance

pytestmark = pytest.mark.unit


class _BuildReached(Exception):
    pass


@pytest.fixture
def faultfs_root_guard(tmp_path, monkeypatch):
    temporary = tmp_path / 'temporary'
    temporary.mkdir(mode=0o700)
    monkeypatch.setattr(tempfile, 'gettempdir', lambda: str(temporary))

    def build_must_not_run(_instance):
        raise _BuildReached

    # No compiler, service, or preload is launched by these guard tests.
    monkeypatch.setattr(ChaosInstance, '_build_faultfs', build_must_not_run)
    return temporary


def test_faultfs_refuses_a_root_outside_the_temporary_directory(faultfs_root_guard, tmp_path):
    existing = tmp_path / 'simulated-persistent-data'
    existing.mkdir()
    witness = existing / 'keep'
    witness.write_text('synthetic witness')

    with pytest.raises(ValueError, match='temporary'):
        ChaosInstance(existing).start()

    assert witness.read_text() == 'synthetic witness'


def test_faultfs_refuses_the_temporary_directory_itself(faultfs_root_guard):
    with pytest.raises(ValueError, match='temporary'):
        ChaosInstance(faultfs_root_guard).start()


def test_faultfs_refuses_a_root_symlink_outside_temporary(faultfs_root_guard, tmp_path):
    protected = tmp_path / 'simulated-persistent-data'
    protected.mkdir()
    witness = protected / 'keep'
    witness.write_text('synthetic witness')
    alias = faultfs_root_guard / 'alias'
    alias.symlink_to(protected, target_is_directory=True)

    with pytest.raises(ValueError, match='temporary'):
        ChaosInstance(alias).start()

    assert witness.read_text() == 'synthetic witness'


def test_faultfs_refuses_a_nonempty_temporary_root(faultfs_root_guard):
    existing = faultfs_root_guard / 'existing'
    existing.mkdir(mode=0o700)
    witness = existing / 'keep'
    witness.write_text('synthetic witness')

    with pytest.raises(ValueError, match='empty'):
        ChaosInstance(existing).start()

    assert witness.read_text() == 'synthetic witness'


def test_faultfs_refuses_a_preexisting_data_symlink(faultfs_root_guard, tmp_path):
    protected = tmp_path / 'simulated-persistent-data'
    protected.mkdir()
    witness = protected / 'keep'
    witness.write_text('synthetic witness')
    existing = faultfs_root_guard / 'existing'
    existing.mkdir(mode=0o700)
    (existing / 'data').symlink_to(protected, target_is_directory=True)

    with pytest.raises(ValueError, match='empty'):
        ChaosInstance(existing).start()

    assert witness.read_text() == 'synthetic witness'


def test_faultfs_refuses_a_root_that_is_not_private(faultfs_root_guard):
    existing = faultfs_root_guard / 'not-private'
    existing.mkdir(mode=0o700)
    existing.chmod(0o755)

    with pytest.raises(ValueError, match='private'):
        ChaosInstance(existing).start()


def test_faultfs_accepts_a_fresh_private_temporary_root(faultfs_root_guard):
    existing = faultfs_root_guard / 'fresh'
    existing.mkdir(mode=0o700)

    with pytest.raises(_BuildReached):
        ChaosInstance(existing).start()
