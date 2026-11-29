"""The sync-verification benchmark's fixture is synthetic and auditable."""

from __future__ import annotations

import importlib.util
import json
from pathlib import Path

import pytest

pytestmark = pytest.mark.unit


def _benchmark():
    path = Path(__file__).resolve().parents[2] / 'benchmarks' / 'tofudb_sync_verify.py'
    spec = importlib.util.spec_from_file_location('tofudb_sync_verify_measure', path)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_fixture_has_unique_scoped_keys_and_exact_synthetic_event_bytes():
    module = _benchmark()
    rows = module.fixture()
    assert len(rows) == module.SYNTHETIC_ROWS
    assert [(row['tenant_id'], row['owner_user_id'], row['conversation_id'], row['sync_sequence'])
            for row in rows] == [(7, 11, 'synthetic-conversation', sequence)
                                 for sequence in range(1, len(rows) + 1)]
    for row in rows:
        event = json.loads(bytes.fromhex(row['event_json_hex']))
        assert event['conversationId'] == row['conversation_id']
        assert event['syncSeq'] == row['sync_sequence']
        assert event['occurredAt'] == row['created_at_ms']
        assert event['payload']['text'].startswith('合成')


def test_quantiles_use_nearest_rank_on_all_raw_samples():
    module = _benchmark()
    values = list(range(32, 0, -1))
    assert module.percentile(values, .50) == 16
    assert module.percentile(values, .95) == 31
