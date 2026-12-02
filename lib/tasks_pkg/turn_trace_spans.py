"""Pure event-to-span projection for one trace read (single-path Rust)."""
from __future__ import annotations

from lib.tasks_pkg._core_rust_bridge import call as _rust_call
from lib.turn_trace_contract import _bounded_trace_text


def _span(span_id, parent, depth, kind, name, t_start, status='running', attrs=None):
    return {
        'spanId': span_id,
        'parent': parent,
        'depth': depth,
        'kind': kind,
        'name': name,
        'tStart': int(t_start) if t_start is not None else None,
        'tEnd': None,
        'status': status,
        'attrs': attrs or {},
    }


def _close(span, t_end, status=None):
    if span.get('tEnd') is None:
        span['tEnd'] = int(t_end) if t_end is not None else None
    if status:
        span['status'] = status


def _safe_nonnegative_int(value, default=0):
    return _rust_call(
        'turn_trace.safe_nonnegative_int',
        {'value': value, 'default': default},
        sanitize=True,
    )


def _safe_seconds_to_ms(value, default=0.0):
    return _rust_call(
        'turn_trace.safe_seconds_to_ms',
        {'value': value, 'default': default},
        sanitize=True,
    )


def _admission_waiter_identity(p, owner):
    round_key = p.get('roundNum')
    return {
        'waiterCallId': _bounded_trace_text(p.get('toolCallId'), 96),
        'waiterRoundKey': (
            str(round_key)
            if round_key is not None
            else (owner['attrs'].get('roundKey', '') if owner else '')
        ),
        'waiterQuery': (owner['attrs'].get('query') or '') if owner else '',
    }


class TraceSpanFold:
    """Thin facade buffering rows for single-path pure-Rust `turn_trace.fold_spans`."""

    def __init__(
        self,
        *,
        t0,
        running,
        status,
        t_end_turn,
        flow_seen,
        phase_rules,
        phase_close_types,
        apply_budget,
        startup_stages=None,
    ):
        self.start_ms = t0
        self.end_ms = t_end_turn
        self.running = running
        self.status = status
        self.flow_seen = flow_seen
        self.phase_rules = dict(phase_rules)
        self.phase_close_types = list(phase_close_types)
        self.apply_budget = apply_budget
        self.startup_stages = dict(startup_stages or {})
        self._rows: list[dict] = []
        self.spans: list[dict] = []
        self.round_order: list[str] = []
        self.saw_round_markers = False
        self.saw_step_markers = False
        self.lost_request_rounds = 0

    def consume(self, row):
        self._rows.append(row)

    def finish(self, boundary_ms):
        res = _rust_call(
            'turn_trace.fold_spans',
            {
                't0': self.start_ms,
                'running': bool(self.running),
                'status': self.status,
                't_end_turn': self.end_ms,
                'flow_seen': bool(self.flow_seen),
                'boundary_ms': boundary_ms,
                'rows': self._rows,
                'phase_rules': self.phase_rules,
                'phase_close_types': self.phase_close_types,
                'startup_stages': self.startup_stages,
            },
            sanitize=True,
        )
        self.spans = res['spans']
        self.round_order = res['round_order']
        self.saw_round_markers = bool(res['saw_round_markers'])
        self.saw_step_markers = bool(res['saw_step_markers'])
        self.flow_seen = bool(res['flow_seen'])
        self.lost_request_rounds = int(res['lost_request_rounds'])
