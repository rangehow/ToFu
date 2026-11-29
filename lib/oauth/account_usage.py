"""Per-login request attribution from Tofu's own local request records.

This module answers a deliberately narrow question: of the subscription
requests Tofu dispatched and recorded under one owner, which configured
subscription account did each record name, and how much did each subscription
login consume? It never asks a provider for usage and never reconciles
billing. Every number it returns is a local record; the dollar figure is the
public-price equivalent the cost engine stamped on the round, not a charge.

Authority and limits
--------------------
The local record is the persisted per-request ``apiRounds`` ledger projected by
``conversation.turn_usage``. A round participates only when it carries the
explicit ``subscriptionProvider`` marker stamped at dispatch time. That marker
is evidence, not an inference: route names, model names, provider ids and
ordering are never used to decide that a request belonged to a subscription
account or which account served it.

A round is attributed to a configured account only when its stored
``accountId`` names one of the account ids supplied by the caller. Anything
else — no marker of a resolved binding, a malformed id, or a removed/unknown
account — is counted under ``unknown``. Renaming an account never changes its
opaque ``oa_...`` id, and removing it never re-attributes its old records to
another account.

Provider totals aggregate every round carrying a ``subscriptionProvider``
marker, whatever the marker names. Coding-plan rounds carry no subscription
marker (they dispatch on a plan API key); they are attributed to a plan only
when their stored ``providerId`` names one of the plan provider ids supplied by
the caller. No other API-key round participates.

Cost is included only where the local record stamped it. Token totals are the
same observed prompt+completion totals the cost engine reads; an incomplete
token receipt remains a lower bound and is never estimated here.

Read cost
---------
A scan lists conversation metadata once and hydrates only conversations whose
``(rev, msg_count, updated_at)`` witness changed since the previous scan for
the same owner and cache identity (the same exact-invalidation pattern as
``lib/conversations/usage_snapshot.py``). Cold/changed reads share pipelined
storage exchanges. Retained per-conversation rows are
compacted to the fields the summaries read. The cache is one slot keyed by
owner and identity: reconstructible telemetry, replaced wholesale on every
scan. An injected repository is its own cache identity, so an explicit
repository never reads another caller's retained rows.
"""

from __future__ import annotations

import math
import time

UNKNOWN = 'unknown'
LOCAL_RECORD_SOURCE = 'local_record'
# ``ConversationRepository.list`` owns this hard upper bound; a scan that
# reaches it reports partial coverage instead of implying a complete history.
MAX_CONVERSATIONS = 10_000

# One reconstructible scan slot: (owner_user_id, cache_identity, entries).
_SCAN_CACHE: tuple | None = None


def _bucket() -> dict:
    return {
        'requests': 0,
        'tokens': 0,
        'costUsd': 0.0,
        'pricedRequests': 0,
        'firstUsedAtMs': None,
        'lastUsedAtMs': None,
    }


def _request_time_ms(record: dict):
    value = record.get('requestTimestampMs')
    if type(value) is int and value >= 0:
        return value
    if type(value) is float and math.isfinite(value) and value >= 0:
        return int(value)
    return None


def _request_cost_usd(record: dict):
    cost = record.get('cost')
    if not isinstance(cost, dict):
        return None
    value = cost.get('costUsd')
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    if not math.isfinite(value) or value < 0:
        return None
    return float(value)


def _add_record(bucket: dict, record: dict) -> tuple[int, float | None, int | None]:
    from lib.cost import observed_usage_totals

    tokens, _complete = observed_usage_totals(record.get('usage'))
    tokens = max(0, int(tokens))
    bucket['requests'] += 1
    bucket['tokens'] += tokens
    cost = _request_cost_usd(record)
    if cost is not None:
        bucket['costUsd'] += cost
        bucket['pricedRequests'] += 1
    at = _request_time_ms(record)
    if at is not None:
        if bucket['firstUsedAtMs'] is None or at < bucket['firstUsedAtMs']:
            bucket['firstUsedAtMs'] = at
        if bucket['lastUsedAtMs'] is None or at > bucket['lastUsedAtMs']:
            bucket['lastUsedAtMs'] = at
    return tokens, cost, at


