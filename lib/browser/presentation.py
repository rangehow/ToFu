"""Owner-scoped, output-only browser URL and credential projection (Rust-backed)."""
from __future__ import annotations

from contextlib import contextmanager
import json
import re

from . import _rust_bridge

_WITHHELD = '[Browser display withheld]'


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
    with credential_redaction_scope(task=task, owner_user_id=owner):
        presentation = BrowserPresentation(owner)
        if not presentation.available:
            raise RuntimeError('browser presentation authority unavailable')
        yield presentation


def page_display_allowed(owner_user_id, raw_url):
    """Check the live read authority; ``None`` means policy was unavailable."""
    try:
        if not _rust_bridge.call(
            'presentation_validate_display_url',
            {'owner_user_id': owner_user_id, 'raw_url': raw_url},
            sanitize=True,
        ):
            return False
        owner = int(owner_user_id)
        from lib.browser.access import is_read_allowed
        from lib.search.url_access import blocked_url_message
        return bool(is_read_allowed(owner_user_id, raw_url)
                    and not blocked_url_message(raw_url, owner_user_id=owner))
    except (TypeError, ValueError, UnicodeError):
        return False
    except Exception:
        return None


class BrowserPresentation:
    """One owner/tenant-bound redactor snapshot, built before clipping output."""

    def __init__(self, owner_user_id):
        self.available = True
        self._known = None
        self._marker_pattern = None
        if owner_user_id is None:
            return
        try:
            owner = int(owner_user_id)
            if owner < 1:
                raise ValueError('invalid browser presentation owner')
            from lib.tool_results.credential_redaction import (
                KnownCredentialRedactor, known_credential_redactor,
            )
            self._known = known_credential_redactor(owner_user_id=owner)
            if not isinstance(self._known, KnownCredentialRedactor):
                raise TypeError('invalid credential redactor')
            markers = {item[2] for item in self._known.variants}
            if markers:
                self._marker_pattern = re.compile('|'.join(
                    re.escape(marker) for marker in sorted(markers, key=len, reverse=True)))
        except Exception:
            self.available = False

    def _redact_known(self, value):
        if self._known is None:
            return value
        safe = self._known.redact(value)
        return self._marker_pattern.sub('[redacted]', safe) if self._marker_pattern else safe

    def url(self, value):
        if not self.available or not isinstance(value, str):
            return '[URL withheld]'
        source = self._redact_known(value)
        safe = str(_rust_bridge.call('presentation_url', {
            'source': source, 'has_known': self._known is not None,
        }))
        return self._redact_known(safe) if self._known is not None else safe

    def text(self, value):
        if not self.available or not isinstance(value, str):
            return _WITHHELD
        source = self._redact_known(value)
        known_map: dict[str, str] = {}
        if self._known is not None and any(tok in source for tok in ('%', '&', '\\/', '\\u')):
            candidates = _rust_bridge.call('presentation_extract_candidates', {'source': source})
            for cand in candidates:
                red = self._redact_known(cand)
                if red != cand:
                    known_map[cand] = red
        safe = str(_rust_bridge.call('presentation_text', {
            'source': source,
            'has_known': self._known is not None,
            'known_map': known_map,
        }))
        return self._redact_known(safe)

    def content(self, text):
        """Project each JSON string independently, retaining canonical shape."""
        if not self.available or not isinstance(text, str):
            return _WITHHELD
        if self._known is None:
            res = _rust_bridge.call('presentation_content', {
                'text': text, 'has_known': False, 'known_map': {},
            })
            return str(res.get('output', _WITHHELD))
        if text.lstrip().startswith(('{', '[')):
            try:
                value = json.loads(text)
            except (ValueError, TypeError, RecursionError):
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
