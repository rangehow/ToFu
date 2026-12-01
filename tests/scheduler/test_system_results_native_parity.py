"""Rust scheduler system-result formatting via tofu-scheduler-cli."""
from __future__ import annotations

import json

import pytest

from lib.scheduler import _rust_bridge

pytestmark = [pytest.mark.unit]


def test_storage_backup_result():
    summary = {'ok': True, 'backup': 'b', 'manifest': 'm', 'bytes': 3 * 1024 * 1024}
    assert _rust_bridge.call('manager.format_storage_backup', {'summary': summary}) == (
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
            _rust_bridge.call('manager.format_storage_backup', {'summary': invalid})


def test_storage_reclaim_result():
    assert _rust_bridge.call('manager.format_storage_reclaim', {'result': {
        'reclaimed': 2, 'reclaimed_bytes': 1024 * 1024,
        'epochs_completed': 3, 'epoch_in_progress': True,
    }}) == ('reclaim requested: 2 blocks (1.0 MiB) freed over 3 passes since '
           'the storage engine started; a pass is running')
    with pytest.raises(RuntimeError):
        _rust_bridge.call('manager.format_storage_reclaim', {'result': 'bad'})


def test_reserve_reclaim_result():
    assert _rust_bridge.call('manager.format_reserve_reclaim', {'result': {
        'reclaimed': 2, 'candidates': 3, 'reclaimed_micro': 4, 'errors': 5,
    }}) == 'reclaimed 2/3 hold(s), 4µ (errors=5)'


def test_daily_report_and_sorted_json():
    summary = {'ok': True, 'b': '中', 'a': 1}
    ok, text = _rust_bridge.call('manager.daily_report_result', {'summary': summary})
    assert (ok, text) == (
        True, json.dumps(summary, ensure_ascii=False, sort_keys=True))
    assert _rust_bridge.call('manager.sorted_json_result', {'summary': summary}) == json.dumps(
        summary, sort_keys=True)
