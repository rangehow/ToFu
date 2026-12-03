"""lib/llm_dispatch/slot_pool.py — Live slots and selection scopes (Rust-backed)."""

from __future__ import annotations

from collections.abc import Iterable, MutableSequence

from lib.llm_dispatch import _rust_bridge as _bridge

__all__ = ['SlotPool']


class SlotPool(MutableSequence):
    """All live slots, plus per-provider, configured-only and key-health views."""

    def __init__(self, slots: Iterable = ()):
        self._slots: dict[int, object] = {}
        self._handle: int = int(_bridge.call('slot_pool_create', {})['handle'])
        self._gen: int = _bridge.daemon_generation()
        self._replace(slots)

    def __del__(self):
        handle = getattr(self, '_handle', None)
        gen = getattr(self, '_gen', None)
        if handle is not None and gen is not None:
            _bridge.queue_drop('slot_pool_drop', handle, gen)

    def _ensure_generation(self) -> int:
        """Return a handle live in the current daemon generation.

        A daemon restart (binary change, crash recovery, test seam) invalidates
        every Rust handle.  The pool's Python membership is authoritative, so
        recreate the handle and re-register the same slots instead of failing
        the next selection with ``unknown slot_pool handle``.
        """
        if self._gen != _bridge.live_generation():
            self._handle = int(_bridge.call('slot_pool_create', {})['handle'])
            self._gen = _bridge.daemon_generation()
            self._replace(self._slots.values())
        return self._handle

    def _encode(self, slots: list, *, reuse_existing: bool = False) -> list[dict]:
        entries = []
        for slot in slots:
            sid = id(slot)
            if reuse_existing and sid in self._slots:
                ns, key_name = '', ''
            else:
                ns = slot.key_stats_provider_id()
                key_name = slot.key_stats_key_name()
            entries.append({
                'slot_id': sid,
                'provider_id': slot.provider_id,
                'request_scoped': bool(slot.request_scoped),
                'key_stats_namespace': ns,
                'key_stats_key_name': key_name,
            })
        return entries

    def _replace(self, slots: Iterable) -> None:
        items = list(slots)
        entries = self._encode(items)
        _bridge.call('slot_pool_replace', {'handle': self._ensure_generation(), 'entries': entries})
        self._slots = {entry['slot_id']: slot for entry, slot in zip(entries, items)}

    def _resolve(self, ids: list[int]) -> list:
        slots = self._slots
        return [slots[sid] for sid in ids]

    def __len__(self) -> int:
        return int(_bridge.call('slot_pool_len', {'handle': self._ensure_generation()}))

    def __iter__(self):
        return iter(self.copy())

    def __reversed__(self):
        return reversed(self.copy())

    def __getitem__(self, index):
        return self.copy()[index]

    def __eq__(self, other):
        return self.copy() == (other.copy() if isinstance(other, SlotPool) else other)

    def __repr__(self):
        return repr(self.copy())

    def copy(self) -> list:
        return self._resolve(_bridge.call('slot_pool_ordered_ids', {'handle': self._ensure_generation()}))

    def index(self, value, *bounds):
        return self.copy().index(value, *bounds)

    def __add__(self, other):
        return self.copy() + (other.copy() if isinstance(other, SlotPool) else other)

    def __radd__(self, other):
        return other + self.copy()

    def __mul__(self, count):
        return self.copy() * count

    __rmul__ = __mul__

    def scope(self, pin: str | None) -> list:
        return self._resolve(_bridge.call('slot_pool_scope', {'handle': self._ensure_generation(), 'pin': pin}))

    def by_provider(self, provider_id: str) -> list:
        return self._resolve(_bridge.call('slot_pool_by_provider', {
            'handle': self._ensure_generation(), 'provider_id': provider_id,
        }))

    def key_stats_key_names(self, namespace: str) -> tuple[str, ...]:
        return tuple(_bridge.call('slot_pool_key_names', {
            'handle': self._ensure_generation(), 'namespace': namespace,
        }))

    def publish(self, slots: Iterable) -> None:
        items = list(slots)
        entries = self._encode(items, reuse_existing=True)
        _bridge.call('slot_pool_publish', {'handle': self._ensure_generation(), 'entries': entries})
        for entry, slot in zip(entries, items):
            self._slots[entry['slot_id']] = slot

    def withdraw(self, slots: Iterable) -> set[int]:
        own_ids = [id(slot) for slot in slots]
        if not own_ids:
            return set()
        removed = set(_bridge.call('slot_pool_withdraw', {
            'handle': self._ensure_generation(), 'slot_ids': own_ids,
        }))
        for sid in removed:
            self._slots.pop(sid, None)
        return removed

    def replace_configured(self, slots: Iterable) -> None:
        self._replace(list(slots) + [s for s in self if s.request_scoped])

    def append(self, slot) -> None:
        self._replace(self.copy() + [slot])

    def extend(self, slots) -> None:
        self._replace(self.copy() + list(slots))

    def insert(self, index, slot) -> None:
        slots = self.copy()
        slots.insert(index, slot)
        self._replace(slots)

    def remove(self, slot) -> None:
        slots = self.copy()
        slots.remove(slot)
        self._replace(slots)

    def pop(self, index=-1):
        slots = self.copy()
        slot = slots.pop(index)
        self._replace(slots)
        return slot

    def clear(self) -> None:
        self._replace(())

    def sort(self, *args, **kwargs) -> None:
        slots = self.copy()
        slots.sort(*args, **kwargs)
        self._replace(slots)

    def reverse(self) -> None:
        self._replace(reversed(self.copy()))

    def __setitem__(self, index, value) -> None:
        slots = self.copy()
        slots[index] = value
        self._replace(slots)

    def __delitem__(self, index) -> None:
        slots = self.copy()
        del slots[index]
        self._replace(slots)

    def __iadd__(self, slots):
        self.extend(slots)
        return self

    def __imul__(self, count):
        self._replace(self.copy() * count)
        return self
