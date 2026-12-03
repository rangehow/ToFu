"""Pricing state revision: one monotonic stamp for every runtime price input (Rust-backed)."""

from __future__ import annotations

import threading

from lib.error_envelope import _rust_bridge as _bridge

_revision_lock = threading.Lock()
_revision = 0


def pricing_revision() -> int:
    """Return the current pricing revision (read it before reading prices)."""
    return _revision


def bump_pricing_revision() -> int:
    """Record that pricing inputs changed (call after publishing them)."""
    global _revision
    with _revision_lock:
        _revision = int(_bridge.call('pr_revision_bump', {'floor': _revision}))
        return _revision


class RevisionedTable(dict):
    """A shared pricing table whose every top-level write bumps the revision."""

    __slots__ = ()

    def __setitem__(self, key, value):
        dict.__setitem__(self, key, value)
        bump_pricing_revision()

    def __delitem__(self, key):
        dict.__delitem__(self, key)
        bump_pricing_revision()

    def __ior__(self, other):
        dict.update(self, other)
        bump_pricing_revision()
        return self

    def clear(self):
        dict.clear(self)
        bump_pricing_revision()

    def pop(self, *args):
        value = dict.pop(self, *args)
        bump_pricing_revision()
        return value

    def popitem(self):
        item = dict.popitem(self)
        bump_pricing_revision()
        return item

    def setdefault(self, key, default=None):
        value = dict.setdefault(self, key, default)
        bump_pricing_revision()
        return value

    def update(self, *args, **kwargs):
        dict.update(self, *args, **kwargs)
        bump_pricing_revision()

    def __reduce_ex__(self, _protocol):
        return dict, (dict(self),)


__all__ = ['RevisionedTable', 'bump_pricing_revision', 'pricing_revision']
