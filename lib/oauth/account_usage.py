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

import copy
from functools import lru_cache
import math
import threading
import time

UNKNOWN = 'unknown'
LOCAL_RECORD_SOURCE = 'local_record'
# ``ConversationRepository.list`` owns this hard upper bound; a scan that
# reaches it reports partial coverage instead of implying a complete history.
MAX_CONVERSATIONS = 10_000

# One reconstructible scan slot: (owner_user_id, cache_identity, entries).
_SCAN_CACHE: tuple | None = None
_SCAN_LOCK = threading.Lock()
# Exact-witness summary cache slots: keyed by (owner_user_id, cache_identity,
# ordered_witness_fingerprint, query_key) -> summary dict.
_SUB_SUMMARY_CACHE: tuple | None = None
_ACCT_SUMMARY_CACHE: tuple | None = None


@lru_cache(maxsize=4096)
def _utc_day_from_index(day_index: int) -> str:
    return time.strftime('%Y-%m-%d', time.gmtime(day_index * 86_400))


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


def _add_parsed(bucket: dict, tokens: int, cost: float | None, at: int | None) -> None:
    bucket['requests'] += 1
    bucket['tokens'] += tokens
    if cost is not None:
        bucket['costUsd'] += cost
        bucket['pricedRequests'] += 1
    if at is not None:
        first = bucket['firstUsedAtMs']
        if first is None or at < first:
            bucket['firstUsedAtMs'] = at
        last = bucket['lastUsedAtMs']
        if last is None or at > last:
            bucket['lastUsedAtMs'] = at


def _merge_bucket(target: dict, source: dict) -> None:
    target['requests'] += source['requests']
    target['tokens'] += source['tokens']
    target['costUsd'] += source['costUsd']
    target['pricedRequests'] += source['pricedRequests']
    first = source['firstUsedAtMs']
    if first is not None and (target['firstUsedAtMs'] is None or first < target['firstUsedAtMs']):
        target['firstUsedAtMs'] = first
    last = source['lastUsedAtMs']
    if last is not None and (target['lastUsedAtMs'] is None or last > target['lastUsedAtMs']):
        target['lastUsedAtMs'] = last


def _merge_sub_bucket(target: dict, source: dict) -> None:
    _merge_bucket(target, source)
    target_days = target['days']
    for day, src_day in source['days'].items():
        dst_day = target_days.get(day)
        if dst_day is None:
            target_days[day] = {
                'requests': src_day['requests'],
                'tokens': src_day['tokens'],
                'costUsd': src_day['costUsd'],
            }
        else:
            dst_day['requests'] += src_day['requests']
            dst_day['tokens'] += src_day['tokens']
            dst_day['costUsd'] += src_day['costUsd']


def _add_record(bucket: dict, record: dict, observed_usage_totals=None) -> tuple[int, float | None, int | None]:
    if observed_usage_totals is None:
        from lib.cost import observed_usage_totals

    tokens, _complete = observed_usage_totals(record.get('usage'))
    tokens = max(0, int(tokens))
    cost = _request_cost_usd(record)
    at = _request_time_ms(record)
    _add_parsed(bucket, tokens, cost, at)
    return tokens, cost, at


