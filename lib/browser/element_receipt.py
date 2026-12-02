"""Accept interactive-element results only with an executed-document receipt (Rust-backed)."""

from . import _rust_bridge

_UNKNOWN_DOCUMENT = (
    'Interactive elements document identity unknown; reload or upgrade the '
    'browser extension and retry.')
_DENIED_DOCUMENT = 'Interactive elements document was denied by browser read policy.'


def validate_interactive_result(result, *, tab_id, owner_user_id,
                                frame_id=None, expected_document_id=None):
    """Return (result, None), or (None, a non-content-bearing refusal)."""
    verdict = _rust_bridge.call(
        'element_receipt_validate',
        {
            'result': result,
            'tab_id': tab_id,
            'frame_id': frame_id,
            'expected_document_id': expected_document_id,
        },
        sanitize=True,
    )
    if not verdict.get('ok'):
        return None, str(verdict.get('error') or _UNKNOWN_DOCUMENT)
    url = str(verdict['url'])
    try:
        from .access import is_read_allowed
        if is_read_allowed(owner_user_id, url):
            return result, None
    except Exception:
        pass
    return None, _DENIED_DOCUMENT
