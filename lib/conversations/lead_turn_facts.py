"""Per-Turn deliverable facts of a lead conversation, kept exact by the authority's Turn delta."""
from __future__ import annotations

import threading
import time
from collections.abc import Callable, Iterable, Mapping
from dataclasses import dataclass
from typing import Any

from lib.conversations import _rust_bridge as _rb
from lib.storage.errors import StorageError, is_resource_bound_refusal
from lib.ttl_cache import TTLCache
from lib.weak_lock_pool import WeakLockPool

TURN_TOMBSTONE_RETENTION_SECONDS = 7 * 24 * 60 * 60
TURN_PAGE_LIMIT = 64
Facts = Mapping[str, Any]


@dataclass(frozen=True)
class _Entry:
    watermark_ms: int
    facts: Mapping[str, Facts]


def _walk(conversation_id: str, owner: int) -> Iterable[Mapping[str, Any]]:
    from lib.turn_lifecycle import lane_turns_newest_first
    return (row for row, _ in lane_turns_newest_first(conversation_id, user_id=owner, page_limit=TURN_PAGE_LIMIT))


def _delta(conversation_id: str, owner: int, since_ms: int, known: Mapping[str, int]) -> Mapping[str, Any]:
    from lib.turn_lifecycle import turns_changed_since
    return turns_changed_since(conversation_id, user_id=owner, since_ms=since_ms, known_revisions=known)


def _main_lane(turn: Mapping[str, Any]) -> bool:
    return (turn.get('laneId') or 'main') == 'main'


class LeadTurnFacts:
    def __init__(self, derive: Callable[[Mapping[str, Any]], Facts], *,
                 walk: Callable[[str, int], Iterable[Mapping[str, Any]]] = _walk,
                 delta: Callable[[str, int, int, Mapping[str, int]], Mapping[str, Any]] = _delta,
                 now_ms: Callable[[], int] = lambda: int(time.time() * 1000)) -> None:
        self._derive, self._walk, self._delta, self._now_ms = derive, walk, delta, now_ms
        self._entries = TTLCache(TURN_TOMBSTONE_RETENTION_SECONDS, name='lead_turn_facts')
        self._locks: WeakLockPool[tuple[int, str], Any] = WeakLockPool(threading.Lock)

    def read(self, owner: int, conversation_id: str) -> list[Facts]:
        key = (owner, conversation_id)
        with self._locks.lock_for(key):
            entry = self._entries.get(key)
            entry = self._advance(owner, conversation_id, entry) if entry is not None else None
            if entry is None:
                entry = self._build(owner, conversation_id)
            self._entries.set(key, entry)
        return sorted(entry.facts.values(), key=lambda f: -(f.get('ordinal') or 0))

    def _advance(self, owner: int, conversation_id: str, entry: _Entry) -> _Entry | None:
        known = {tid: f['revision'] for tid, f in entry.facts.items() if type(f.get('revision')) is int}
        try:
            delta = self._delta(conversation_id, owner, entry.watermark_ms, known)
        except StorageError as exc:
            if not is_resource_bound_refusal(exc):
                raise
            return None
        facts = dict(entry.facts)
        for tid in delta['deletedTurnIds']:
            facts.pop(tid, None)
        for turn in delta['turns']:
            if _main_lane(turn):
                facts[turn['turnId']] = self._derive(turn)
            else:
                facts.pop(turn['turnId'], None)
        return _Entry(delta['serverNowMs'], facts)

    def _build(self, owner: int, conversation_id: str) -> _Entry:
        watermark = self._delta(conversation_id, owner, self._now_ms(), {})['serverNowMs']
        facts: dict[str, Facts] = {}
        for turn in self._walk(conversation_id, owner):
            if _main_lane(turn):
                facts.setdefault(turn['turnId'], self._derive(turn))
        return _Entry(watermark, facts)
