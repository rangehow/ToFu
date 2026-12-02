"""Envelope builders: :func:`make_envelope`, :func:`from_exception`, and
:func:`normalize_envelope` (Rust-backed).
"""

from __future__ import annotations

from typing import Any

from lib.error_envelope._classify import _extract_exc_info
from lib.error_envelope._rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)


def make_envelope(kind: str, *, message: str = '', detail: str = '',
                  model: str = '', context: str = '', source: str = '',
                  raw: str = '', severity: str | None = None,
                  retryable: bool | None = None,
                  hint: str | None = None,
                  title_key: str | None = None,
                  hint_key: str | None = None,
                  extensions: dict[str, Any] | None = None) -> dict[str, Any]:
    """Build a typed error envelope."""
    res = _rust_call('ee_make_envelope', {
        'kind': kind,
        'message': message or '',
        'detail': detail or '',
        'model': model or '',
        'context': context or '',
        'source': source or '',
        'raw': raw or '',
        'severity': severity,
        'retryable': None if retryable is None else bool(retryable),
        'hint': hint,
        'title_key': title_key,
        'hint_key': hint_key,
        'extensions': extensions,
    }, strict=False)
    if res.get('unknown_kind'):
        logger.warning('[ErrorEnvelope] Unknown kind=%r — downgrading to generic', kind)
    return res['envelope']


def from_exception(exc: BaseException, *, model: str = '',
                   context: str = '', source: str = 'llm',
                   kind: str | None = None) -> dict[str, Any]:
    """Build an envelope from an exception, classifying its kind."""
    from lib.llm.llm_errors import ProviderToolCallFloodError
    message, hint, extensions = '', None, None
    # Parsed by packages/tofu-xtask/src/execution_and_tokens.rs — keep verbatim.
    if isinstance(exc, ProviderToolCallFloodError):
        message = ('⚠️ 响应中重复工具调用超限，已主动停止\n'
                   'Repeated tool calls exceeded the response limit; stopped locally')
        hint = ('同一响应包含过多同参数调用，未采纳该工具批次。'
                '可手动重试；若再次发生，可切换模型或供应商。'
                '这不表示服务宕机，重复来源请查看请求溯源。\n'
                'The repeated tool batch was not adopted. Retry manually, or '
                'switch model/provider if it recurs. This does not indicate an '
                'outage; inspect request evidence for the repetition source.')
        extensions = {'failureStage': exc.failure_stage,
                      'providerErrorCode': 'tool_call_flood',
                      'identicalToolCalls': exc.count,
                      'identicalToolCallLimit': exc.limit,
                      'autoRetryExhausted': True}
        evidence = getattr(exc, 'tool_call_evidence', None)
        if isinstance(evidence, dict):
            extensions['toolCallEvidence'] = evidence
        archive_ref = getattr(exc, 'raw_archive_ref', None)
        if isinstance(archive_ref, dict):
            extensions['rawArchiveRef'] = archive_ref
    res = _rust_call('ee_from_exception', {
        'exc': _extract_exc_info(exc, full=True),
        'model': model or '',
        'context': context or '',
        'source': source or '',
        'kind': kind,
        'flood_message': message,
        'flood_hint': hint,
        'flood_extensions': extensions,
    }, strict=False)
    if res.get('unknown_kind'):
        logger.warning('[ErrorEnvelope] Unknown kind=%r — downgrading to generic', kind)
    return res['envelope']


def normalize_envelope(error: Any, *, context: str = '',
                       source: str = '',
                       require_complete: bool = False) \
        -> dict[str, Any] | None:
    """Normalize any error value through one closed-kind boundary."""
    if error is None:
        return None
    if isinstance(error, BaseException):
        return from_exception(error, context=context, source=source)
    if isinstance(error, dict):
        res = _rust_call('ee_normalize_envelope', {
            'value_type': 'dict',
            'dict_value': error,
            'fallback_raw': str(error)[:300] if not error.get('raw') else '',
            'context': context or '',
            'source': source or '',
            'require_complete': bool(require_complete),
        }, strict=False)
        return error if res['passthrough'] else res['envelope']
    if isinstance(error, str):
        return _rust_call('ee_normalize_envelope', {
            'value_type': 'str',
            'str_value': error,
            'context': context or '',
            'source': source or '',
        }, strict=False)['envelope']
    return _rust_call('ee_normalize_envelope', {
        'value_type': 'other',
        'str_value': str(error),
        'context': context or '',
        'source': source or '',
    }, strict=False)['envelope']