def _add_day(bucket: dict, tokens: int, cost: float | None, at: int | None) -> None:
    if at is None:
        return
    day = time.strftime('%Y-%m-%d', time.gmtime(at // 1000))
    row = bucket['days'].setdefault(day, {'requests': 0, 'tokens': 0, 'costUsd': 0.0})
    row['requests'] += 1
    row['tokens'] += tokens
    if cost is not None:
        row['costUsd'] += cost


def _receipt_identity(record: dict):
    receipt = record.get('usageReceiptId')
    return receipt if isinstance(receipt, str) and receipt else None


def _window(buckets) -> dict | None:
    firsts = [bucket['firstUsedAtMs'] for bucket in buckets
              if bucket['firstUsedAtMs'] is not None]
    lasts = [bucket['lastUsedAtMs'] for bucket in buckets
             if bucket['lastUsedAtMs'] is not None]
    if not firsts or not lasts:
        return None
    return {'fromMs': min(firsts), 'toMs': max(lasts)}


def summarize_request_records(records, *, account_ids, provider: str) -> dict:
    """Attribute stored request rows to configured accounts or ``unknown``.

    Pure: callers supply already-persisted per-request mappings (the
    ``apiRounds`` shape). Only rows carrying ``subscriptionProvider`` equal to
    *provider* are in scope; everything else belongs to another feature and is
    ignored rather than guessed into an account.
    """
    configured = sorted(account_id for account_id in account_ids
                        if isinstance(account_id, str) and account_id)
    accounts = {account_id: _bucket() for account_id in configured}
    unknown = _bucket()
    seen_receipts: set[str] = set()
    for record in records:
        if not isinstance(record, dict):
            continue
        if record.get('subscriptionProvider') != provider:
            continue
        receipt = _receipt_identity(record)
        if receipt is not None:
            if receipt in seen_receipts:
                continue
            seen_receipts.add(receipt)
        account_id = record.get('accountId')
        bucket = (accounts[account_id]
                  if isinstance(account_id, str) and account_id in accounts
                  else unknown)
        _add_record(bucket, record)
    return {
        'source': LOCAL_RECORD_SOURCE,
        'provider': provider,
        'accounts': accounts,
        'unknown': unknown,
        'window': _window([*accounts.values(), unknown]),
    }


def summarize_subscription_records(records, *, plan_provider_ids=()) -> dict:
    """Aggregate local request rows per subscription login and coding plan.

    Pure: a row with a ``subscriptionProvider`` marker contributes to that
    provider's total whatever the marker names; a row without one contributes
    to a plan only when its ``providerId`` names a configured plan provider.
    Each bucket carries a UTC ``days`` breakdown of the same observed counts.
    """
    plan_ids = {provider_id for provider_id in plan_provider_ids
                if isinstance(provider_id, str) and provider_id}
    providers: dict[str, dict] = {}
    plans: dict[str, dict] = {}
    seen_receipts: set[str] = set()
    for record in records:
        if not isinstance(record, dict):
            continue
        receipt = _receipt_identity(record)
        if receipt is not None:
            if receipt in seen_receipts:
                continue
            seen_receipts.add(receipt)
        marker = record.get('subscriptionProvider')
        if isinstance(marker, str) and marker:
            bucket = providers.setdefault(marker, {**_bucket(), 'days': {}})
        else:
            provider_id = record.get('providerId')
            if not isinstance(provider_id, str) or provider_id not in plan_ids:
                continue
            bucket = plans.setdefault(provider_id, {**_bucket(), 'days': {}})
        tokens, cost, at = _add_record(bucket, record)
        _add_day(bucket, tokens, cost, at)
    return {
        'providers': providers,
        'plans': plans,
        'window': _window([*providers.values(), *plans.values()]),
    }


def _compact_row(record: dict) -> dict:
    """Retain exactly the fields the summaries read, dropping price snapshots."""
    row = {}
    for key in ('usageReceiptId', 'subscriptionProvider', 'accountId',
                'providerId', 'requestTimestampMs'):
        if key in record:
            row[key] = record[key]
    usage = record.get('usage')
    if isinstance(usage, dict):
        row['usage'] = usage
    cost = record.get('cost')
    if isinstance(cost, dict) and 'costUsd' in cost:
        row['cost'] = {'costUsd': cost['costUsd']}
    return row


def _scan_local_records(owner_user_id: int, *, repository=None,
                        now_ms: int | None = None) -> tuple[int, list[dict]]:
    """List the owner's conversations and hydrate only changed usage rows.

    The witness is ``(rev, msg_count, updated_at)`` from the metadata catalog:
    any write that can change a conversation's ``apiRounds`` advances it. A
    conversation absent from the catalog drops out of the retained scan.
    """
    global _SCAN_CACHE
    from lib.conversations.repository import ConversationRepository

    now = int(time.time() * 1000) if now_ms is None else int(now_ms)
    if repository is None:
        from lib.storage import get_storage_client
        client = get_storage_client()
        repository = ConversationRepository(client_factory=lambda **_: client)
        cache_identity = client
    else:
        cache_identity = repository
    metadata = repository.list(
        user_id=owner_user_id, updated_at_gte=0, created_at_lt=now + 1,
        order_by='updated_at_desc', limit=MAX_CONVERSATIONS,
        include_messages=False, settings_keys=[])
    previous = (_SCAN_CACHE[2] if _SCAN_CACHE is not None
                and _SCAN_CACHE[0] == owner_user_id
                and _SCAN_CACHE[1] is cache_identity else {})
    entries: dict[str, tuple] = {}
    changed = {}
    for row in metadata:
        conversation_id = str(row['id'])
        witness = (row.get('rev'), row.get('msg_count'), row.get('updated_at'))
        retained = previous.get(conversation_id)
        if retained is not None and retained[0] == witness:
            entries[conversation_id] = retained
        else:
            changed[conversation_id] = witness
    if changed:
        for conversation_id, projection in repository.read_turn_usage_batch(
                list(changed), user_id=owner_user_id, timestamp_gte=0, timestamp_lt=now + 1):
            rows = []
            if projection is not None:
                for turn in projection.turns:
                    rounds = turn.get('apiRounds')
                    if isinstance(rounds, list):
                        rows.extend(_compact_row(record) for record in rounds
                                    if isinstance(record, dict))
            entries[conversation_id] = (changed[conversation_id], rows)
    # Preserve metadata order: the first sighting of a duplicated receipt wins.
    records = [record for row in metadata for record in entries[str(row['id'])][1]]
    _SCAN_CACHE = (owner_user_id, cache_identity, entries)
    return len(metadata), records


def load_account_usage(owner_user_id: int, *, provider: str, account_ids,
                       repository=None, now_ms: int | None = None) -> dict:
    """Read the owner's local per-request records and summarize attribution.

    Only ``conversation.turn_usage`` projections are read; no transcript
    content or provider call is involved. ``truncated`` reports that the
    repository's own conversation bound was reached, so the figures describe a
    partial window rather than a complete history.
    """
    total, records = _scan_local_records(owner_user_id, repository=repository,
                                         now_ms=now_ms)
    summary = summarize_request_records(records, account_ids=account_ids,
                                       provider=provider)
    summary['conversationsScanned'] = total
    summary['truncated'] = total >= MAX_CONVERSATIONS
    return summary


def load_subscription_usage(owner_user_id: int, *, plan_provider_ids=(),
                            repository=None, now_ms: int | None = None) -> dict:
    """Summarize every subscription login and coding plan from local records.

    Shares the one witnessed scan with :func:`load_account_usage`; the dollar
    figures are the public-price equivalents stamped on each round, never
    provider billing.
    """
    total, records = _scan_local_records(owner_user_id, repository=repository,
                                         now_ms=now_ms)
    summary = summarize_subscription_records(records,
                                             plan_provider_ids=plan_provider_ids)
    summary['source'] = LOCAL_RECORD_SOURCE
    summary['conversationsScanned'] = total
    summary['truncated'] = total >= MAX_CONVERSATIONS
    return summary


__all__ = [
    'LOCAL_RECORD_SOURCE',
    'MAX_CONVERSATIONS',
    'UNKNOWN',
    'load_account_usage',
    'load_subscription_usage',
    'summarize_request_records',
    'summarize_subscription_records',
]
