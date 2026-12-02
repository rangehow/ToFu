"""Per-login request attribution from Tofu's own local request records.

Pure record summarization, conversation turn compilation, and multi-conversation
aggregation execute in pure Rust via ``packages/tofu-oauth``. This module owns
the repository scan and exact-witness in-memory caches.
"""

from __future__ import annotations

import copy
import threading
import time

from lib.oauth._rust_bridge import call as call_rust

UNKNOWN = 'unknown'
LOCAL_RECORD_SOURCE = 'local_record'
MAX_CONVERSATIONS = 10_000

_EMPTY_COMPILED_ENTRY = {
    'parsed_rows': [],
    'sub_receipts': [],
    'sub_providers': {},
    'sub_plans': {},
    'acct_compiled': {},
}

_SCAN_CACHE: tuple | None = None
_SCAN_LOCK = threading.Lock()
_SUB_SUMMARY_CACHE: tuple | None = None
_ACCT_SUMMARY_CACHE: tuple | None = None


def summarize_request_records(records, *, account_ids, provider: str) -> dict:
    """Attribute stored request rows to configured accounts or ``unknown``."""
    return call_rust('summarize_request_records', {
        'records': list(records),
        'account_ids': [aid for aid in account_ids if isinstance(aid, str) and aid],
        'provider': provider,
    }, sanitize=True)


def summarize_subscription_records(records, *, plan_provider_ids=()) -> dict:
    """Aggregate local request rows per subscription login and coding plan."""
    return call_rust('summarize_subscription_records', {
        'records': list(records),
        'plan_provider_ids': [pid for pid in plan_provider_ids if isinstance(pid, str) and pid],
    }, sanitize=True)


def _compile_conversation_entry(projection) -> dict:
    """Pre-parse and pre-aggregate one conversation's usage rows in Rust."""
    if projection is None or not getattr(projection, 'turns', None):
        return _EMPTY_COMPILED_ENTRY
    return call_rust('compile_conversation_turns', {
        'turns': list(projection.turns),
    }, sanitize=True)


def _scan_compiled_entries(owner_user_id: int, *, repository=None,
                           now_ms: int | None = None) -> tuple[int, list[dict], object, tuple]:
    """List the owner's conversations and hydrate only changed usage entries."""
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
                compiled = _compile_conversation_entry(projection)
                entries[conversation_id] = (changed[conversation_id], compiled)
            for conversation_id, witness in changed.items():
                if conversation_id not in entries:
                    entries[conversation_id] = (witness, _EMPTY_COMPILED_ENTRY)
        _SCAN_CACHE = (owner_user_id, cache_identity, entries)
        ordered_compiled = [entries[cid][1] for cid, _ in witness_order]
        scan_key = (owner_user_id, tuple(witness_order))
        return len(metadata), ordered_compiled, cache_identity, scan_key


def load_account_usage(owner_user_id: int, *, provider: str, account_ids,
                       repository=None, now_ms: int | None = None) -> dict:
    """Read the owner's local per-request records and summarize attribution."""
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

    summary = call_rust('aggregate_account_usage', {
        'compiled_entries': ordered_compiled,
        'provider': provider,
        'account_ids': list(configured),
        'total_conversations': total,
    })
    _ACCT_SUMMARY_CACHE = (cache_identity, cache_key, summary)
    return copy.deepcopy(summary)


def load_subscription_usage(owner_user_id: int, *, plan_provider_ids=(),
                            repository=None, now_ms: int | None = None) -> dict:
    """Summarize every subscription login and coding plan from local records."""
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

    summary = call_rust('aggregate_subscription_usage', {
        'compiled_entries': ordered_compiled,
        'plan_provider_ids': list(plan_ids_tuple),
        'total_conversations': total,
    })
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
