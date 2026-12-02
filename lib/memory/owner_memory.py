"""Read-only owner-memory lookup: what Tofu knows about the owner, and why (Rust-backed)."""

from __future__ import annotations

from collections.abc import Iterable, Mapping
from typing import Any

from lib.memory import _rust_bridge as _rb
from lib.memory.contracts import MEMORY_SEARCH_BODY_MAX_CHARS

TRUST_LEGEND: str = _rb.call('owner', {'action': 'trust_legend'})


def _context_record(item: Mapping, *, score: float = 0.0) -> dict:
    return _rb.call('owner', {'action': 'context_record', 'item': dict(item), 'score': float(score)})


def _lesson_record(memory: Mapping, *, score: float = 0.0, body: bool = False) -> dict:
    return _rb.call('owner', {
        'action': 'lesson_record',
        'memory': dict(memory),
        'score': float(score),
        'body': bool(body),
    })


def _context_text(item: Mapping) -> str:
    return _rb.call('owner', {'action': 'context_text', 'item': dict(item)})


def _event_text(item: Mapping) -> str:
    return _rb.call('owner', {'action': 'event_text', 'item': dict(item)})


def _summary(record: Mapping) -> str:
    return _rb.call('owner', {'action': 'summary', 'record': dict(record)})


def _context_document(scope: str | None) -> dict | None:
    if scope is None:
        return None
    from lib.memory.user_profile import load_context
    return load_context(scope)


def search_owner_memory(query: str, *, scope: str | None, project_path=None,
                        extra_paths=None, top_k: int, identity: bool = True,
                        sensitive: bool = False, context_reason: str = '') -> dict:
    """Every My Context item and the matching lessons, each with provenance."""
    document = _context_document(scope)
    context = _rb.call('owner', {
        'action': 'rank_owner_context',
        'query': query,
        'document': document,
        'identity': bool(identity),
        'context_reason': context_reason,
    })

    from lib.memory.relevance._search import _score_corpus
    from lib.memory.storage import iter_lesson_records
    withheld: list[Any] = []

    def visible_lessons():
        for memory in iter_lesson_records(project_path, extra_paths=extra_paths,
                                          body_char_limit=MEMORY_SEARCH_BODY_MAX_CHARS):
            if memory.get('sensitive') and not sensitive:
                withheld.append(memory.get('id'))
                continue
            yield memory

    ranked = [(score, memory) for score, memory in _score_corpus(
        query, visible_lessons(), include_body=True, retain_body=False) if score > 0]
    lessons: dict[str, Any] = {'items': [], 'inactive_items': [], 'total_matches': len(ranked),
                               'sensitive_withheld': len(withheld)}
    for score, memory in ranked[:top_k]:
        record = _lesson_record(memory, score=score)
        lessons['items' if record['status'] == 'active' else 'inactive_items'].append(record)
    return {'query': query, 'context': context, 'lessons': lessons}


def _find_context_item(document: dict | None, item_id: str) -> dict | None:
    if document is None:
        return None
    return next((item for item in list(document['items']) + list(document['inactive_items'])
                 if item.get('id') == item_id), None)


def _find_lesson(item_id: str, project_path, extra_paths) -> dict | None:
    from lib.memory.contracts import validate_memory_id
    from lib.memory.storage import get_memory
    try:
        validate_memory_id(item_id)
    except ValueError:
        return None
    memory = get_memory(item_id, project_path=project_path, extra_paths=extra_paths)
    if not memory or memory.get('is_package'):
        return None
    return memory


def explain_memory_item(item_id: str, *, scope: str | None, project_path=None,
                        extra_paths=None, identity: bool = True, sensitive: bool = False,
                        turns: Iterable[Mapping] | None = None,
                        usage_limit: int) -> dict | None:
    """One item's record, supersession chain and the Turns that used it."""
    document = _context_document(scope)
    resolved: dict[str, dict | None] = {}

    def resolve(target_id: str) -> dict | None:
        if target_id in resolved:
            return resolved[target_id]
        item = _find_context_item(document, target_id)
        if item is not None:
            record = (None if not identity and item.get('type') == 'identity'
                      else _context_record(item))
        else:
            memory = _find_lesson(target_id, project_path, extra_paths)
            if memory is None:
                record = None
            elif memory.get('sensitive') and not sensitive:
                record = {'kind': 'lesson', 'id': target_id, 'withheld': True}
            else:
                record = _lesson_record(memory, body=True)
        resolved[target_id] = record
        return record

    record = resolve(item_id)
    if record is None:
        return None
    if record.get('withheld'):
        return {'item': record, 'chain': [], 'supersedes': [], 'used_in': None}

    # Lazily walk only referenced forward/backward IDs before Rust builds the chains.
    seen_fwd = {item_id}
    curr = record
    while curr and curr.get('superseded_by'):
        nxt_id = (curr['superseded_by'] or {}).get('item_id')
        if not nxt_id or nxt_id in seen_fwd:
            break
        seen_fwd.add(nxt_id)
        nxt = resolve(nxt_id)
        curr = nxt if (nxt is not None and not nxt.get('withheld')) else None

    if record['kind'] == 'lesson':
        pred, seen_back = record.get('supersedes') or '', {item_id}
        while pred and pred not in seen_back:
            seen_back.add(pred)
            earlier = resolve(pred)
            if earlier is None or earlier.get('withheld'):
                break
            pred = earlier.get('supersedes') or ''

    chains = _rb.call('owner', {
        'action': 'build_chains',
        'record': record,
        'resolved_by_id': {k: v for k, v in resolved.items() if v is not None},
        'inactive_context_items': (document or {}).get('inactive_items', []),
        'identity': bool(identity),
    })
    used_in = None
    if turns is not None:
        used_in = turns_using(record, turns, limit=usage_limit,
                              legacy_text=(_event_text(record) if record['kind'] == 'context'
                                           else record.get('name', '')))
    return {
        'item': record,
        'chain': chains['chain'],
        'supersedes': chains['supersedes'],
        'used_in': used_in,
    }


def turns_using(record: Mapping, turns: Iterable[Mapping], *, limit: int,
                legacy_text: str = '') -> dict:
    """The newest Turns whose context provenance names this item."""
    turn_rows = [dict(t) for t in turns if isinstance(t, Mapping)]
    return _rb.call('owner', {
        'action': 'turns_using',
        'record': dict(record),
        'turns': turn_rows,
        'limit': int(limit),
        'legacy_text': legacy_text,
    })


def format_owner_search(result: Mapping) -> str:
    return _rb.call('owner', {'action': 'format_owner_search', 'result': dict(result)})


def format_explanation(result: Mapping | None, item_id: str) -> str:
    return _rb.call('owner', {
        'action': 'format_explanation',
        'result': dict(result) if result is not None else None,
        'item_id': item_id,
    })


__all__ = ['TRUST_LEGEND', 'explain_memory_item', 'format_explanation', 'format_owner_search',
           'search_owner_memory', 'turns_using']
