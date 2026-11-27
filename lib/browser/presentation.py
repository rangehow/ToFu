"""Owner-scoped, output-only browser URL and credential projection.

Entry points are :class:`BrowserPresentation` for a single presentation and
:meth:`BrowserPresentation.content` for a canonical text part.  URLs are
projected by ``network_evidence.redact_url`` and known values by the shared
credential-redaction authority.  This module never authorizes or navigates.
"""
from __future__ import annotations

from contextlib import contextmanager
import html
import json
import re
from urllib.parse import unquote, urlsplit

from .network_evidence import redact_url

# Match URL-shaped text only in browser presentation, never arbitrary project
# files or business data at rest.  Encoded slashes occur in titles/JSON strings.
_URL = re.compile(
    r'''(?i)\b(?:https?|wss?)(?::|%(?:25)*3a|&#(?:0*58|x0*3a);)'''
    r'''(?:(?:\\/|/|%(?:25)*2f|&#(?:0*47|x0*2f);)){2}[^\s"'<>]*''')
_RELATIVE_URL = re.compile(
    r'''(?i)(?<![\w:/])(?:/(?!/)[^\s"'<>]*\?[^\s"'<>]*'''
    r'''|\?[^\s"'<>]*=[^\s"'<>]*|\#[^\s"'<>]*(?:=|%3d|\?)[^\s"'<>]*)''')
_WITHHELD = '[Browser display withheld]'
_INVALID_ESCAPE = re.compile(r'%(?![0-9a-fA-F]{2})')


@contextmanager
def task_browser_presentation_scope(task):
    """Rebind the registered task's proven owner, tenant and request source."""
    from lib.identity import PrincipalContext, tenant_scope
    from lib.tasks_pkg.manager import task_user_id
    from lib.tool_results.credential_redaction import credential_redaction_scope

    owner = task_user_id(task)
    principal = PrincipalContext.from_payload(task['_principalContext'])
    tenant = task.get('_tenant_id')
    if ((tenant is not None and not isinstance(tenant, str))
            or tenant_scope(principal.tenant_id) != tenant_scope(tenant)):
        raise ValueError('browser task tenant does not match its principal')
    # The existing scope verifies a bound request repository against exactly
    # this owner/tenant and restores the previous context on every exit.
    with credential_redaction_scope(task=task, owner_user_id=owner):
        presentation = BrowserPresentation(owner)
        if not presentation.available:
            raise RuntimeError('browser presentation authority unavailable')
        yield presentation


def page_display_allowed(owner_user_id, raw_url):
    """Check the live read authority on the original, never a display URL."""
    try:
        owner = int(owner_user_id)
        if (owner < 1 or not isinstance(raw_url, str) or not raw_url
                or any(ord(c) < 32 or ord(c) == 127 for c in raw_url)
                or _INVALID_ESCAPE.search(raw_url)):
            return False
        parsed = urlsplit(raw_url)
        if parsed.scheme.lower() not in ('http', 'https') or not parsed.hostname:
            return False
        host = unquote(parsed.hostname, errors='strict')
        if (any(c.isspace() or c in '@\\/?#' for c in host)
                or '\\' in parsed.netloc):
            return False
        _ = parsed.port
        from lib.browser.access import is_read_allowed
        from lib.search.url_access import blocked_url_message
        return bool(is_read_allowed(owner, raw_url) and not blocked_url_message(raw_url))
    except (TypeError, ValueError, UnicodeError):
        return False
    except Exception:
        # Missing policy/identity is not an authorization to expose a title.
        return False


