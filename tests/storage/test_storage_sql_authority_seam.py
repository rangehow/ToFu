"""Replacement SQL authorities require explicit injection; SQLite auto-selects Rust when built."""

from __future__ import annotations

import json
import os
from pathlib import Path
import sys

import pytest

from lib.storage import StorageSupervisor
import lib.storage.supervisor as supervisor_mod
from scripts.storagectl import main

pytestmark = pytest.mark.unit


def _make_executable(path: Path) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text('#!/bin/sh\nexit 0\n', encoding='utf-8')
    path.chmod(0o755)
    return path


@pytest.mark.parametrize('backend', ['sqlite', 'postgres', None])
def test_supervisor_ignores_inherited_test_binary(tmp_path, monkeypatch, backend):
    monkeypatch.setenv('TOFU_TEST_SQL_AUTHORITY_BIN', str(tmp_path / 'not-an-authority'))
    assert StorageSupervisor(
        project_root=tmp_path, backend=backend,
    )._sql_authority_command is None
    assert StorageSupervisor(connection_file='')._sql_authority_command is None


def test_maintenance_ignores_inherited_test_binary(tmp_path, monkeypatch, capsys):
    monkeypatch.setenv('TOFU_TEST_SQL_AUTHORITY_BIN', str(tmp_path / 'not-an-authority'))
    monkeypatch.setenv('TOFU_STORAGE_CONNECTION_FILE', '')

    assert main([
        '--backend', 'sqlite', '--project-root', str(tmp_path), 'status',
    ]) == 0
    assert json.loads(capsys.readouterr().out)['backend'] == 'sqlite'


def test_explicit_replacement_requires_a_sqlite_test_root(tmp_path, monkeypatch):
    monkeypatch.setenv('TOFU_TEST_SQL_AUTHORITY_BIN', str(tmp_path / 'not-an-authority'))
    with pytest.raises(ValueError, match='explicit test project root'):
        StorageSupervisor(sql_authority_command=('/opt/x', 'serve'), connection_file='')
    for backend in ('postgres', 'tofudb', None):
        with pytest.raises(ValueError, match='sqlite backend'):
            StorageSupervisor(
                project_root=tmp_path, backend=backend,
                sql_authority_command=('/opt/x', 'serve'))
    command = ['/opt/x', 'serve']
    selected = StorageSupervisor(
        project_root=tmp_path, backend='sqlite', sql_authority_command=command)
    command[0] = '/opt/changed'
    assert selected._sql_authority_command == ('/opt/x', 'serve')


def test_default_sqlite_authority_selects_release_binary_when_present(tmp_path, monkeypatch):
    checkout = tmp_path / 'checkout'
    release_binary = _make_executable(
        checkout / 'packages/tofu-sql-authority/target/release'
        / supervisor_mod._sql_authority_binary_name()
    )
    decoy_test_binary = _make_executable(tmp_path / 'decoy-test-authority')
    monkeypatch.setattr(supervisor_mod, '_sql_authority_checkout_root', lambda: checkout)
    monkeypatch.setattr(supervisor_mod.shutil, 'which', lambda _name: None)
    monkeypatch.setenv('TOFU_TEST_SQL_AUTHORITY_BIN', str(decoy_test_binary))
    monkeypatch.delenv('TOFU_STORAGE_NATIVE_CHECKPOINT', raising=False)

    project = tmp_path / 'project'
    project.mkdir()
    supervisor = StorageSupervisor(project_root=project, backend='sqlite', connection_file='')
    assert supervisor._resolve_sql_authority_command('sqlite') == [
        str(release_binary.resolve()), '--root', str(project.resolve()),
    ]

    # Production launch (project_root=None) passes the resolved runtime authority root.
    production = StorageSupervisor(backend='sqlite', connection_file='')
    assert production._resolve_sql_authority_command('sqlite') == [
        str(release_binary.resolve()), '--root', str(production._native_data_directory().parent),
    ]