def _add_day(bucket: dict, tokens: int, cost: float | None, at: int | None, day: str | None = None) -> None:
    if at is None:
        return
    if day is None:
        day = _utc_day_from_index(at // 86_400_000)
    row = bucket['days'].get(day)
    if row is None:
        bucket['days'][day] = {
            'requests': 1,
            'tokens': tokens,
            'costUsd': cost if cost is not None else 0.0,
        }
    else:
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
    from lib.cost import observed_usage_totals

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
        _add_record(bucket, record, observed_usage_totals)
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
    from lib.cost import observed_usage_totals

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
        tokens, cost, at = _add_record(bucket, record, observed_usage_totals)
        _add_day(bucket, tokens, cost, at)
    return {
        'providers': providers,
        'plans': plans,
        'window': _window([*providers.values(), *plans.values()]),
    }


def _compile_conversation_entry(projection, observed_usage_totals) -> tuple:
    """Pre-parse and pre-aggregate one conversation's usage rows once.

    Stores:
      - ``parsed_rows``: compact tuples for exact fallback whenever receipts
        collide across conversations.
      - ``sub_receipts``: frozenset of all non-None receipts in the conversation.
      - ``sub_providers`` / ``sub_plans``: per-conversation subscription totals
        (with within-conversation receipt dedup applied in exact order).
      - ``acct_by_provider``: ``{provider: (receipts_frozenset, {acct_id_or_None: bucket})}``.
    """
    parsed_rows: list[tuple] = []
    sub_receipts: set[str] = set()
    sub_providers: dict[str, dict] = {}
    sub_plans: dict[str, dict] = {}
    acct_seen: dict[str, set[str]] = {}
    acct_buckets: dict[str, dict[str | None, dict]] = {}

    if projection is not None:
        for turn in projection.turns:
            rounds = turn.get('apiRounds')
            if not isinstance(rounds, list):
                continue
            for record in rounds:
                if not isinstance(record, dict):
                    continue
                marker = record.get('subscriptionProvider')
                marker_str = marker if isinstance(marker, str) and marker else None
                provider_id = record.get('providerId')
                provider_str = provider_id if isinstance(provider_id, str) and provider_id else None
                receipt = _receipt_identity(record)
                if marker_str is None and provider_str is None and receipt is None:
                    continue
                tokens, _complete = observed_usage_totals(record.get('usage'))
                tokens = max(0, int(tokens))
                cost = _request_cost_usd(record)
                at = _request_time_ms(record)
                day = _utc_day_from_index(at // 86_400_000) if at is not None else None
                account_id = record.get('accountId')
                acct_str = account_id if isinstance(account_id, str) and account_id else None
                parsed_rows.append((
                    receipt, marker_str, acct_str, provider_str, tokens, cost, at, day))

                # Subscription summary (global receipt scope across all records).
                if receipt is None or receipt not in sub_receipts:
                    if receipt is not None:
                        sub_receipts.add(receipt)
                    if marker_str is not None:
                        bucket = sub_providers.get(marker_str)
                        if bucket is None:
                            bucket = {**_bucket(), 'days': {}}
                            sub_providers[marker_str] = bucket
                        _add_parsed(bucket, tokens, cost, at)
                        _add_day(bucket, tokens, cost, at, day)
                    elif provider_str is not None:
                        bucket = sub_plans.get(provider_str)
                        if bucket is None:
                            bucket = {**_bucket(), 'days': {}}
                            sub_plans[provider_str] = bucket
                        _add_parsed(bucket, tokens, cost, at)
                        _add_day(bucket, tokens, cost, at, day)

                # Per-provider account summary (receipt scope is per provider).
                if marker_str is not None:
                    p_seen = acct_seen.get(marker_str)
                    if p_seen is None:
                        p_seen = set()
                        acct_seen[marker_str] = p_seen
                    if receipt is None or receipt not in p_seen:
                        if receipt is not None:
                            p_seen.add(receipt)
                        p_buckets = acct_buckets.get(marker_str)
                        if p_buckets is None:
                            p_buckets = {}
                            acct_buckets[marker_str] = p_buckets
                        abucket = p_buckets.get(acct_str)
                        if abucket is None:
                            abucket = _bucket()
                            p_buckets[acct_str] = abucket
                        _add_parsed(abucket, tokens, cost, at)

    acct_compiled = {
        prov: (frozenset(acct_seen.get(prov, ())), buckets)
        for prov, buckets in acct_buckets.items()
    }
    return (
        parsed_rows,
        frozenset(sub_receipts),
        sub_providers,
        sub_plans,
        acct_compiled,
    )


def _scan_compiled_entries(owner_user_id: int, *, repository=None,
                           now_ms: int | None = None) -> tuple[int, list[tuple], tuple]:
    """List the owner's conversations and hydrate only changed usage entries.

    The witness is ``(rev, msg_count, updated_at)`` from the metadata catalog:
    any write that can change a conversation's ``apiRounds`` advances it. A
    conversation absent from the catalog drops out of the retained scan.
    """
    global _SCAN_CACHE, _SUB_SUMMARY_CACHE, _ACCT_SUMMARY_CACHE
    from lib.conversations.repository import ConversationRepository
    from lib.cost import observed_usage_totals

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

    with _SCAN_LOCK:
        previous = (_SCAN_CACHE[2] if _SCAN_CACHE is not None
                    and _SCAN_CACHE[0] == owner_user_id
                    and _SCAN_CACHE[1] is cache_identity else {})
        entries: dict[str, tuple] = {}
        changed: dict[str, tuple] = {}
        witness_order: list[tuple] = []
        for row in metadata:
            conversation_id = str(row['id'])
            witness = (row.get('rev'), row.get('msg_count'), row.get('updated_at'))
            witness_order.append((conversation_id, witness))
            retained = previous.get(conversation_id)
            if retained is not None and retained[0] == witness:
                entries[conversation_id] = retained
            else:
                changed[conversation_id] = witness
        if changed:
            for conversation_id, projection in repository.read_turn_usage_batch(
                    list(changed), user_id=owner_user_id, timestamp_gte=0, timestamp_lt=now + 1):
                compiled = _compile_conversation_entry(projection, observed_usage_totals)
                entries[conversation_id] = (changed[conversation_id], compiled)
            # Some conversations may have disappeared between list and batch read;
            # fill any missing with an empty compiled entry.
            for conversation_id, witness in changed.items():
                if conversation_id not in entries:
                    entries[conversation_id] = (witness, ([], frozenset(), {}, {}, {}))
        _SCAN_CACHE = (owner_user_id, cache_identity, entries)
        ordered_compiled = [entries[cid][1] for cid, _ in witness_order]
        scan_key = (owner_user_id, tuple(witness_order))
        return len(metadata), ordered_compiled, cache_identity, scan_key


def load_account_usage(owner_user_id: int, *, provider: str, account_ids,
                       repository=None, now_ms: int | None = None) -> dict:
    """Read the owner's local per-request records and summarize attribution.

    Only ``conversation.turn_usage`` projections are read; no transcript
    content or provider call is involved. ``truncated`` reports that the
    repository's own conversation bound was reached, so the figures describe a
    partial window rather than a complete history.
    """
    global _ACCT_SUMMARY_CACHE
    total, ordered_compiled, cache_identity, scan_key = _scan_compiled_entries(
        owner_user_id, repository=repository, now_ms=now_ms)
    configured = tuple(sorted(
        account_id for account_id in account_ids
        if isinstance(account_id, str) and account_id))
    cache_key = (scan_key, provider, configured)
    cached = _ACCT_SUMMARY_CACHE
    if cached is not None and cached[0] is cache_identity and cached[1] == cache_key:
        return copy.deepcopy(cached[2])

    accounts = {account_id: _bucket() for account_id in configured}
    unknown = _bucket()
    seen_receipts: set[str] = set()
    for parsed_rows, _sub_receipts, _sub_provs, _sub_plans, acct_compiled in ordered_compiled:
        entry = acct_compiled.get(provider)
        if entry is None:
            continue
        conv_receipts, conv_buckets = entry
        if not conv_receipts or seen_receipts.isdisjoint(conv_receipts):
            if conv_receipts:
                seen_receipts.update(conv_receipts)
            for acct_id, src_bucket in conv_buckets.items():
                dst = accounts[acct_id] if (acct_id is not None and acct_id in accounts) else unknown
                _merge_bucket(dst, src_bucket)
        else:
            for receipt, marker_str, acct_str, _prov, tokens, cost, at, _day in parsed_rows:
                if marker_str != provider:
                    continue
                if receipt is not None:
                    if receipt in seen_receipts:
                        continue
                    seen_receipts.add(receipt)
                dst = accounts[acct_str] if (acct_str is not None and acct_str in accounts) else unknown
                _add_parsed(dst, tokens, cost, at)

    summary = {
        'source': LOCAL_RECORD_SOURCE,
        'provider': provider,
        'accounts': accounts,
        'unknown': unknown,
        'window': _window([*accounts.values(), unknown]),
        'conversationsScanned': total,
        'truncated': total >= MAX_CONVERSATIONS,
    }
    _ACCT_SUMMARY_CACHE = (cache_identity, cache_key, summary)
    return copy.deepcopy(summary)


def load_subscription_usage(owner_user_id: int, *, plan_provider_ids=(),
                            repository=None, now_ms: int | None = None) -> dict:
    """Summarize every subscription login and coding plan from local records.

    Shares the one witnessed scan with :func:`load_account_usage`; the dollar
    figures are the public-price equivalents stamped on each round, never
    provider billing.
    """
    global _SUB_SUMMARY_CACHE
    total, ordered_compiled, cache_identity, scan_key = _scan_compiled_entries(
        owner_user_id, repository=repository, now_ms=now_ms)
    plan_ids_tuple = tuple(sorted({
        provider_id for provider_id in plan_provider_ids
        if isinstance(provider_id, str) and provider_id
    }))
    cache_key = (scan_key, plan_ids_tuple)
    cached = _SUB_SUMMARY_CACHE
    if cached is not None and cached[0] is cache_identity and cached[1] == cache_key:
        return copy.deepcopy(cached[2])

    plan_ids = set(plan_ids_tuple)
    providers: dict[str, dict] = {}
    plans: dict[str, dict] = {}
    seen_receipts: set[str] = set()
    for parsed_rows, conv_receipts, sub_provs, sub_plans, _acct in ordered_compiled:
        if not parsed_rows:
            continue
        if not conv_receipts or seen_receipts.isdisjoint(conv_receipts):
            if conv_receipts:
                seen_receipts.update(conv_receipts)
            for marker_str, src in sub_provs.items():
                dst = providers.get(marker_str)
                if dst is None:
                    providers[marker_str] = {
                        'requests': src['requests'],
                        'tokens': src['tokens'],
                        'costUsd': src['costUsd'],
                        'pricedRequests': src['pricedRequests'],
                        'firstUsedAtMs': src['firstUsedAtMs'],
                        'lastUsedAtMs': src['lastUsedAtMs'],
                        'days': {d: dict(v) for d, v in src['days'].items()},
                    }
                else:
                    _merge_sub_bucket(dst, src)
            if plan_ids and sub_plans:
                for provider_str, src in sub_plans.items():
                    if provider_str not in plan_ids:
                        continue
                    dst = plans.get(provider_str)
                    if dst is None:
                        plans[provider_str] = {
                            'requests': src['requests'],
                            'tokens': src['tokens'],
                            'costUsd': src['costUsd'],
                            'pricedRequests': src['pricedRequests'],
                            'firstUsedAtMs': src['firstUsedAtMs'],
                            'lastUsedAtMs': src['lastUsedAtMs'],
                            'days': {d: dict(v) for d, v in src['days'].items()},
                        }
                    else:
                        _merge_sub_bucket(dst, src)
        else:
            for receipt, marker_str, _acct_str, provider_str, tokens, cost, at, day in parsed_rows:
                if receipt is not None:
                    if receipt in seen_receipts:
                        continue
                    seen_receipts.add(receipt)
                if marker_str is not None:
                    dst = providers.get(marker_str)
                    if dst is None:
                        dst = {**_bucket(), 'days': {}}
                        providers[marker_str] = dst
                elif provider_str is not None and provider_str in plan_ids:
                    dst = plans.get(provider_str)
                    if dst is None:
                        dst = {**_bucket(), 'days': {}}
                        plans[provider_str] = dst
                else:
                    continue
                _add_parsed(dst, tokens, cost, at)
                _add_day(dst, tokens, cost, at, day)

    summary = {
        'providers': providers,
        'plans': plans,
        'window': _window([*providers.values(), *plans.values()]),
        'source': LOCAL_RECORD_SOURCE,
        'conversationsScanned': total,
        'truncated': total >= MAX_CONVERSATIONS,
    }
    _SUB_SUMMARY_CACHE = (cache_identity, cache_key, summary)
    return copy.deepcopy(summary)


__all__ = [
    'LOCAL_RECORD_SOURCE',
    'MAX_CONVERSATIONS',
    'UNKNOWN',
    'load_account_usage',
    'load_subscription_usage',
    'summarize_request_records',
    'summarize_subscription_records',
]
