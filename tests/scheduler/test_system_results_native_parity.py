"""Native scheduler system-result formatting matches executor semantics."""
from __future__ import annotations

import json

import pytest

from lib.scheduler import manager

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(manager._native is None,
                       reason='native scheduler extension absent'),
]


def test_storage_backup_result():
    summary = {'ok': True, 'backup': 'b', 'manifest': 'm', 'bytes': 3 * 1024 * 1024}
    assert manager._native.format_storage_backup(summary) == (
        'backup ok: b (3.0 MiB; manifest m)')
    for invalid in (
        {'ok': False, 'backup': 'b', 'manifest': 'm', 'bytes': 0},
        {'ok': True, 'backup': '', 'manifest': 'm', 'bytes': 0},
        {'ok': True, 'backup': 'b', 'manifest': ' ', 'bytes': 0},
        {'ok': True, 'backup': 'b', 'manifest': 'm', 'bytes': -1},
        {'ok': True, 'backup': 'b', 'manifest': 'm', 'bytes': True},
        {'ok': True, 'backup': 'b', 'manifest': 'm', 'bytes': '1'},
    ):
        with pytest.raises(RuntimeError):
            manager._native.format_storage_backup(invalid)


def test_storage_reclaim_result():
    assert manager._native.format_storage_reclaim({
        'reclaimed': 2, 'reclaimed_bytes': 1024 * 1024,
        'epochs_completed': 3, 'epoch_in_progress': True,
    }) == ('reclaim requested: 2 blocks (1.0 MiB) freed over 3 passes since '
          'the storage engine started; a pass is running')
    with pytest.raises(RuntimeError):
        manager._native.format_storage_reclaim('bad')


def test_reserve_reclaim_result():
    assert manager._native.format_reserve_reclaim({
        'reclaimed': 2, 'candidates': 3, 'reclaimed_micro': 4, 'errors': 5,
    }) == 'reclaimed 2/3 hold(s), 4µ (errors=5)'


def test_daily_report_and_sorted_json():
    summary = {'ok': True, 'b': '中', 'a': 1}
    assert manager._native.daily_report_result(summary) == (
        True, json.dumps(summary, ensure_ascii=False, sort_keys=True))
    assert manager._native.sorted_json_result(summary) == json.dumps(
        summary, sort_keys=True)
