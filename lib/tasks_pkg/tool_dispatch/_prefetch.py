"""One-use source results for an already announced speculative occurrence.

Entry: capture_prefetch, publish_prefetch, has_prefetch, consume_prefetch,
discard_prefetch, remap_prefetch. The admitted handler consumes source results.
The existing task result cache owns capacity and locking; the ordinary parser,
gateway, executor and domain handler still own admission and final settlement.
These process-local carriers never authorize another call or survive restore.
"""
import hashlib
import json
from dataclasses import dataclass, replace

from lib.conversation_sync.settled_rows import is_settled, memo_get, memo_put
from lib.tasks_pkg.tool_dispatch._flags import (
    _call_id_signature, _discard_tool_result_cache_entry, _make_cache_key,
    _store_tool_result_cache_entry,
    _tool_receipt_lock,
)


_CONTENT_DIGEST_MEMO = ('prefetch-identity', 'content-sha256')


def speculative_admission_safe(task, name):
    """Only proven read-only calls can run before their common effect fence.

    Finite task/tree authorizations remain with the ordinary executor; a
    speculative call must not spend or bypass them before its occurrence is
    formally admitted. An absent or contradictory effect declaration is the
    existing reconcile policy, not proof of a read-only operation.
    """
    from lib.tools.effect_recovery import effect_recovery_policy
    documents = task.get('_toolContractDocumentsByName')
    if documents is None:
        # Legacy standalone callers predate the request-owned contract map;
        # the streaming set itself is the fixed read-only allow-list.
        pass
    else:
        policy = effect_recovery_policy(documents, name)
        document = documents.get(name) if isinstance(documents, dict) else None
        # The streaming set is a fixed read-only capability list. Its live
        # search declaration may be `idempotent`; only reconcile-class or
        # write-like declarations must wait for the common handler's effect
        # fence. A present map with no declaration is not evidence.
        if (policy not in ('read_only', 'idempotent')
                or not isinstance(document, dict)
                or document.get('permission') != 'read'
                or document.get('idempotency') not in ('read_only', 'idempotent')):
            return False
    if task.get('_preparedToolEffects') is not None:
        return False
    budget = task.get('_executionBudget')
    for limits in ((task.get('config') or {}).get('executionLimits'),
                   getattr(budget, 'limits', None)):
        if isinstance(limits, dict) and any(
                limits.get(key) is not None
                for key in ('max_tokens', 'max_tool_calls', 'deadline')):
            return False
    return True


def _content(value):
    """An injective stand-in for ``value``: settled rows by memoized digest.

    Settled rows are deep-immutable, so their canonical JSON digest is a pure
    function of the row and is computed once per row, not once per call.
    The tag keeps a digest from ever equalling a plain value.
    """
    if not is_settled(value):
        return ['value', value]
    digest = memo_get(value, _CONTENT_DIGEST_MEMO)
    if digest is None:
        digest = memo_put(value, _CONTENT_DIGEST_MEMO, hashlib.sha256(json.dumps(
            value, ensure_ascii=False, sort_keys=True, separators=(',', ':'),
            default=str).encode('utf-8')).hexdigest())
    return ['settled', digest]


def _config_content(config):
    if not isinstance(config, dict):
        return _content(config)
    return {key: _content(value) for key, value in config.items()}


def _identity(task, name, call_id, args, row, project_path):
    documents = task.get('_toolContractDocumentsByName')
    return _call_id_signature(name, {
        'taskObject': id(task), 'rowObject': id(row), 'taskId': task.get('id'),
        'userId': task.get('_userId'), 'principal': task.get('_principalContext'),
        'conversationId': task.get('convId'), 'turnId': task.get('_turnId'),
        'attemptId': task.get('_attemptId') or task.get('attemptId'),
        'worldVersion': task.get('_worldVersion') or task.get('worldVersion'),
        'callId': call_id, 'arguments': args, 'caller': row.get('caller'),
        'roundNum': row.get('roundNum'), 'llmRound': row.get('llmRound'),
        'projectPath': project_path or None, 'config': _config_content(task.get('config')),
        'userQuestion': task.get('lastUserQuery'),
        'toolEnvironment': id(task.get('_tool_env')),
        'contract': _content(
            documents.get(name) if isinstance(documents, dict) else documents),
    })


@dataclass(frozen=True)
class PrefetchedCacheEntry:
    """Already formatted read evidence, usable only by its announced call."""
    entry: tuple


@dataclass(frozen=True)
class PrefetchedExecutionError:
    """An entered speculative call failed; adoption must not repeat its IO."""
    error: Exception


