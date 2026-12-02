"""Complete producer execution state retained independently of output previews (Rust-backed)."""
from __future__ import annotations

from lib.research import _rust_bridge as _rb

STATES = {
    'planned': 'planned',
    'queued': 'queued', 'pending': 'queued', 'submitted': 'queued', 'accepted': 'queued',
    'running': 'running', 'in_progress': 'running',
    'completed': 'completed', 'done': 'completed', 'succeeded': 'completed',
    'failed': 'failed', 'error': 'failed', 'rejected': 'failed',
    'cancelled': 'failed', 'canceled': 'failed', 'aborted': 'failed',
}
STATE_VALUES = frozenset(STATES.values())


def normalize_execution_observation(value):
    return _rb.call('research_normalize_execution_observation', {'value': value}, sanitize=True)


def extract_execution_observation(payload):
    return _rb.call('research_extract_execution_observation', {'payload': payload}, sanitize=True)


def provider_scope_for_tool(tool, bindings=()):
    return _rb.call(
        'research_provider_scope_for_tool',
        {'tool': str(tool), 'bindings': list(bindings)},
        sanitize=True,
    )


class ExecutionStateReducer:
    """Fold chronological execution observations in Rust without retaining receipt history."""

    def __init__(self):
        self._handle = int(_rb.call('research_execution_reducer_create'))
        self._gen = _rb.daemon_generation()
        self._status = 'planned'
        self._retained_jobs = 0

    def __del__(self):
        handle = getattr(self, '_handle', None)
        if handle is not None:
            _rb.queue_drop(
                'research_execution_reducer_drop',
                {'handle': handle},
                getattr(self, '_gen', None),
            )
            self._handle = None

    def observe(self, receipt, state):
        if not isinstance(state, str):
            raise ValueError('Invalid Research reduced execution state')
        snap = _rb.call(
            'research_execution_reducer_observe',
            {'handle': self._handle, 'receipt': receipt, 'state': state},
            sanitize=True,
        )
        self._status = snap['status']
        self._retained_jobs = int(snap['retained_jobs'])

    @property
    def retained_jobs(self):
        return self._retained_jobs

    @property
    def status(self):
        return self._status


def reduce_execution_state(receipt_states):
    """Consume (receipt, parsed state) pairs once, including complete paged streams."""
    pairs = []
    for receipt, state in receipt_states:
        if not isinstance(state, str):
            raise ValueError('Invalid Research reduced execution state')
        pairs.append([receipt, state])
    return _rb.call('research_reduce_execution_state', {'receipt_states': pairs}, sanitize=True)


def receipt_execution_status(receipt, *, remote):
    """Transport success is not remote job completion."""
    return _rb.call(
        'research_receipt_execution_status',
        {'receipt': receipt, 'remote': bool(remote)},
        sanitize=True,
    )


def execution_state_parser(bindings=()):
    """Freeze tool membership once for a chronological receipt pass."""
    from lib.paper.tools import paper_effective_tool_name
    run_cmd = paper_effective_tool_name('run_command')
    frozen_bindings = list(bindings)

    def parse(receipt):
        return _rb.call(
            'research_parse_execution_state',
            {
                'receipt': receipt,
                'bindings': frozen_bindings,
                'run_command_effective_name': run_cmd,
            },
            sanitize=True,
        )

    return parse


def iter_execution_states(receipts, bindings=()):
    """Parse relevant receipts once; captured scoped jobs remain relevant across bindings."""
    from lib.paper.tools import paper_effective_tool_name
    run_cmd = paper_effective_tool_name('run_command')
    pairs = _rb.call(
        'research_iter_execution_states',
        {
            'receipts': list(receipts),
            'bindings': list(bindings),
            'run_command_effective_name': run_cmd,
        },
        sanitize=True,
    )
    for receipt, state in pairs:
        yield receipt, state
