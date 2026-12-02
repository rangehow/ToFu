"""Model-facing DevTools Bridge boundary (Rust-backed)."""

from __future__ import annotations

from lib.browser import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)

_MAX_OUTPUT_CHARS = 60_000


def _url_is_visible(owner_user_id: str, value: str) -> bool:
    url = str(value or '').strip()
    if not url:
        return True
    allowed_map: dict[str, bool] = {}
    if url.lower().startswith(('http://', 'https://')):
        try:
            from lib.browser.access import is_read_allowed
            allowed_map[url] = bool(is_read_allowed(owner_user_id, url))
        except Exception as exc:
            logger.debug('[BrowserDevTools] URL policy failed closed: %s', exc)
            return False
        return allowed_map[url]
    # Non-HTTP(S) schemes (webpack, blob, data vs forbidden schemes) validated in Rust
    sanitized = _rust_bridge.call('devtools_sanitize', {
        'payload': {'entries': [{'url': url}]}, 'allowed_map': {},
    })
    return bool(sanitized.get('entries'))


def sanitize_devtools_result(payload: dict, *, owner_user_id: str) -> dict:
    """Filter nested source URLs, then redact credential-shaped values."""
    wire = dict(payload or {})
    urls = _rust_bridge.call(
        'devtools_extract_urls', {'payload': wire}, sanitize=True, nonjson_as_null=True,
    )
    allowed_map: dict[str, bool] = {}
    for url in urls:
        if url in allowed_map:
            continue
        try:
            from lib.browser.access import is_read_allowed
            allowed_map[url] = bool(is_read_allowed(owner_user_id, url))
        except Exception as exc:
            logger.debug('[BrowserDevTools] URL policy failed closed: %s', exc)
            allowed_map[url] = False
    return _rust_bridge.call(
        'devtools_sanitize',
        {'payload': wire, 'allowed_map': allowed_map},
        sanitize=True,
        nonjson_as_null=True,
    )


def _handle_devtools(fn_args, runtime):
    validated = _rust_bridge.call(
        'devtools_validate_args', {'fn_args': dict(fn_args or {})}, sanitize=True,
    )
    if not validated.get('ok'):
        return str(validated.get('error') or 'Error: unknown DevTools action.')
    data = validated['data']
    action = str(data['action'])
    try:
        from lib.browser.protocol import BrowserUpgradeRequired, require_capabilities
        require_capabilities(runtime.client_id, data['required_capabilities'])
    except BrowserUpgradeRequired as exc:
        return (
            'Error: browser extension upgrade required for DevTools Bridge; '
            f'missing capabilities: {", ".join(exc.missing)}')

    result, error = runtime.send('devtools', data['params'], timeout=35)
    if error:
        return f'Error using DevTools Bridge: {error}'
    if not isinstance(result, dict):
        return 'Error: browser returned an invalid DevTools result.'
    final_url = str(result.get('url') or '')
    if not final_url or not _url_is_visible(runtime.owner_user_id, final_url):
        return 'Error: DevTools result was denied by domain policy.'
    sanitized = sanitize_devtools_result(result, owner_user_id=runtime.owner_user_id)
    rendered = _rust_bridge.call('devtools_render_output', {
        'action': action, 'final_url': final_url, 'sanitized': sanitized,
    }, sanitize=True, nonjson_as_null=True)
    if not rendered.get('truncated'):
        return str(rendered['model_text'])
    from lib.tools.result_value import CapturedToolResult, ResultPart, TrustedResultText
    return TrustedResultText(
        str(rendered['truncated_text']),
        source_omitted=True,
        canonical=CapturedToolResult(
            (ResultPart('text', str(rendered['model_text'])),),
            source_coverage='complete',
            retention_coverage='complete',
        ),
    )


__all__ = ['_handle_devtools', 'sanitize_devtools_result']
