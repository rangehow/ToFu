"""One default authority and one safe upgrade path (docs/STORAGE.md).

Executable specification of ``runtime_guards.load_deployment_configuration``:

- a fresh installation selects the native TofuDB default;
- an existing SQLite authority with content keeps serving SQLite and reports
  ``storage_migration_required`` so Settings -> Database can run the certified
  import; startup never creates or writes a native authority over it;
- a native authority with content keeps the native selection;
- an explicit ``TOFU_PERSONAL_STORAGE_BACKEND`` always wins;
- distributed mode stays PostgreSQL.
"""

from __future__ import annotations

from pathlib import Path

import pytest

import runtime_guards as guards

pytestmark = pytest.mark.unit


def _write_sqlite(data_dir: Path) -> Path:
    data_dir.mkdir(parents=True, exist_ok=True)
    database = data_dir / 'tofu.db'
    database.write_bytes(b'SQLite format 3\x00' + b'x' * 64)
    return database


def _write_native(data_dir: Path, *, files: bool = True) -> Path:
    authority = data_dir / 'tofudb-authority'
    (authority / 'blocks' / '00').mkdir(parents=True, exist_ok=True)
    (authority / 'payload-segments').mkdir(parents=True, exist_ok=True)
    (authority / 'active.wal').write_bytes(b'')
    if files:
        (authority / 'blocks' / '00' / 'block.blk').write_bytes(b'block')
    return authority


def _select(tmp_path: Path, environment: dict[str, str] | None = None):
    return guards.load_deployment_configuration(
        environment or {}, data_dir=tmp_path / 'data')


def test_fresh_installation_selects_the_native_default(tmp_path):
    config = _select(tmp_path)

    assert config.storage_backend == 'tofudb'
    assert config.storage_backend_source == 'default'
    assert config.storage_migration_required is False


def test_existing_sqlite_data_stays_readable_and_requires_migration(tmp_path):
    database = _write_sqlite(tmp_path / 'data')

    config = _select(tmp_path)

    assert config.storage_backend == 'sqlite'
    assert config.personal_storage_backend == 'sqlite'
    assert config.storage_backend_source == 'legacy_sqlite'
    assert config.storage_migration_required is True
    # Selection is read-only: it never creates the native authority it would
    # otherwise write into and never touches the old database.
    assert not (tmp_path / 'data' / 'tofudb-authority').exists()
    assert database.read_bytes().startswith(b'SQLite format 3')


def test_a_sqlite_wal_without_a_main_file_still_requires_migration(tmp_path):
    data_dir = tmp_path / 'data'
    data_dir.mkdir(parents=True)
    (data_dir / 'tofu.db').write_bytes(b'')
    (data_dir / 'tofu.db-wal').write_bytes(b'WAL')

    config = _select(tmp_path)

    assert config.storage_backend == 'sqlite'
    assert config.storage_migration_required is True


def test_an_existing_native_authority_keeps_the_native_selection(tmp_path):
    _write_native(tmp_path / 'data')
    _write_sqlite(tmp_path / 'data')

    config = _select(tmp_path)

    assert config.storage_backend == 'tofudb'
    assert config.storage_backend_source == 'default'
    assert config.storage_migration_required is False


def test_init_only_native_authority_does_not_hide_existing_sqlite_data(tmp_path):
    _write_native(tmp_path / 'data', files=False)
    _write_sqlite(tmp_path / 'data')

    config = _select(tmp_path)

    assert config.storage_backend == 'sqlite'
    assert config.storage_migration_required is True


@pytest.mark.parametrize('backend', ['sqlite', 'tofudb'])
def test_explicit_backend_override_always_wins(tmp_path, backend):
    _write_sqlite(tmp_path / 'data')

    config = _select(tmp_path, {'TOFU_PERSONAL_STORAGE_BACKEND': backend})

    assert config.storage_backend == backend
    assert config.storage_backend_source == 'explicit'
    assert config.storage_migration_required is False


def test_explicit_backend_rejects_unknown_values(tmp_path):
    with pytest.raises(RuntimeError, match='must be sqlite or tofudb'):
        _select(tmp_path, {'TOFU_PERSONAL_STORAGE_BACKEND': 'postgres'})


def test_distributed_mode_stays_postgres(tmp_path):
    postgres = tmp_path / 'postgres-dsn'
    redis = tmp_path / 'redis-url'
    postgres.write_text(
        'postgresql://tofu:secret@db.example/tofu?sslmode=verify-full',
        encoding='utf-8')
    redis.write_text('rediss://:secret@redis.example:6380/0', encoding='utf-8')

    config = guards.load_deployment_configuration({
        'TOFU_DEPLOYMENT_MODE': 'distributed',
        'TOFU_DISTRIBUTED_PREVIEW_MODE': 'read-only',
        'TOFU_PROCESS_ROLE': 'worker',
        'TOFU_POSTGRES_DSN_FILE': str(postgres),
        'TOFU_REDIS_URL_FILE': str(redis),
        'TOFU_REPLICA_ID': 'worker-0.zone-a',
    }, data_dir=tmp_path / 'data')

    assert config.storage_backend == 'postgres'
    assert config.storage_backend_source == 'distributed'
    assert config.storage_migration_required is False


def test_partial_environment_reads_the_process_data_root(tmp_path, monkeypatch):
    monkeypatch.setenv('TOFU_DATA_DIR', str(tmp_path))
    _write_sqlite(tmp_path / 'data')

    # An explicit deploy-parsing environment (no data-layout keys) must read
    # the same authority the process does, not a fresh checkout guess.
    assert guards.storage_data_directory({}) == tmp_path / 'data'
    config = guards.load_deployment_configuration({})
    assert config.storage_backend == 'sqlite'
    assert config.storage_migration_required is True


def test_default_backend_value_is_defined_once_in_this_owner():
    assert guards.PERSONAL_STORAGE_DEFAULT_BACKEND == 'tofudb'
