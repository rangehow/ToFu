"""Regression pins for the 2026-08-23 storage availability incident family."""

from __future__ import annotations

import orjson
import pytest

from lib.storage.errors import StorageError


pytestmark = [pytest.mark.unit, pytest.mark.usefixtures('chat_sidecar')]
pytest_plugins = ('tests._chat_sidecar',)


def test_task_result_summary_never_returns_heavy_values(chat_sidecar):
    from lib.storage import get_storage_client

    client = get_storage_client(write=True)
    for index, status in enumerate(('done', 'running', 'running')):
        client.command(
            'record.put', {
                'namespace': 'task_results',
                'key': f'incident-summary-{index}',
                'value': {
                    'task_id': f'incident-summary-{index}',
                    'conv_id': 'incident-conv',
                    'user_id': 1,
                    'status': status,
                    'created_at': 100 + index,
                    'completed_at': 200 + index,
                    'content': 'x' * (1024 * 1024),
                    'thinking': 'never cross the summary wire',
                },
            },
            f'incident-summary-put-{index}',
        )
    client.command(
        'record.put', {
            'namespace': 'task_results',
            'key': 'incident-summary-foreign',
            'value': {
                'task_id': 'incident-summary-foreign',
                'conv_id': 'incident-conv',
                'user_id': 2,
                'status': 'running',
                'created_at': 999,
                'completed_at': 999,
            },
        },
        'incident-summary-put-foreign',
    )

    result = client.query(
        'task_results.summary_list', {
            'conv_id': 'incident-conv',
            'user_id': 1,
            'status': 'running',
            'limit': 10,
            'scan_limit': 1000,
            'order_by': 'created_at_desc',
        }, deadline=30)

    assert [row['key'] for row in result['records']] == [
        'incident-summary-2', 'incident-summary-1']
    assert all('value' not in row and 'content' not in row
               for row in result['records'])
    assert len(orjson.dumps(result)) < 4096


def test_task_result_checkpoint_replays_from_authority_without_receipt():
    from lib.storage import get_storage_client

    client = get_storage_client(write=True)
    payload = {
        'key': 'incident-natural-checkpoint',
        'value': {
            'task_id': 'incident-natural-checkpoint',
            'status': 'running',
            'content': 'same committed projection',
        },
        'expected_version': 0,
    }
    first = client.command(
        'task_results.checkpoint', payload, 'checkpoint-first')
    # A different/absent command id proves replay comes from the authority
    # value comparison, not the permanent command-receipt table.
    replay = client.command('task_results.checkpoint', payload, None)
    assert replay == first
    assert client.query('record.get', {
        'namespace': 'task_results',
        'key': payload['key'],
    })['version'] == 1

    advanced = client.command('task_results.checkpoint', {
        **payload,
        'value': {**payload['value'], 'content': 'newer projection'},
        'expected_version': 1,
    }, None)
    assert advanced['version'] == 2
    with pytest.raises(StorageError) as stale:
        client.command('task_results.checkpoint', payload, None)
    assert stale.value.code == 'database_conflict'


def test_watch_updates_can_cycle_back_to_an_earlier_value():
    from lib.conversations.project_brain import (
        add_watch_item,
        update_watch_item,
        watch_projection,
    )

    project = '/incident/watch-receipts'
    item = add_watch_item(
        project, kind='concern', text='A', user_id=1)
    item_id = item['id']
    assert update_watch_item(
        project, item_id, user_id=1, text='B')['text'] == 'B'
    assert update_watch_item(
        project, item_id, user_id=1, text='A')['text'] == 'A'
    assert update_watch_item(
        project, item_id, user_id=1, text='B')['text'] == 'B'
    current = next(
        row for row in watch_projection(project, user_id=1)['items']
        if row['id'] == item_id)
    assert current['text'] == 'B'

    assert update_watch_item(
        project, item_id, user_id=1, status='resolved')['status'] == 'resolved'
    assert update_watch_item(
        project, item_id, user_id=1, status='active')['status'] == 'active'
    assert update_watch_item(
        project, item_id, user_id=1, status='resolved')['status'] == 'resolved'
    current = next(
        row for row in watch_projection(project, user_id=1)['items']
        if row['id'] == item_id)
    assert current['status'] == 'resolved'
