"""Per-login request attribution from Tofu's local request records — pure Rust aggregation."""
from __future__ import annotations

import copy
import threading
import time

from lib.oauth._rust_bridge import call as call_rust

UNKNOWN = 'unknown'
LOCAL_RECORD_SOURCE = 'local_record'
MAX_CONVERSATIONS = 10_000
_EMPTY_COMPILED_ENTRY = {'parsed_rows': [], 'sub_receipts': [], 'sub_providers': {}, 'sub_plans': {}, 'acct_compiled': {}}

_SCAN_CACHE: tuple | None = None
_SCAN_LOCK = threading.Lock()
_SUB_SUMMARY_CACHE: tuple | None = None
_ACCT_SUMMARY_CACHE: tuple | None = None


def summarize_request_records(records, *, account_ids, provider: str) -> dict:
    return call_rust('summarize_request_records', {
        'records': list(records), 'account_ids': [a for a in account_ids if isinstance(a, str) and a], 'provider': provider,
    }, sanitize=True)


def summarize_subscription_records(records, *, plan_provider_ids=()) -> dict:
    return call_rust('summarize_subscription_records', {
        'records': list(records), 'plan_provider_ids': [p for p in plan_provider_ids if isinstance(p, str) and p],
    }, sanitize=True)


def _compile_conversation_entry(projection) -> dict:
    if projection is None or not getattr(projection, 'turns', None):
        return _EMPTY_COMPILED_ENTRY
    return call_rust('compile_conversation_turns', {'turns': list(projection.turns)}, sanitize=True)


def _scan_compiled_entries(owner_user_id: int, *, repository=None,
                           now_ms: int | None = None) -> tuple[int, list[dict], object, tuple]:
    global _SCAN_CACHE
    from lib.conversations.repository import ConversationRepository
    now = int(time.time() * 1000) if now_ms is None else int(now_ms)
    if repository is None:
        from lib.storage import get_storage_client
        client = get_storage_client()
        repository, cache_identity = ConversationRepository(client_factory=lambda **_: client), client
    else:
        cache_identity = repository
    metadata = repository.list(user_id=owner_user_id, updated_at_gte=0, created_at_lt=now + 1,
                               order_by='updated_at_desc', limit=MAX_CONVERSATIONS, include_messages=False, settings_keys=[])
    with _SCAN_LOCK:
        previous = (_SCAN_CACHE[2] if _SCAN_CACHE is not None and _SCAN_CACHE[0] == owner_user_id
                    and _SCAN_CACHE[1] is cache_identity else {})
        entries, changed, witness_order = {}, {}, []
        for row in metadata:
            cid, witness = str(row['id']), (row.get('rev'), row.get('msg_count'), row.get('updated_at'))
            witness_order.append((cid, witness))
            retained = previous.get(cid)
            if retained is not None and retained[0] == witness:
                entries[cid] = retained
            else:
                changed[cid] = witness
        if changed:
            for cid, proj in repository.read_turn_usage_batch(list(changed), user_id=owner_user_id,
                                                              timestamp_gte=0, timestamp_lt=now + 1):
                entries[cid] = (changed[cid], _compile_conversation_entry(proj))
            for cid, witness in changed.items():
                entries.setdefault(cid, (witness, _EMPTY_COMPILED_ENTRY))
        _SCAN_CACHE = (owner_user_id, cache_identity, entries)
        return len(metadata), [entries[cid][1] for cid, _ in witness_order], cache_identity, (owner_user_id, tuple(witness_order))


def load_account_usage(owner_user_id: int, *, provider: str, account_ids,
                       repository=None, now_ms: int | None = None) -> dict:
    global _ACCT_SUMMARY_CACHE
    total, compiled, cache_id, scan_key = _scan_compiled_entries(owner_user_id, repository=repository, now_ms=now_ms)
    configured = tuple(sorted(a for a in account_ids if isinstance(a, str) and a))
    cache_key = (scan_key, provider, configured)
    if _ACCT_SUMMARY_CACHE is not None and _ACCT_SUMMARY_CACHE[0] is cache_id and _ACCT_SUMMARY_CACHE[1] == cache_key:
        return copy.deepcopy(_ACCT_SUMMARY_CACHE[2])
    summary = call_rust('aggregate_account_usage', {
        'compiled_entries': compiled, 'provider': provider, 'account_ids': list(configured), 'total_conversations': total,
    })
    _ACCT_SUMMARY_CACHE = (cache_id, cache_key, summary)
    return copy.deepcopy(summary)


def load_subscription_usage(owner_user_id: int, *, plan_provider_ids=(),
                            repository=None, now_ms: int | None = None) -> dict:
    global _SUB_SUMMARY_CACHE
    total, compiled, cache_id, scan_key = _scan_compiled_entries(owner_user_id, repository=repository, now_ms=now_ms)
    plan_ids = tuple(sorted({p for p in plan_provider_ids if isinstance(p, str) and p}))
    cache_key = (scan_key, plan_ids)
    if _SUB_SUMMARY_CACHE is not None and _SUB_SUMMARY_CACHE[0] is cache_id and _SUB_SUMMARY_CACHE[1] == cache_key:
        return copy.deepcopy(_SUB_SUMMARY_CACHE[2])
    summary = call_rust('aggregate_subscription_usage', {
        'compiled_entries': compiled, 'plan_provider_ids': list(plan_ids), 'total_conversations': total,
    })
    _SUB_SUMMARY_CACHE = (cache_id, cache_key, summary)
    return copy.deepcopy(summary)


__all__ = [
    'LOCAL_RECORD_SOURCE', 'MAX_CONVERSATIONS', 'UNKNOWN',
    'load_account_usage', 'load_subscription_usage', 'summarize_request_records', 'summarize_subscription_records',
]
