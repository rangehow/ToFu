"""Migration progress sink: atomic, bounded and free of row content."""

from __future__ import annotations

import json

import pytest

from lib.storage_authority_sql.migration import tofudb_migration_import as importer

pytestmark = pytest.mark.unit


def test_progress_sink_publishes_domain_counts_atomically(tmp_path, monkeypatch):
    target = tmp_path / 'progress.json'
    monkeypatch.setattr(importer, '_PROGRESS_FILE', target)
    monkeypatch.setattr(importer, '_PROGRESS_DOMAIN_INDEX',
                        {'storage_events': 2})
    monkeypatch.setattr(importer, '_PROGRESS_DOMAIN_COUNT', 10)
    monkeypatch.setattr(importer, '_PROGRESS_LAST_WRITE', 0.0)
    importer._progress('storage_events', rows=4, total=10, complete=True)
    value = json.loads(target.read_text(encoding='utf-8'))
    assert value == {
        'domain': 'storage_events',
        'index': 2,
        'domains': 10,
        'rows': 4,
        'total': 10,
        'complete': True,
        'updatedAt': value['updatedAt'],
    }
    assert not (tmp_path / 'progress.json.tmp').exists()
