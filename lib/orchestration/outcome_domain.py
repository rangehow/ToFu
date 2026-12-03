"""Transport-neutral terminal outcome model and classification policy (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass
from typing import Final

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.wire_formats import OUTCOME_FORMAT

OUTCOME_CATEGORIES: Final = ('success', 'incomplete', 'failure', 'aborted')


@dataclass(frozen=True)
class TerminalOutcome:
    """Meaning of one terminal flow result across every application adapter."""

    category: str
    engine_status: str
    lifecycle_status: str
    chat_status: str
    ok: bool
    stop_reason: str
    finish_reason: str
    error: str = ''

    def _details(self) -> dict:
        return _rust_call('service.outcome_details', {'outcome': {
            'category': self.category, 'engine_status': self.engine_status,
            'lifecycle_status': self.lifecycle_status, 'chat_status': self.chat_status,
            'ok': self.ok, 'stop_reason': self.stop_reason,
            'finish_reason': self.finish_reason, 'error': self.error,
        }})

    @property
    def runtime_error(self) -> str:
        return self._details()['runtime_error']

    @property
    def error_envelope(self) -> dict | None:
        args = self._details()['envelope_args']
        if not args:
            return None
        from lib.error_envelope import make_envelope
        kind = args.pop('kind', 'generic')
        return make_envelope(kind, **args)

    def as_dict(self) -> dict:
        return self._details()['as_dict']

    def event_fields(self) -> dict:
        return self._details()['event_fields']


def classify_terminal_outcome(
    engine_status: str, *, error: str = '', failure_kind: str = '',
    reported_stop_reason: str = '', reported_ok: bool | None = None,
    loop_exits: list[dict] | tuple[dict, ...] = (),
    node_failures: list[dict] | tuple[dict, ...] = (),
) -> TerminalOutcome:
    return TerminalOutcome(**_rust_call('lifecycle.classify_terminal_outcome', {
        'engine_status': str(engine_status or ''), 'error': str(error or ''),
        'failure_kind': str(failure_kind or ''),
        'reported_stop_reason': str(reported_stop_reason or ''),
        'reported_ok': reported_ok,
        'loop_exits': list(loop_exits or ()), 'node_failures': list(node_failures or ()),
    }))


def outcome_from_result(result: dict | None, *, failure_kind: str = '') -> TerminalOutcome:
    return TerminalOutcome(**_rust_call('lifecycle.outcome_from_result', {
        'result': result if isinstance(result, dict) else {},
        'failure_kind': str(failure_kind or ''),
    }))


__all__ = [
    'OUTCOME_CATEGORIES', 'OUTCOME_FORMAT', 'TerminalOutcome',
    'classify_terminal_outcome', 'outcome_from_result',
]
