"""The certification lane selects its own engine without inheriting launcher secrets.

These specifications intercept the pytest child and the engine identity probe;
no engine, database, certification record, or server is started.
"""
from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
from types import SimpleNamespace

import pytest

from lib.project_mod import landing_verification
from scripts.engine_certification import checkout_tasks
from serverctl_pkg import native_engine
from tests.conftest import _configure_explicit_test_engine


pytestmark = pytest.mark.unit
ROOT = Path(__file__).resolve().parents[2]


def _capture_lane(monkeypatch, candidate, *, workers='0'):
    # The launcher's competing selections and credentials must not reach pytest.
    for name, value in {
        'TOFU_TEST_TOFUDB_BIN': '/host/other-engine',
        'TOFUDB_BIN': '/host/live-engine',
        'TOFUDB_EXPECTED_SHA256': 'f' * 64,
        'TOFUDB_DIFFERENTIAL_BIN': '/host/other-differential',
        'TOFU_STORAGE_TOKEN': 'synthetic-storage-secret',
        'SYNTHETIC_API_KEY': 'synthetic-provider-secret',
        'TOFU_PERSONAL_STORAGE_BACKEND': 'tofudb',
    }.items():
        monkeypatch.setenv(name, value)
    # Snapshot the real canonical environment, not a mock of its allowlist.
    expected = landing_verification._test_environment()
    expected['PYTHONPATH'] = str(ROOT)
    if candidate:
        expected['TOFU_TEST_TOFUDB_BIN'] = candidate
    captured = {}

    def fake_child(argv, **kwargs):
        captured.update(argv=argv, **kwargs)
        return 37

    # lane._import_from changes sys.path; restore it even if an assertion fails.
    monkeypatch.syspath_prepend(str(ROOT))
    monkeypatch.setattr(checkout_tasks.subprocess, 'call', fake_child)
    result = checkout_tasks.lane(ROOT, candidate, '/synthetic/report.xml', workers, ['-q', 'tests/synthetic'])
    return result, captured, expected


@pytest.mark.parametrize('candidate', [
    '/synthetic-only/candidate-tofu-db',
    './relative path/tofu-db',
    '~/unexpanded path/tofu-db',
    '',
])
def test_lane_passes_only_its_own_exact_candidate_after_sanitization(monkeypatch, candidate):
    result, captured, expected = _capture_lane(monkeypatch, candidate, workers='6')
    assert result == 37
    assert captured['env'] == expected
    assert captured['cwd'] == str(ROOT)
    assert captured['start_new_session'] is True
    assert captured['argv'][-4:] == ['-n', '6', '-q', 'tests/synthetic']
    for key in ('TOFUDB_BIN', 'TOFUDB_EXPECTED_SHA256', 'TOFUDB_DIFFERENTIAL_BIN',
                'TOFU_STORAGE_TOKEN', 'SYNTHETIC_API_KEY'):
        assert key not in captured['env']


@pytest.mark.parametrize('matches', [True, False])
def test_lane_candidate_drives_real_source_match_and_never_falls_back(tmp_path, monkeypatch, matches):
    # The fingerprint is computed by the real owner for this checkout.  The
    # stand-in answers build-info entirely in memory and is never executed.
    fingerprint = native_engine.source_fingerprint(ROOT)
    assert fingerprint
    candidate = tmp_path / 'candidate with spaces'
    candidate.write_bytes(b'synthetic candidate, never executable code')
    candidate.chmod(0o755)
    raw = str(tmp_path / 'unused-dir' / '..' / candidate.name)
    result, captured, expected = _capture_lane(monkeypatch, raw)
    assert result == 37
    child_environment = captured['env']
    assert child_environment == expected
    probes = []

    def fake_identity(command, **kwargs):
        probes.append(command)
        identity = fingerprint if matches else ('0' if fingerprint[0] != '0' else '1') + fingerprint[1:]
        return SimpleNamespace(stdout=json.dumps({
            'format': 'tofu-db-build.v1', 'source_sha256': identity}), stderr='')

    monkeypatch.setattr(native_engine, '_run_streams', fake_identity)
    if not matches:
        with pytest.raises(pytest.UsageError, match='Explicit test engine refused.*does not match'):
            _configure_explicit_test_engine(child_environment)
        assert probes == [[str(candidate.resolve()), '--build-info']]
        assert 'TOFUDB_BIN' not in child_environment
        assert 'TOFUDB_EXPECTED_SHA256' not in child_environment
        return

    _configure_explicit_test_engine(child_environment)
    assert probes == [[str(candidate.resolve()), '--build-info']]
    assert child_environment['TOFU_TEST_TOFUDB_BIN'] == raw
    assert child_environment['TOFUDB_BIN'] == str(candidate.resolve())
    assert child_environment['TOFUDB_DIFFERENTIAL_BIN'] == str(candidate.resolve())
    assert child_environment['TOFUDB_EXPECTED_SHA256'] == hashlib.sha256(candidate.read_bytes()).hexdigest()

    # The real resolver and content-pin check select those exact bytes, not an
    # available default. Avoid its unrelated store compatibility probe.
    import lib.storage.supervisor as supervisor
    monkeypatch.setattr(os, 'environ', child_environment)
    monkeypatch.setattr(supervisor, '_advise_tofudb_engine_staleness', lambda _: None)
    monkeypatch.setattr(supervisor, '_bundled_tofudb_candidates', lambda: pytest.fail('default consulted'))
    assert supervisor._resolve_tofudb_binary() == str(candidate.resolve())


def test_no_candidate_preserves_default_discovery(tmp_path, monkeypatch):
    result, captured, expected = _capture_lane(monkeypatch, '')
    assert result == 37
    environment = captured['env']
    assert environment == expected
    monkeypatch.setattr(native_engine, 'verify_current', lambda *_: pytest.fail('no explicit engine'))
    _configure_explicit_test_engine(environment)
    assert 'TOFU_TEST_TOFUDB_BIN' not in environment
    assert 'TOFUDB_BIN' not in environment
    assert 'TOFUDB_EXPECTED_SHA256' not in environment

    import lib.storage.supervisor as supervisor
    default = tmp_path / 'default-engine'
    default.write_bytes(b'default stand-in')
    default.chmod(0o755)
    monkeypatch.setattr(os, 'environ', environment)
    monkeypatch.setattr(supervisor, '_bundled_tofudb_candidates', lambda: [default])
    monkeypatch.setattr(supervisor, '_advise_tofudb_engine_staleness', lambda _: None)
    assert supervisor._resolve_tofudb_binary() == str(default)
