"""Content-free cache evidence from a sealed request and its provider outcome."""

from lib.cost import observed_cache_read, reported_responses_input_usage, split_input_tokens
from lib.llm._rust_bridge import call as _rust_call
from lib.llm.request import AdmittedRequest
from lib.llm.request_prefix import request_history_field
from lib.llm.sent_frame import (
    FRAME_CONTENT_ENCODINGS,
    FRAME_KINDS,
    FRAME_TRANSPORTS,
    SentFrame,
)

CACHE_EXCHANGE_KEY = '_cache_exchange'
FULL_REASONS = (
    'no_checkpoint', 'request_fields_changed', 'input_not_list',
    'history_shortened', 'history_changed', 'previous_output_changed',
    'empty_delta', 'non_application_delta', 'provider_reconnect',
)


def cache_exchange_receipt(
        request, usage: dict, *, transport: str,
        verified: bool, sent_items: int | None = None, incremental: bool = False,
        full_reason: str = '', reused_connection: bool = False,
        reused_idle_connection: bool = False, frame: SentFrame | None = None,
) -> dict | None:
    """Separate actual frame size from the provider's logical token counts."""
    if not isinstance(request, AdmittedRequest):
        return None

    frame = _matching_frame(request, transport, frame)
    if frame is not None:
        logical_items = frame.logical_items
        sent_items = frame.sent_items if frame.sent_items is not None else logical_items
        incremental = frame.kind == 'incremental'
        full_reason = frame.reason
    else:
        logical = request.sealed_items(request_history_field(request.protocol))
        logical_items = len(logical) if logical is not None else None
    if request.protocol == 'responses':
        observed = reported_responses_input_usage(usage) or {}
        provider_input = observed.get('input_tokens')
        provider_cached = observed.get('cache_read')
    elif request.protocol == 'anthropic':
        provider_input = usage.get('_wire_anthropic_input_tokens')
        provider_cached = usage.get('_wire_anthropic_cached_tokens')
    else:
        provider_cached = observed_cache_read(usage)
        raw_input = usage.get('prompt_tokens', usage.get('input_tokens'))
        provider_input = None
        if type(raw_input) is int and raw_input >= 0:
            try:
                provider_input = split_input_tokens(usage)[1]
            except (TypeError, ValueError, OverflowError):
                pass
    receipt = {
        'protocol': request.protocol,
        'transport': transport,
        'verified': verified,
        'logical_input_items': logical_items,
        'sent_input_items': logical_items if sent_items is None else sent_items,
        'incremental': incremental,
        'reused_connection': reused_connection,
        'reused_idle_connection': reused_idle_connection,
        'full_reason': full_reason or None,
        'provider_input_tokens': provider_input,
        'provider_cached_tokens': provider_cached,
    }
    if frame is not None:
        receipt['frame_sha256'] = frame.sha256
        receipt['frame_bytes'] = frame.byte_length
        receipt['frame_kind'] = frame.kind
        receipt['frame_reason'] = frame.reason or None
        receipt['frame_content_encoding'] = frame.content_encoding
    return receipt


def _matching_frame(request, transport, frame):
    """``frame`` only when it names this request's bytes on this transport."""
    if not isinstance(frame, SentFrame):
        return None
    if (frame.transport != transport or frame.protocol != request.protocol
            or frame.semantic_id != request.semantic_id
            or frame.request_prefix_id != request.provider_prefix_id):
        return None
    return frame


def loggable_cache_exchange(receipt) -> dict | None:
    """Keep log records bounded even for a custom or legacy usage producer."""
    if not isinstance(receipt, dict):
        return None
    return _rust_call("wire_loggable_cache_exchange", {"receipt": receipt})
