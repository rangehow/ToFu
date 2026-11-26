"""Per-login request attribution from Tofu's local request records."""
from types import SimpleNamespace

import pytest

from lib.oauth.account_usage import (
    load_account_usage,
    load_subscription_usage,
    summarize_request_records,
    summarize_subscription_records,
)

pytestmark = pytest.mark.unit


class FakeRepository:
    """Metadata catalog plus per-conversation usage, counting hydrations."""

    def __init__(self, conversations):
        # conversation_id → {'witness': (rev, msg_count, updated_at), 'rounds': [...]}
        self.conversations = conversations
        self.hydrations = 0

    def list(self, **kwargs):
        return [{'id': conv_id, 'rev': row['witness'][0],
                 'msg_count': row['witness'][1], 'updated_at': row['witness'][2]}
                for conv_id, row in self.conversations.items()]

    def read_turn_usage_batch(self, conversation_ids, **kwargs):
        for conversation_id in conversation_ids:
            self.hydrations += 1
            row = self.conversations.get(conversation_id)
            yield conversation_id, SimpleNamespace(turns=[{'apiRounds': row['rounds']}]) if row else None

A = 'oa_' + 'a' * 32
B = 'oa_' + 'b' * 32
C = 'oa_' + 'c' * 32
REMOVED = 'oa_' + 'd' * 32


def record(receipt, account=None, *, prompt=10, completion=5, cost=None, at=None,
           provider='codex', provider_id=None):
    row = {
        'usageReceiptId': receipt,
        'usage': {'prompt_tokens': prompt, 'completion_tokens': completion},
    }
    if provider is not None:
        row['subscriptionProvider'] = provider
    if account is not None:
        row['accountId'] = account
    if provider_id is not None:
        row['providerId'] = provider_id
    if cost is not None:
        row['cost'] = {'costUsd': cost}
    if at is not None:
        row['requestTimestampMs'] = at
    return row


def test_three_configured_accounts_get_exact_local_counts():
    summary = summarize_request_records([
        record('r1', A, prompt=100, completion=20, cost=0.02, at=1_000),
        record('r2', A, prompt=50, completion=10, cost=0.01, at=3_000),
        record('r3', B, prompt=7, completion=3, at=2_000),
        record('r4', C, prompt=1, completion=1, cost=0.5, at=4_000),
    ], account_ids=[A, B, C], provider='codex')

    assert summary['source'] == 'local_record'
    assert summary['accounts'][A] == {
        'requests': 2, 'tokens': 180, 'costUsd': pytest.approx(0.03),
        'pricedRequests': 2, 'firstUsedAtMs': 1_000, 'lastUsedAtMs': 3_000,
    }
    assert summary['accounts'][B] == {
        'requests': 1, 'tokens': 10, 'costUsd': 0.0,
        'pricedRequests': 0, 'firstUsedAtMs': 2_000, 'lastUsedAtMs': 2_000,
    }
    assert summary['accounts'][C]['requests'] == 1
    assert summary['unknown']['requests'] == 0
    assert summary['window'] == {'fromMs': 1_000, 'toMs': 4_000}


def test_unresolvable_slot_is_unknown_and_never_inferred():
    summary = summarize_request_records([
        record('missing', None, at=10),
        record('removed', REMOVED, at=20),
        record('other-provider', A, provider='claude', at=30),
    ], account_ids=[A, B], provider='codex')

    assert summary['accounts'][A]['requests'] == 0
    assert summary['accounts'][B]['requests'] == 0
    assert summary['unknown']['requests'] == 2
    assert summary['unknown']['firstUsedAtMs'] == 10
    assert summary['unknown']['lastUsedAtMs'] == 20


def test_rename_keeps_counts_and_remove_does_not_reattribute():
    rows = [record('a', A, at=1), record('b', B, at=2)]

    # A rename changes only the alias; the opaque account id is the identity.
    renamed = summarize_request_records(rows, account_ids=[A, B], provider='codex')
    assert renamed['accounts'][A]['requests'] == 1
    assert renamed['accounts'][B]['requests'] == 1

    # Removing B moves its old rows to unknown; it never moves them to A.
    removed = summarize_request_records(rows, account_ids=[A], provider='codex')
    assert removed['accounts'][A]['requests'] == 1
    assert B not in removed['accounts']
    assert removed['unknown']['requests'] == 1


def test_the_same_receipt_is_counted_once():
    summary = summarize_request_records([
        record('same', A, at=1),
        record('same', A, at=1),
    ], account_ids=[A], provider='codex')
    assert summary['accounts'][A]['requests'] == 1


