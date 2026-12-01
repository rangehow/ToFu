"""Common current-source assessment for task consumers and owner review evidence.

Thin wrapper over the pure-Rust `tofu-memory-cli` working-facts engine.
"""

from lib.memory import _rust_bridge as _rb


def assess_dependency(fact, first_revision, last_revision):
    status, reasons = _rb.call('working-facts', {
        'action': 'assess_dependency',
        'fact': fact,
        'first_revision': first_revision,
        'last_revision': last_revision,
    })
    return status, reasons