def test_default_sqlite_authority_selects_path_and_fails_closed_when_absent(tmp_path, monkeypatch):
    checkout = tmp_path / 'empty-checkout'
    checkout.mkdir()
    decoy_test_binary = _make_executable(tmp_path / 'decoy-test-authority')
    monkeypatch.setattr(supervisor_mod, '_sql_authority_checkout_root', lambda: checkout)
    monkeypatch.setenv('TOFU_TEST_SQL_AUTHORITY_BIN', str(decoy_test_binary))
    monkeypatch.delenv('TOFU_STORAGE_NATIVE_CHECKPOINT', raising=False)

    path_binary = _make_executable(tmp_path / 'bin' / supervisor_mod._sql_authority_binary_name())
    monkeypatch.setattr(supervisor_mod.shutil, 'which', lambda _name: str(path_binary))

    supervisor = StorageSupervisor(project_root=tmp_path, backend='sqlite', connection_file='')
    assert supervisor._resolve_sql_authority_command('sqlite') == [
        str(path_binary.resolve()), '--root', str(tmp_path.resolve()),
    ]

    # Without checkout release build or PATH binary, SQLite fails closed (never falls back to Python or TOFU_TEST_SQL_AUTHORITY_BIN).
    monkeypatch.setattr(supervisor_mod.shutil, 'which', lambda _name: None)
    with pytest.raises(RuntimeError, match='tofu-sql-authority'):
        supervisor._resolve_sql_authority_command('sqlite')


def test_explicit_sql_authority_command_overrides_default_rust_binary(tmp_path, monkeypatch):
    checkout = tmp_path / 'checkout'
    _make_executable(
        checkout / 'packages/tofu-sql-authority/target/release'
        / supervisor_mod._sql_authority_binary_name()
    )
    monkeypatch.setattr(supervisor_mod, '_sql_authority_checkout_root', lambda: checkout)
    monkeypatch.delenv('TOFU_STORAGE_NATIVE_CHECKPOINT', raising=False)

    python_oracle = (sys.executable, '-m', 'lib.storage_authority_sql')
    supervisor = StorageSupervisor(
        project_root=tmp_path,
        backend='sqlite',
        connection_file='',
        sql_authority_command=python_oracle,
    )
    assert supervisor._resolve_sql_authority_command('sqlite') == list(python_oracle)


def test_postgres_prefers_rust_binary_with_python_fallback_and_sqlite_uses_rust(tmp_path, monkeypatch):
    checkout = tmp_path / 'checkout'
    release_binary = _make_executable(
        checkout / 'packages/tofu-sql-authority/target/release'
        / supervisor_mod._sql_authority_binary_name()
    )
    monkeypatch.setattr(supervisor_mod, '_sql_authority_checkout_root', lambda: checkout)
    monkeypatch.setattr(supervisor_mod.shutil, 'which', lambda _name: None)
    monkeypatch.delenv('TOFU_STORAGE_NATIVE_CHECKPOINT', raising=False)

    pg_supervisor = StorageSupervisor(project_root=tmp_path, backend='postgres', connection_file='')
    assert pg_supervisor._resolve_sql_authority_command('postgres') == [
        str(release_binary.resolve()), '--backend', 'postgres', '--root', str(tmp_path.resolve()),
    ]
    pg_production = StorageSupervisor(backend='postgres', connection_file='')
    assert pg_production._resolve_sql_authority_command('postgres') == [
        str(release_binary.resolve()), '--backend', 'postgres', '--root',
        str(pg_production._native_data_directory().parent),
    ]

    sqlite_supervisor = StorageSupervisor(project_root=tmp_path, backend='sqlite', connection_file='')
    assert sqlite_supervisor._resolve_sql_authority_command('sqlite') == [
        str(release_binary.resolve()), '--root', str(tmp_path.resolve()),
    ]

    # Native checkpoint control is ported to Rust; configured SQLite launches stay on tofu-sql-authority.
    monkeypatch.setenv('TOFU_STORAGE_NATIVE_CHECKPOINT', '{}')
    assert sqlite_supervisor._resolve_sql_authority_command('sqlite') == [
        str(release_binary.resolve()), '--root', str(tmp_path.resolve()),
    ]

    monkeypatch.setenv('TOFU_STORAGE_NATIVE_CHECKPOINT', '')
    assert sqlite_supervisor._resolve_sql_authority_command('sqlite') == [
        str(release_binary.resolve()), '--root', str(tmp_path.resolve()),
    ]

    # When no Rust binary is available, PostgreSQL falls back cleanly to Python while SQLite fails closed.
    empty_checkout = tmp_path / 'empty'
    empty_checkout.mkdir()
    monkeypatch.setattr(supervisor_mod, '_sql_authority_checkout_root', lambda: empty_checkout)
    assert pg_supervisor._resolve_sql_authority_command('postgres') == [
        sys.executable, '-m', 'lib.storage_authority_sql',
    ]
    with pytest.raises(RuntimeError, match='tofu-sql-authority'):
        sqlite_supervisor._resolve_sql_authority_command('sqlite')
