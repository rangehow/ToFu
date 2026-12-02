"""Optional PyO3 thread registry tests (gated on optional tofu_scheduler wheel)."""
from __future__ import annotations

import threading

import pytest

try:
    import tofu_scheduler as _pyo3_native
except ImportError:
    _pyo3_native = None

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(_pyo3_native is None,
                       reason='optional PyO3 extension absent'),
]


class FakeThread:
    def __init__(self, alive):
        self._alive = alive

    def is_alive(self):
        return self._alive


def test_registry_mapping_semantics():
    registry = _pyo3_native.ThreadRegistry()
    first, second = FakeThread(True), FakeThread(False)
    assert registry.get('a') is None
    assert registry.get('a', 'default') == 'default'
    registry['a'] = first
    assert registry['a'] is first
    assert registry.get('a') is first
    assert len(registry) == 1 and 'a' in registry
    registry['b'] = second
    assert list(registry.values()) == [first, second] or list(
        registry.values()) == [second, first]
    assert dict(registry.items()) == {'a': first, 'b': second}
    assert registry.pop('a') is first
    assert registry.pop('a', 'missing') == 'missing'
    assert len(registry) == 1
    registry.clear()
    assert len(registry) == 0


def test_registry_alive_and_remove_if():
    registry = _pyo3_native.ThreadRegistry()
    alive, dead = FakeThread(True), FakeThread(False)
    registry['alive'] = alive
    registry['dead'] = dead
    assert registry.alive('alive') is True
    assert registry.alive('dead') is False
    assert registry.alive('missing') is False
    assert registry.remove_if('alive', dead) is False
    assert registry.alive('alive') is True
    assert registry.remove_if('alive', alive) is True
    assert registry.get('alive') is None


def test_real_thread_registry_alive():
    registry = _pyo3_native.ThreadRegistry()
    thread = threading.Thread(target=lambda: None)
    registry['t'] = thread
    assert registry.alive('t') is False
    thread.start()
    thread.join()
    assert registry.alive('t') is False
