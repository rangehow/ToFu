"""Provider catalogue rows become chat supply only when the provider says so."""

from __future__ import annotations

import pytest

from lib.model_info.catalog_supply import eligible_catalog_rows, row_is_chat_supply

pytestmark = pytest.mark.unit


def test_chat_face_with_a_paid_plan_is_supply():
    assert row_is_chat_supply({
        'model_id': 'deepseek-v4.1-flash',
        'declared_type': 'chat',
        'api_faces': ['chat-completions'],
        'included_in_plans': ['go', 'go-plus'],
    })


def test_non_chat_type_or_face_is_not_chat_supply():
    assert not row_is_chat_supply({
        'model_id': 'text-embedding-3-small',
        'declared_type': 'embedding',
        'api_faces': ['embeddings'],
    })
    assert not row_is_chat_supply({
        'model_id': 'gemini-decision-1',
        'declared_type': 'decision',
        'api_faces': ['systemone'],
    })
    # A face-only declaration is enough evidence too.
    assert not row_is_chat_supply({
        'model_id': 'rerank-x',
        'api_faces': ['rerank'],
    })


def test_free_tier_row_outside_every_paid_plan_is_not_supply():
    assert not row_is_chat_supply({
        'model_id': 'beam-free',
        'declared_type': 'chat',
        'api_faces': ['chat-completions'],
        'included_in_plans': [],
    })


def test_unknown_face_names_fail_open():
    assert row_is_chat_supply({
        'model_id': 'future-chat',
        'api_faces': ['vendor-native-rpc'],
    })


def test_rows_without_provider_declarations_stay_eligible():
    assert row_is_chat_supply({'model_id': 'plain-relay-model'})
    assert not row_is_chat_supply({'model_id': ''})
    assert not row_is_chat_supply(None)


def test_partial_listing_yields_exactly_its_usable_rows_in_order():
    rows = [
        {'model_id': 'a-chat', 'declared_type': 'chat',
         'api_faces': ['chat-completions'], 'included_in_plans': ['go']},
        {'model_id': 'b-free', 'declared_type': 'chat',
         'api_faces': ['chat-completions'], 'included_in_plans': []},
        {'model_id': 'c-embed', 'declared_type': 'embedding',
         'api_faces': ['embeddings']},
        {'model_id': 'd-chat', 'declared_type': 'chat',
         'api_faces': ['chat-completions'], 'included_in_plans': ['go']},
    ]
    assert [row['model_id'] for row in eligible_catalog_rows(rows)] == [
        'a-chat', 'd-chat']