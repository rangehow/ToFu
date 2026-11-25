"""Storage status names the engine bytes that serve, without probing.

Operators could already see backend/transport/pid/liveness, but not *which*
engine build answers: after an out-of-band artifact replacement or an
unexpectedly old deploy, `/api/ready` was silent and only
`scripts/check_tofudb_engine_drift.py` could tell. The identity is captured
where the artifact is admitted (content pin + source checks already read it)
and published from memory, so `status()` keeps its contract of never doing I/O.
"""
from __future__ import annotations

import json

import pytest

from lib.storage import supervisor as supervisor_mod
from lib.storage.supervisor import StorageSupervisor

pytestmark = pytest.mark.unit


class _LiveProcess:
    pid = 4242

    def poll(self):
        return None


def _supervisor(tmp_path, *, identity=None):
    supervisor = StorageSupervisor(project_root=tmp_path, backend='tofudb')
    supervisor._process = _LiveProcess()
    supervisor._client = object()
    supervisor._ready_backend = 'tofudb'
    supervisor._endpoint_port = 5
    supervisor._native_engine_identity = identity
    return supervisor


def _write_record(directory, fields):
    (directory / 'build.json').write_text(json.dumps(fields), encoding='utf-8')


def test_build_identity_keeps_only_known_nonempty_string_fields(tmp_path):
    _write_record(tmp_path, {
        'source_sha256': 'a' * 64, 'source_head': 'deadbeef',
        'binary_sha256': 'b' * 64, 'library_sha256': '',
        'storage_contract_sha256': 'c' * 64, 'certification': 'engine-certified',
        'deployment_utc': '2026-11-25T00:00:00Z', 'unknown': 'x', 'count': 3,
    })
    identity = supervisor_mod._tofudb_build_identity(str(tmp_path / 'tofu-db'))
    assert identity == {
        'source_sha256': 'a' * 64, 'source_head': 'deadbeef',
        'binary_sha256': 'b' * 64, 'storage_contract_sha256': 'c' * 64,
        'certification': 'engine-certified',
    }


@pytest.mark.parametrize('payload', [None, b'not json', b'[]', b'"text"'])
def test_build_identity_absent_or_malformed_is_empty_not_an_error(tmp_path, payload):
    if payload is not None:
        (tmp_path / 'build.json').write_bytes(payload)
    assert supervisor_mod._tofudb_build_identity(str(tmp_path / 'tofu-db')) == {}


def test_build_identity_refuses_an_oversized_record(tmp_path):
    (tmp_path / 'build.json').write_bytes(
        b'{"source_sha256":"' + b'a' * supervisor_mod.MAX_TOFUDB_PROVENANCE_BYTES + b'"}')
    assert supervisor_mod._tofudb_build_identity(str(tmp_path / 'tofu-db')) == {}


def test_status_publishes_the_admitted_identity_from_memory(tmp_path):
    _write_record(tmp_path, {'source_sha256': 'a' * 64, 'source_head': 'deadbeef'})
    identity = {'executable_sha256': 'd' * 64, 'transport': 'daemon',
                **supervisor_mod._tofudb_build_identity(str(tmp_path / 'tofu-db'))}
    supervisor = _supervisor(tmp_path, identity=identity)
    first = supervisor.status()
    assert first['ready'] is True and first['backend'] == 'tofudb'
    assert first['engine'] == identity
    # The record is provenance, not the authority: later status calls answer
    # from the admitted identity even when the deployment file is gone.
    (tmp_path / 'build.json').unlink()
    assert supervisor.status()['engine'] == identity


def test_status_omits_the_engine_identity_when_nothing_serves(tmp_path):
    supervisor = _supervisor(tmp_path, identity={'transport': 'daemon'})
    supervisor._process = None
    supervisor._client = None
    status = supervisor.status()
    assert status['ready'] is False
    assert 'engine' not in status


def test_provenance_note_still_names_the_deployment_record(tmp_path):
    _write_record(tmp_path, {'source_head': 'deadbeef', 'deployment_utc': 'then',
                             'certification': 'cert', 'source_sha256': 'a' * 64})
    note = supervisor_mod._tofudb_provenance_note(str(tmp_path / 'tofu-db'))
    assert 'source_head=deadbeef' in note and 'certification=cert' in note
    assert 'source_sha256' not in note
    (tmp_path / 'build.json').unlink()
    assert supervisor_mod._tofudb_provenance_note(str(tmp_path / 'tofu-db')) == ''