@dataclass(frozen=True)
class PrefetchedToolResult:
    name: str
    call_id: str
    row_id: int
    identity: str
    generation: object
    previous_cache_entry: object = None
    payload: object = None

    @property
    def cache_key(self):
        # Distinct from argument-addressed reusable observations.
        return _cache_key(self.name, self.row_id)

    def bind(self, payload):
        return replace(self, payload=payload)

    def matches(self, task, name, call_id, args, row, project_path):
        from lib.tasks_pkg.tool_dispatch._flags import _PROJECT_CACHEABLE_TOOLS
        from lib.write_freshness import project_read_cache_generation
        return (self.name == name and self.call_id == call_id
                and self.identity == _identity(task, name, call_id, args, row, project_path)
                and (name not in _PROJECT_CACHEABLE_TOOLS
                     or self.generation is project_read_cache_generation()))


def capture_prefetch(task, name, call_id, args, row, project_path):
    """Capture identity before IO; only the owning domain may bind a payload."""
    from lib.tasks_pkg.manager import task_user_id
    from lib.write_freshness import project_read_cache_generation
    try:
        task_user_id(task)
    except (ValueError, PermissionError):
        return None
    with _tool_receipt_lock(task):
        cache = task.get('_tool_result_cache')
        previous = cache.get(_make_cache_key(name, args)) if isinstance(cache, dict) else None
    return PrefetchedToolResult(name, call_id, id(row),
        _identity(task, name, call_id, args, row, project_path),
        project_read_cache_generation(), previous)


def publish_prefetch(task, receipt, args, row, project_path):
    if receipt.payload is None or not receipt.matches(
            task, receipt.name, receipt.call_id, args, row, project_path):
        return False
    # The completed read supersedes only the reusable observation it started
    # after; another concurrent producer may already have published newer data.
    with _tool_receipt_lock(task):
        _discard_tool_result_cache_entry(task, _make_cache_key(receipt.name, args),
                                         receipt.previous_cache_entry)
        _store_tool_result_cache_entry(task, receipt.cache_key,
                                       replace(receipt, previous_cache_entry=None))
    return True


def _cache_key(name, row_id):
    return f'prefetch-occurrence:{name}::{row_id}'


def has_prefetch(task, name, call_id, args, row, project_path):
    """Prefer this fresh occurrence to reusable cache; grant no admission."""
    if not isinstance(row, dict):
        return False
    with _tool_receipt_lock(task):
        cache = task.get('_tool_result_cache')
        receipt = cache.get(_cache_key(name, id(row))) if isinstance(cache, dict) else None
    return isinstance(receipt, PrefetchedToolResult) and receipt.matches(
        task, name, call_id, args, row, project_path)


def discard_prefetch(task, name, row):
    if isinstance(row, dict):
        with _tool_receipt_lock(task):
            cache = task.get('_tool_result_cache')
            if isinstance(cache, dict):
                return cache.pop(_cache_key(name, id(row)), None)
    return None


def remap_prefetch(task, name, old_call_id, call_id, args, row, project_path):
    """The identity-repair owner remints only this same physical occurrence."""
    if not isinstance(row, dict):
        return
    key = _cache_key(name, id(row))
    with _tool_receipt_lock(task):
        cache = task.get('_tool_result_cache')
        receipt = cache.get(key) if isinstance(cache, dict) else None
        if isinstance(receipt, PrefetchedToolResult) and receipt.matches(
                task, name, old_call_id, args, row, project_path):
            cache[key] = replace(receipt, call_id=call_id,
                identity=_identity(task, name, call_id, args, row, project_path))


def consume_prefetched_cache_entry(task, name, call_id, args, row, project_path):
    """Consume a formatted handoff, leaving domain-source handoffs untouched."""
    if not isinstance(row, dict):
        return None
    with _tool_receipt_lock(task):
        cache = task.get('_tool_result_cache')
        receipt = cache.get(_cache_key(name, id(row))) if isinstance(cache, dict) else None
        if not isinstance(receipt, PrefetchedToolResult) or not isinstance(
                receipt.payload, (PrefetchedCacheEntry, PrefetchedExecutionError)):
            return None
        return consume_prefetch(task, name, call_id, args, row, project_path)


def consume_prefetch(task, name, call_id, args, row, project_path):
    """The admitted domain handler consumes source facts before ordinary formatting."""
    receipt = discard_prefetch(task, name, row)
    if task.get('aborted'):
        from lib.llm.llm_errors import AbortedError
        raise AbortedError('Task cancelled before speculative result adoption')
    if isinstance(row, dict) and row.get('_toolResultPublicationClosed'):
        raise TimeoutError('Tool result collection ended before source-result consumption')
    if not isinstance(receipt, PrefetchedToolResult):
        return None
    if receipt.matches(task, name, call_id, args, row, project_path):
        return receipt.payload
    return None
