"""Third-party plugin specs load in a process-order-independent order.

Tool specs append to one process-global list, and ``_assemble_tool_list``
projects that list verbatim onto the provider tool array. Prompt caching needs
the array's bytes (including order) to be identical for identical history, so a
plugin's *position* must not depend on how ``importlib.metadata`` happened to
enumerate its entry points on this host. ``discover_plugin_specs`` therefore
orders entry points by their stable name (then target).

The test drives two fake entry points in both enumeration orders and asserts
the appended plugin specs are ordered by plugin name either way.
"""

from __future__ import annotations

import unittest
from unittest import mock

import pytest

import lib.tools.registry as registry
from lib.tools.registry import ToolSpec


pytestmark = pytest.mark.unit

_PLUGIN_KEYS = {
    'zeta_plugin': '_order_zeta_spec',
    'alpha_plugin': '_order_alpha_spec',
}


class _EntryPoint:
    def __init__(self, name):
        self.name = name
        self.value = f'tests.fake:{name}'

    def load(self):
        key = _PLUGIN_KEYS[self.name]

        def register(register_tool_spec):
            register_tool_spec(ToolSpec(
                key=key,
                build=lambda ctx: [],
                phase='base',
                source='plugin',
                plugin_name=self.name,
            ))

        return register


def _append_order(entry_points, known):
    """Run discovery and return this call's newly appended plugin keys."""
    with mock.patch('importlib.metadata.entry_points',
                    return_value=entry_points):
        registry.discover_plugin_specs()
    now = [spec.key for spec in registry.all_specs()]
    return [key for key in now if key not in known]


class TestPluginRegistrationOrder(unittest.TestCase):
    def setUp(self):
        for key in _PLUGIN_KEYS.values():
            registry._TOOL_SPECS[:] = [
                spec for spec in registry._TOOL_SPECS if spec.key != key]
            registry._REGISTERED_KEYS.discard(key)
        self._known = {spec.key for spec in registry.all_specs()}

    def tearDown(self):
        for key in _PLUGIN_KEYS.values():
            registry._TOOL_SPECS[:] = [
                spec for spec in registry._TOOL_SPECS if spec.key != key]
            registry._REGISTERED_KEYS.discard(key)

    def test_entry_point_order_follows_stable_plugin_name(self):
        for names in (('zeta_plugin', 'alpha_plugin'),
                      ('alpha_plugin', 'zeta_plugin')):
            with self.subTest(names=names):
                self.setUp()
                appended = _append_order(
                    [_EntryPoint(name) for name in names], self._known)
                self.assertEqual(
                    appended,
                    [_PLUGIN_KEYS['alpha_plugin'],
                     _PLUGIN_KEYS['zeta_plugin']],
                    'plugin spec position must not depend on entry-point '
                    'enumeration order')


if __name__ == '__main__':
    unittest.main(verbosity=2)
