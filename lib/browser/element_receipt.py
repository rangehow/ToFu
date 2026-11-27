"""Accept interactive-element results only with an executed-document receipt.

The Chrome worker binds its fixed, synchronous page collector's URL/title and
content to the documentId/frameId returned by the same executeScript call.
This validator checks that receipt at the public browser-command boundary for
all consumers. It does not authorize or initiate a command, replace the existing
pre-dispatch policies, or independently attest a malicious extension.
"""

from urllib.parse import urlsplit


_UNKNOWN_DOCUMENT = (
    'Interactive elements document identity unknown; reload or upgrade the '
    'browser extension and retry.')
_DENIED_DOCUMENT = 'Interactive elements document was denied by browser read policy.'


def _integer_id(value):
    if type(value) is int:
        return value
    if isinstance(value, str) and value.isascii() and value.isdecimal():
        return int(value)
    return None


def validate_interactive_result(result, *, tab_id, owner_user_id,
                                frame_id=None, expected_document_id=None):
    """Return (result, None), or (None, a non-content-bearing refusal)."""
    try:
        expected_tab = _integer_id(tab_id)
        if (expected_tab is None or expected_tab <= 0
                or (frame_id is not None and _integer_id(frame_id) != 0)
                or expected_document_id is not None
                or not isinstance(result, dict)):
            return None, _UNKNOWN_DOCUMENT
        identity = result.get('documentIdentity')
        url = result.get('url')
        if (not isinstance(identity, dict)
                or type(identity.get('tabId')) is not int
                or identity['tabId'] != expected_tab
                or type(identity.get('frameId')) is not int
                or identity['frameId'] != 0
                or not isinstance(identity.get('documentId'), str)
                or not identity['documentId'].strip()
                or not isinstance(url, str)
                or not isinstance(result.get('title'), str)
                or not isinstance(result.get('elements'), list)):
            return None, _UNKNOWN_DOCUMENT
        parsed = urlsplit(url)
        if parsed.scheme not in ('http', 'https') or not parsed.hostname:
            return None, _UNKNOWN_DOCUMENT
    except (TypeError, ValueError, OverflowError):
        return None, _UNKNOWN_DOCUMENT

    # This is an additional result acceptance check, not the pre-dispatch ban.
    # Policy sees the actual raw URL and exact owner, never a display projection.
    try:
        from .access import is_read_allowed
        if is_read_allowed(owner_user_id, url):
            return result, None
    except Exception:
        pass
    return None, _DENIED_DOCUMENT