def test_dispatch_records_the_bound_account_as_local_evidence():
    from lib.llm_dispatch.slot import Slot
    from lib.tasks_pkg.llm_fallback._usage import (
        _record_charge,
        _response_route_projection,
    )

    bound = Slot(key_name='k', api_key='synthetic', model='codex-model',
                 capabilities=set(), oauth='codex',
                 subscription_account=(SimpleNamespace(account_id=A), None))
    assert bound.subscription_attribution() == {
        'subscription_provider': 'codex', 'account_id': A}
    unbound = Slot(key_name='k', api_key='synthetic', model='codex-model',
                   capabilities=set(), oauth='codex')
    assert unbound.subscription_attribution() == {'subscription_provider': 'codex'}
    api_key_slot = Slot(key_name='k', api_key='synthetic', model='m', capabilities=set())
    assert api_key_slot.subscription_attribution() == {}

    dispatch_usage = {'_dispatch': {
        'model': 'codex-model', 'provider_id': 'oauth_codex',
        'account_id': A, 'subscription_provider': 'codex'}}
    route = _response_route_projection('codex-model', dispatch_usage)
    assert 'accountId' not in route
    assert 'subscriptionProvider' not in route

    rounds = []
    _record_charge(
        dispatch_usage, 'codex-model', 1, {}, rounds, tag='R1',
        response_authoring=True,
    )
    assert rounds[0]['accountId'] == A
    assert rounds[0]['subscriptionProvider'] == 'codex'


def test_loader_reads_only_stored_request_rows():
    repository = FakeRepository({'c1': {'witness': (1, 1, 10), 'rounds': [
        record('r1', A, at=1),
        {'model': 'not-a-subscription-round'},
    ]}})

    summary = load_account_usage(7, provider='codex', account_ids=[A],
                                 repository=repository, now_ms=5_000)
    assert summary['accounts'][A]['requests'] == 1
    assert summary['unknown']['requests'] == 0
    assert summary['conversationsScanned'] == 1
    assert summary['truncated'] is False


def test_provider_totals_cover_every_subscription_marker():
    summary = summarize_subscription_records([
        record('r1', A, prompt=100, completion=20, cost=0.5, at=1_000),
        record('r2', None, prompt=10, completion=2, cost=0.1, at=2_000),
        record('r3', None, provider='claude', prompt=7, completion=3, at=3_000),
        record('r4', None, provider='kimi', prompt=1, completion=1, cost=0.2, at=4_000),
        record('r5', None, provider=None, provider_id='ordinary-api-key', at=5_000),
    ])

    codex = summary['providers']['codex']
    assert codex['requests'] == 2 and codex['tokens'] == 132
    assert codex['costUsd'] == pytest.approx(0.6) and codex['pricedRequests'] == 2
    assert summary['providers']['claude']['requests'] == 1
    assert summary['providers']['claude']['tokens'] == 10
    assert summary['providers']['claude']['costUsd'] == 0.0
    assert summary['providers']['kimi']['costUsd'] == pytest.approx(0.2)
    assert 'ordinary-api-key' not in summary['providers']
    assert summary['plans'] == {}
    assert summary['window'] == {'fromMs': 1_000, 'toMs': 4_000}


def test_plan_rounds_attribute_only_to_configured_plan_providers():
    summary = summarize_subscription_records([
        record('p1', None, provider=None, provider_id='glm-coding-plan',
               prompt=30, completion=10, cost=0.04, at=86_400_000),
        record('p2', None, provider=None, provider_id='glm-coding-plan',
               prompt=5, completion=5, at=86_400_000 + 3_600_000),
        record('p3', None, provider=None, provider_id='not-a-plan', at=1_000),
        # A subscription marker wins over any provider id on the same row.
        record('p4', None, provider='claude', provider_id='glm-coding-plan', at=2_000),
    ], plan_provider_ids=['glm-coding-plan', 'absent-plan'])

    plan = summary['plans']['glm-coding-plan']
    assert plan['requests'] == 2 and plan['tokens'] == 50
    assert plan['costUsd'] == pytest.approx(0.04) and plan['pricedRequests'] == 1
    assert 'not-a-plan' not in summary['plans']
    assert 'absent-plan' not in summary['plans']
    assert summary['providers']['claude']['requests'] == 1
    assert plan['days'] == {'1970-01-02': {'requests': 2, 'tokens': 50,
                                          'costUsd': pytest.approx(0.04)}}


def test_subscription_days_break_down_by_utc_day():
    summary = summarize_subscription_records([
        record('d1', None, provider='claude', cost=0.25, at=0),
        record('d2', None, provider='claude', cost=0.75, at=86_399_000),
        record('d3', None, provider='claude', at=86_400_000),
        record('d4', None, provider='claude', cost=1.0),  # no clock: totals only
    ])
    claude = summary['providers']['claude']
    assert claude['requests'] == 4 and claude['pricedRequests'] == 3
    assert claude['days'] == {
        '1970-01-01': {'requests': 2, 'tokens': 30, 'costUsd': pytest.approx(1.0)},
        '1970-01-02': {'requests': 1, 'tokens': 15, 'costUsd': 0.0},
    }


def test_the_same_receipt_is_counted_once_across_logins():
    summary = summarize_subscription_records([
        record('same', None, provider='codex', at=1),
        record('same', None, provider='claude', at=1),
        record('same', None, provider=None, provider_id='plan', at=1),
    ], plan_provider_ids=['plan'])
    assert summary['providers']['codex']['requests'] == 1
    assert 'claude' not in summary['providers']
    assert summary['plans'] == {}


