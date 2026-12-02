"""Pure queue-summary normalization shared by providers and resource presenters."""
from __future__ import annotations
from . import _ops_rust_bridge as _ops_bridge


def queue_resources(response, expected_queue):
    return _ops_bridge.call('environments.queue_resources',
                            {'response': response, 'expected_queue': expected_queue})
