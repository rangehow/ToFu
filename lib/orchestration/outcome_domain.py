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

    @property
    def runtime_error(self) -> str:
        if self.category == 'incomplete':
            return self.stop_reason
        if self.category == 'failure':
            return self.error or self.stop_reason or 'flow execution failed'
        return ''

    @property
    def error_envelope(self) -> dict | None:
        detail = self.runtime_error
        if not detail:
            return None
        from lib.error_envelope import make_envelope
        incomplete = self.category == 'incomplete'
        return make_envelope(
            'generic',
            message=(
                '编排流程未完成\nOrchestration flow did not complete'
                if incomplete else
                '编排流程执行失败\nOrchestration flow execution failed'
            ),
            detail=detail,
            context='orchestration:execution',
            source='lib.orchestration.outcome_domain',
            raw=detail,
            severity='warning' if incomplete else 'error',
            retryable=False,
            hint=(
                '请查看运行轨迹和停止原因，调整输入或运行限制后重试。\n'
                'Review the trace and stop reason, then adjust the input or '
                'run limits before retrying.'
                if incomplete else
                '请查看运行轨迹和错误详情定位失败节点。\n'
                'Review the trace and error detail to locate the failed node.'
            ),
            extensions={'outcome': self.as_dict()},
        )

    def as_dict(self) -> dict:
        return {
            'format': OUTCOME_FORMAT,
            'category': self.category,
            'engine_status': self.engine_status,
            'lifecycle_status': self.lifecycle_status,
            'chat_status': self.chat_status,
            'ok': self.ok,
            'stop_reason': self.stop_reason,
            'finish_reason': self.finish_reason,
            'error': self.error,
        }

    def event_fields(self) -> dict:
        return {
            'ok': self.ok,
            'stop_reason': self.stop_reason,
            'lifecycle_status': self.lifecycle_status,
            'outcome_category': self.category,
            'finish_reason': self.finish_reason,
            'outcome': self.as_dict(),
        }


def classify_terminal_outcome(
    engine_status: str,
    *,
    error: str = '',
    failure_kind: str = '',
    reported_stop_reason: str = '',
    reported_ok: bool | None = None,
    loop_exits: list[dict] | tuple[dict, ...] = (),
    node_failures: list[dict] | tuple[dict, ...] = (),
) -> TerminalOutcome:
    """Classify an engine result once, before any transport projection."""
    res = _rust_call('lifecycle.classify_terminal_outcome', {
        'engine_status': str(engine_status or ''),
        'error': str(error or ''),
        'failure_kind': str(failure_kind or ''),
        'reported_stop_reason': str(reported_stop_reason or ''),
        'reported_ok': reported_ok,
        'loop_exits': list(loop_exits or ()),
        'node_failures': list(node_failures or ()),
    })
    return TerminalOutcome(**res)


def outcome_from_result(
    result: dict | None,
    *,
    failure_kind: str = '',
) -> TerminalOutcome:
    """Normalize canonical or legacy engine facts through one classifier."""
    res = _rust_call('lifecycle.outcome_from_result', {
        'result': result if isinstance(result, dict) else {},
        'failure_kind': str(failure_kind or ''),
    })
    return TerminalOutcome(**res)


__all__ = [
    'OUTCOME_CATEGORIES', 'OUTCOME_FORMAT', 'TerminalOutcome',
    'classify_terminal_outcome', 'outcome_from_result',
]