class BrowserPresentation:
    """One owner/tenant-bound redactor snapshot, built before clipping output."""

    def __init__(self, owner_user_id):
        self.available = True
        self._known = None
        if owner_user_id is None:
            return
        try:
            # Credential scope compares exact integer owner identities.
            owner = int(owner_user_id)
            if owner < 1:
                raise ValueError('invalid browser presentation owner')
            from lib.tool_results.credential_redaction import known_credential_redactor
            self._known = known_credential_redactor(owner_user_id=owner)
            if not callable(getattr(self._known, 'redact', None)):
                raise TypeError('invalid credential redactor')
        except Exception:
            # No original browser data is reflected if the safety authority is
            # unavailable or bound to another principal.
            self.available = False

    def url(self, value):
        if not self.available or not isinstance(value, str):
            return '[URL withheld]'
        # Exact known values may themselves contain '&' or other URL syntax;
        # redact them before parsing splits the value into unrelated pieces.
        source = self._known.redact(value) if self._known is not None else value
        safe = redact_url(source)
        if self._known is None:
            # No owner scope means owner-specific known values cannot be ruled
            # out; retain the path but do not echo an unverified query.
            head, mark, _query = safe.partition('?')
            return head + ('?[query withheld]' if mark else '')
        return self._known.redact(safe)

    def text(self, value):
        if not self.available or not isinstance(value, str):
            return _WITHHELD

        def replace(match):
            raw = match.group(0)
            normal = html.unescape(raw.replace('\\/', '/'))
            if re.match(r'(?i)^(?:https?|wss?)://', normal):
                # Leave normal escaped query bytes intact for the URL owner.
                projected = self.url(normal)
                if normal == raw:
                    return projected
                return '[URL withheld]' if projected != normal else raw
            try:
                for _ in range(2):
                    decoded = unquote(normal, errors='strict')
                    if decoded == normal:
                        break
                    normal = decoded
            except (UnicodeError, ValueError):
                return '[URL withheld]'
            if not re.match(r'(?i)^(?:https?|wss?)://', normal):
                return '[URL withheld]'
            # Preserve harmless source spelling, but never reconstruct a
            # partially decoded pseudo-navigation URL from sensitive text.
            return '[URL withheld]' if self.url(normal) != normal else raw

        source = self._known.redact(value) if self._known is not None else value
        safe = _URL.sub(replace, source)
        safe = _RELATIVE_URL.sub(
            lambda match: '[fragment withheld]' if match.group(0).startswith('#')
            else self.url(match.group(0)), safe)
        # Entirely encoded/HTML-escaped URL prefixes are ambiguous. Decode for
        # detection only; never print a decoded representation as authority.
        if safe == source and ('%' in source or '&' in source or '\\u' in source):
            try:
                decoded = html.unescape(unquote(source, errors='strict'))
                if decoded != source:
                    for match in _URL.finditer(decoded):
                        if self.url(match.group(0)) != match.group(0):
                            return _WITHHELD
                    if re.search(r'(?i)\b(?:https?|wss?)%25(?:3a|253a)', decoded):
                        return _WITHHELD
            except (UnicodeError, ValueError):
                return _WITHHELD
        return self._known.redact(safe) if self._known is not None else safe

    def content(self, text):
        """Project each JSON string independently, retaining canonical shape."""
        if not self.available:
            return _WITHHELD
        if not isinstance(text, str):
            return _WITHHELD
        if text.lstrip().startswith(('{', '[')):
            try:
                value = json.loads(text)
            except (ValueError, TypeError, RecursionError):
                # Ordinary textual output may start with '['.
                return self.text(text)
            try:
                projected = self._json(value)
                if projected != value:
                    return json.dumps(projected, ensure_ascii=False)
                return text
            except (ValueError, TypeError, RecursionError):
                return _WITHHELD
        return self.text(text)

    def _json(self, value):
        if isinstance(value, str):
            return self.text(value)
        if isinstance(value, list):
            return [self._json(item) for item in value]
        if isinstance(value, dict):
            out = {}
            for key, item in value.items():
                safe_key = self.text(key)
                if safe_key in out:
                    raise ValueError('redacted browser JSON keys collide')
                out[safe_key] = self._json(item)
            return out
        return value
