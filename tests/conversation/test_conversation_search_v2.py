"""Bounded search-v2 HTTP service and contract tests."""
from __future__ import annotations

import json
from pathlib import Path

import pytest

from lib.conversations.search import search_conversation_page
from lib.storage.errors import StorageError

pytestmark = pytest.mark.unit


def test_contract_limits_are_declared():
    contract = json.loads(Path('contracts/conversation_search_v2.json').read_text())
    assert contract['limits']['pageResults'] == 50
    for key in ('candidateScanPage', 'chunkScanPage', 'chunkScanBatch',
                'cursorBytes', 'sqliteAcceleratorVmSteps'):
        assert int(contract['limits'][key]) > 0


def test_http_service_batches_metadata_and_drops_stale_foreign_ids():
    calls = []

    class Client:
        def query(self, operation, payload):
            calls.append((operation, payload))
            if operation == 'conversation.search':
                return {'items': [{'id': 'unloaded', 'snippet': 'typed needle', 'role': 'user', 'match_field': 'content',
                                   'turn_id': 'turn-9', 'ordinal': 17}, {'id': 'foreign', 'snippet': 'secret'}],
                        'next_cursor': 'next', 'coverage': 'partial', 'coverage_reasons': ['oversize_source']}
            assert payload['user_id'] == 42
            assert payload['include_messages'] is False and payload['settings_keys'] == []
            return [{'metadata': {'id': 'unloaded', 'title': 'Old chat', 'created_at': 1, 'updated_at': 2, 'msg_count': 3, 'rev': 4}}]

    result = search_conversation_page(Client(), user_id=42, query='needle')
    assert len(calls) == 2
    assert [item['id'] for item in result['items']] == ['unloaded']
    assert result['items'][0]['conversation']['title'] == 'Old chat'
    assert result['items'][0]['matchRole'] == 'user'
    assert (result['items'][0]['matchTurnId'], result['items'][0]['matchTurnOrdinal']) == ('turn-9', 17)
    assert result['nextCursor'] == 'next' and result['coverage'] == 'partial'


@pytest.mark.parametrize('hit, expected', [
    ({'match_field': 'title', 'turn_id': None, 'ordinal': None}, (None, None)),
    ({'match_field': 'content'}, (None, None)),
])
def test_http_service_hits_without_a_live_turn_name_none(hit, expected):
    class Client:
        def query(self, operation, payload):
            if operation == 'conversation.search':
                return {'items': [{'id': 'c', 'snippet': '', 'role': None, **hit}],
                        'next_cursor': None, 'coverage': 'ready', 'coverage_reasons': []}
            return [{'metadata': {'id': 'c', 'title': 't'}}]

    item = search_conversation_page(Client(), user_id=1, query='needle')['items'][0]
    assert (item['matchTurnId'], item['matchTurnOrdinal']) == expected


def test_http_service_rejects_a_turn_without_its_ordinal():
    class Client:
        def query(self, operation, payload):
            return {'items': [{'id': 'c', 'turn_id': 'turn-1', 'ordinal': None}],
                    'next_cursor': None} if operation == 'conversation.search' else [
                        {'metadata': {'id': 'c', 'title': 't'}}]

    with pytest.raises(StorageError, match='turn'):
        search_conversation_page(Client(), user_id=1, query='needle')


def test_service_empty_queries_do_not_fetch_storage():
    class Client:
        def query(self, *_args):
            pytest.fail('empty search must not request storage')

    assert search_conversation_page(Client(), user_id=1, query=' ')['items'] == []
    with pytest.raises(ValueError):
        search_conversation_page(Client(), user_id=1, query='x' * 513)


@pytest.mark.parametrize('query', ['abc\x00def', '\x00abcdef'])
def test_nul_query_rejected_at_http_boundary(query):
    with pytest.raises(ValueError, match='NUL'):
        search_conversation_page(None, user_id=1, query=query)
