"""Gateway keyword sanitization backed by Rust `tofu-core-utils`."""

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.llm_sanitize.context_sections import memoized_text
from lib.log import get_logger

logger = get_logger(__name__)
_ZWSP = '\u200b'


def gateway_blocked_term_sanitize(provider_id: str = '') -> bool:
    """Whether the request's gateway profile declares the blocked-term filter."""
    import lib as _lib
    from lib.provider.gateway_profiles import gateway_trait
    if provider_id:
        return bool(gateway_trait('blocked_term_sanitize', provider_id=provider_id))
    return bool(gateway_trait('blocked_term_sanitize',
                              base_url=getattr(_lib, 'LLM_BASE_URL', '')))


def _invisible_break(term: str) -> str:
    """Return ``term`` with a zero-width space after its first character."""
    return _rust_call('ls_invisible_break', {'term': term})


_GATEWAY_BLOCKED_TERMS = {
    term: term[0] + _ZWSP + term[1:]
    for term in ('习主席', '江主席', '赵总理', 'FLG', 'QNS')
}


def _sanitize_gateway_content(text: str, *, spans=(), part=0) -> str:
    """Replace gateway-blocked keywords with ZWSP-broken equivalents."""
    if not text:
        return text
    if spans:
        return _replace_gateway_terms(text, spans=spans, part=part)
    return memoized_text(('gateway_sanitize', text),
                         lambda: _replace_gateway_terms(text))


def _replace_gateway_terms(text: str, *, spans=(), part=0) -> str:
    res = _rust_call('ls_replace_gateway_terms', {
        'text': text,
        'terms': _GATEWAY_BLOCKED_TERMS,
        'spans': list(spans) if spans else None,
        'part': part,
    })
    if spans and res.get('spans') is not None:
        for orig, updated in zip(spans, res['spans']):
            orig.clear()
            orig.update(updated)
    replaced = res['replaced']
    if replaced:
        logger.debug('[Sanitize] Replaced %d gateway-blocked term(s): %s',
                     len(replaced), ', '.join(replaced))
    return res['text']


def _sanitize_messages(messages: list) -> list:
    """Apply gateway content sanitization to all message text content in place."""
    for msg in messages:
        content = msg.get('content')
        spans = msg.get('_contextLineageSpans', ())
        if isinstance(content, str):
            msg['content'] = _sanitize_gateway_content(content, spans=spans)
        elif isinstance(content, list):
            for part, block in enumerate(content):
                if isinstance(block, dict) and block.get('type') == 'text':
                    block['text'] = _sanitize_gateway_content(
                        block.get('text', ''), spans=spans, part=part)
    return messages