def test_subscription_loader_shares_the_witnessed_scan():
    repository = FakeRepository({
        'c1': {'witness': (1, 1, 10), 'rounds': [
            record('r1', A, cost=0.5, at=1_000),
            record('r2', None, provider='claude', at=2_000),
        ]},
        'c2': {'witness': (4, 2, 20), 'rounds': [
            record('r3', None, provider=None, provider_id='plan-x', at=3_000),
        ]},
    })

    first = load_subscription_usage(7, plan_provider_ids=['plan-x'],
                                    repository=repository, now_ms=5_000)
    assert repository.hydrations == 2
    assert first['providers']['codex']['requests'] == 1
    assert first['providers']['claude']['requests'] == 1
    assert first['plans']['plan-x']['requests'] == 1
    assert first['conversationsScanned'] == 2 and first['truncated'] is False

    # An unchanged repeat read hydrates nothing; the account projection shares
    # the same retained scan.
    again = load_subscription_usage(7, plan_provider_ids=['plan-x'],
                                    repository=repository, now_ms=6_000)
    assert repository.hydrations == 2
    assert again == first
    accounts = load_account_usage(7, provider='codex', account_ids=[A],
                                  repository=repository, now_ms=6_000)
    assert repository.hydrations == 2
    assert accounts['accounts'][A]['requests'] == 1

    # A changed witness re-hydrates exactly that conversation; a deleted one
    # drops out of the totals.
    repository.conversations['c1']['witness'] = (2, 2, 30)
    repository.conversations['c1']['rounds'].append(
        record('r4', A, cost=0.25, at=4_000))
    del repository.conversations['c2']
    changed = load_subscription_usage(7, plan_provider_ids=['plan-x'],
                                      repository=repository, now_ms=7_000)
    assert repository.hydrations == 3
    assert changed['providers']['codex']['requests'] == 2
    assert changed['providers']['codex']['costUsd'] == pytest.approx(0.75)
    assert changed['plans'] == {}
    assert changed['conversationsScanned'] == 1


def test_a_different_repository_never_reads_retained_rows():
    first = FakeRepository({'c1': {'witness': (1, 1, 10), 'rounds': [
        record('r1', None, provider='claude', at=1)]}})
    load_subscription_usage(7, repository=first, now_ms=5_000)
    second = FakeRepository({'c1': {'witness': (1, 1, 10), 'rounds': [
        record('r2', None, provider='kimi', at=1)]}})
    summary = load_subscription_usage(7, repository=second, now_ms=5_000)
    assert second.hydrations == 1
    assert summary['providers']['kimi']['requests'] == 1
    assert 'claude' not in summary['providers']

def test_cold_subscription_scan_pipelines_reads_with_single_read_parity(monkeypatch):
    from lib.conversations.repository import ConversationRepository
    from lib.storage.errors import StorageError

    class Storage:
        def __init__(self):
            self.calls = []

        def query_many(self, requests, *, deadline=None):
            self.calls.append(requests)
            return [self.answer(payload) for _, payload in requests]

        def query(self, operation, payload):
            answer = self.answer(payload)
            if isinstance(answer, StorageError):
                raise answer
            return answer

        def answer(self, payload):
            key = payload['conv_id']
            if key == 'deleted':
                return None
            if key == 'broken':
                return StorageError('internal_error', 'synthetic storage failure')
            entry = {'id': key, 'title': '', 'settings': {}, 'created_at': 1, 'updated_at': 2}
            stored = record('shared-receipt', provider='codex' if key == 'first' else 'claude', at=1)
            return {'metadata': entry, 'title_fallback': '', 'message_count': 1,
                    'turns': [{'index': 0, 'usage': {}, 'apiRounds': [stored]}]}

    storage = Storage()
    repository = ConversationRepository(client_factory=lambda **_: storage)
    monkeypatch.setattr(repository, 'list', lambda **_: [{'id': c, 'rev': 1} for c in ('first', 'deleted', 'next')])
    summary = load_subscription_usage(7, repository=repository, now_ms=5_000)
    assert list(summary['providers']) == ['codex']  # first duplicate still wins
    assert len(storage.calls) == 1
    batch, = storage.calls
    assert [payload['conv_id'] for _, payload in batch] == ['first', 'deleted', 'next']
    assert all(operation == 'conversation.turn_usage' and payload['user_id'] == 7
               and payload['timestamp_lt'] == 5_001 for operation, payload in batch)
    load_subscription_usage(7, repository=repository, now_ms=5_000)
    assert len(storage.calls) == 1  # unchanged metadata kept the warm path
    with pytest.raises(StorageError, match='synthetic storage failure'):
        list(repository.read_turn_usage_batch(['first', 'broken'], user_id=7,
                                             timestamp_gte=0, timestamp_lt=5_001))
