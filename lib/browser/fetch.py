"""lib/browser/fetch.py — Fetch a URL using the browser extension."""

import re
import threading
import time
from dataclasses import dataclass
from email.utils import parsedate_to_datetime
from urllib.parse import urlsplit

from lib.browser.log_safety import text_for_log, url_for_log
from lib.browser.queue import is_extension_connected, send_browser_command
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = ['BrowserFetchOutcome', 'browser_fetch_document_http',
           'fetch_url_via_browser', 'fetch_url_via_browser_outcome',
           'last_browser_fallback']


@dataclass(frozen=True)
class BrowserFetchOutcome:
    """One authorized browser attempt; content extraction is not HTTP success."""

    kind: str
    http_status: int | None = None
    retry_after: str | None = None
    content: str | None = None
    url: str = ''
    reason: str = ''


def browser_fetch_document_http(result):
    """Validate wire status; caller must authorize the initial and final URLs.

    This preserves the raw HTML consumer's existing policy boundary; the
    receipt is untrusted until its URL has passed that caller's access checks.
    """
    if not isinstance(result, dict) or not isinstance(result.get('url'), str):
        return None, None
    try:
        final = urlsplit(result['url'])
        if final.scheme.lower() not in ('http', 'https') or not final.hostname:
            return None, None
    except ValueError:
        return None, None
    if not isinstance(result.get('mainDocument'), dict):
        return None, None
    receipt = result['mainDocument']
    status = receipt.get('status')
    if type(status) is not int or not 200 <= status <= 599:
        return None, None
    value = receipt.get('retryAfter')
    if isinstance(value, str):
        if re.fullmatch(r'\d+', value, flags=re.ASCII):
            digits = value.lstrip('0') or '0'
            # The extension accepts only JavaScript-safe integer seconds.
            limit = str(2 ** 53 - 1)
            if len(digits) < len(limit) or (len(digits) == len(limit) and digits <= limit):
                return status, digits
        if re.fullmatch(
                r'(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun), \d{2} '
                r'(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec) '
                r'\d{4} \d{2}:\d{2}:\d{2} GMT', value, flags=re.ASCII):
            try:
                parsedate_to_datetime(value)
                return status, value
            except (TypeError, ValueError, OverflowError):
                pass
    return status, None


_last_fallbacks = {}
_last_fallback_lock = threading.Lock()


def _record_fallback(
    url,
    *,
    ok,
    client_id,
    owner_user_id,
    detail='',
):
    try:
        host = (urlsplit(url).hostname or '').lower()
    except ValueError as exc:
        logger.debug('[Browser] fallback URL parse failed: %s', exc)
        host = ''
    with _last_fallback_lock:
        _last_fallbacks[str(owner_user_id or '')] = {
            'at': time.time(), 'host': host, 'ok': bool(ok),
            'client_id': str(client_id or ''),
            'detail': text_for_log(detail, max_chars=160),
        }
        if len(_last_fallbacks) > 64:
            oldest = min(_last_fallbacks,
                         key=lambda key: _last_fallbacks[key].get('at', 0))
            _last_fallbacks.pop(oldest, None)


def last_browser_fallback(*, user_id: str | None = None) -> dict | None:
    with _last_fallback_lock:
        if user_id is not None:
            row = _last_fallbacks.get(str(user_id or ''))
        else:
            row = max(_last_fallbacks.values(),
                      key=lambda item: item.get('at', 0), default=None)
        return dict(row) if row else None


def _abort_opportunistic_transfer(
    store,
    transfer,
    *,
    owner_user_id: str,
    client_id: str,
) -> None:
    if not store or not transfer:
        return
    store.abort(
        transfer['transferId'],
        owner_user_id=owner_user_id,
        client_id=client_id,
        internal=True,
    )


def _send_fetch_attempt(
    url,
    *,
    max_chars,
    max_bytes,
    timeout,
    navigation_timeout_ms,
    client_id,
    owner_user_id,
    profile,
    enable_file_transfer,
):
    """Send one fetch_url command with an optional exact file handoff."""
    transfer_store = None
    transfer = None
    try:
        from lib.browser.protocol import (
            BrowserCapability,
            require_capabilities,
        )
        require_capabilities(client_id, [BrowserCapability.FILE_EXPORT])
    except Exception as exc:
        # Without this capability the installed worker predates the
        # response-classification guard. Sending fetch_url could navigate an
        # extensionless attachment into the device Downloads folder.
        logger.debug(
            '[BrowserFetch] safe-file capability unavailable: %s',
            text_for_log(exc),
        )
        return None, (
            'Browser extension upgrade required for safe file-aware fetch: '
            f'{str(exc)[:200]}'
        ), None

    if enable_file_transfer:
        try:
            from lib.browser.file_transfer import file_transfer_store
            transfer_store = file_transfer_store
            transfer = transfer_store.create(
                owner_user_id=owner_user_id,
                client_id=client_id,
                profile=profile,
                source_url=url,
                max_bytes=max_bytes,
            )
        except Exception as exc:
            # The negotiated worker still has the fail-closed header guard, so
            # temporary capacity failure may safely retain text rendering.
            logger.debug('[BrowserFetch] opportunistic staging unavailable: %s',
                         exc)
            transfer_store = None
            transfer = None

    command_params = {
        'url': url,
        'maxChars': max_chars,
        # Leave room for extension polling, bounded SPA settle and the result
        # poll inside the outer command deadline.
        'timeoutMs': navigation_timeout_ms,
    }
    if transfer:
        command_params['fileTransfer'] = {
            'transferId': transfer['transferId'],
            'transferToken': transfer['transferToken'],
            'maxBytes': transfer['maxBytes'],
            'chunkBytes': transfer['chunkBytes'],
            # fetch_url itself has a 35-second execution ceiling. Preserve a
            # five-second result-settlement margin instead of reusing the
            # shorter page-navigation timeout for the byte stream.
            'timeoutMs': max(
                10_000, min(30_000, (max(1, int(timeout)) - 5) * 1_000)),
        }
    try:
        result, error = send_browser_command(
            'fetch_url', command_params,
            timeout=timeout,
            client_id=client_id,
            owner_user_id=owner_user_id,
        )
    except Exception:
        _abort_opportunistic_transfer(
            transfer_store, transfer,
            owner_user_id=owner_user_id, client_id=client_id)
        raise

    completed = bool(
        transfer
        and isinstance(result, dict)
        and result.get('location') == 'server_staging'
        and str(result.get('transferId') or '') == transfer['transferId']
    )
    if error or not completed:
        _abort_opportunistic_transfer(
            transfer_store, transfer,
            owner_user_id=owner_user_id, client_id=client_id)
        return result, error, None
    return result, None, (transfer_store, transfer)


def _handoff_completed_transfer(
    url,
    completed,
    *,
    owner_user_id: str,
    client_id: str,
    on_file_transfer,
) -> None:
    """Publish an exact transfer ID to the current task, never by URL scan."""
    store, transfer = completed
    transfer_id = transfer['transferId']
    if on_file_transfer is None:
        _abort_opportunistic_transfer(
            store, transfer,
            owner_user_id=owner_user_id, client_id=client_id)
        raise RuntimeError(
            'Browser file response requires an exact task handoff callback')
    else:
        try:
            accepted = bool(on_file_transfer(url, transfer_id))
        except Exception as exc:
            logger.warning('[BrowserFetch] file handoff failed for %s: %s',
                           url_for_log(url), text_for_log(exc))
            accepted = False
        if not accepted:
            _abort_opportunistic_transfer(
                store, transfer,
                owner_user_id=owner_user_id, client_id=client_id)
            raise RuntimeError('Browser file response could not be bound to its task')
    _record_fallback(
        url, ok=True, client_id=client_id, owner_user_id=owner_user_id,
        # The browser only relays completion; size/hash authority remains in
        # the server store and is checked when the task claims the transfer.
        detail='file_handoff')


def _browser_command_failure_reason(error):
    if str(error or '').startswith('browser_policy_unenforceable:'):
        return 'browser_policy_unenforceable'
    return 'command_failed'


def fetch_url_via_browser_outcome(
    url,
    max_chars=50000,
    max_bytes=20 * 1024 * 1024,
    timeout=35,
    *,
    client_id,
    owner_user_id,
    on_file_transfer=None,
):
    """Fetch a URL through the user's browser session when Chrome permits.

    This is used as a fallback when server-side fetch gets 401/403 — the user
    may be logged in on that site in their browser.  Chrome remains the cookie
    authority; this transport neither extracts nor replays cookies.

    Returns a request-local outcome with explicit HTTP status or ``None``.
    Extracted content may exist for ``unknown`` or ``http_error``; it must not
    be mistaken for an HTTP success. File handoffs retain their exact callback.
    Transport faults may raise for the host adapter to classify.
    """
    _cid = str(client_id or '').strip()
    owner_user_id = str(owner_user_id or '').strip()
    if not is_extension_connected(
            _cid, owner_user_id=owner_user_id):
        _record_fallback(
            url,
            ok=False,
            client_id=_cid,
            owner_user_id=owner_user_id,
            detail='extension_offline',
        )
        return BrowserFetchOutcome('unavailable', reason='extension_offline')

    try:
        from lib.browser.access import require_access
        from lib.browser.protocol import client_protocol
        info = client_protocol(_cid)
        require_access(owner_user_id, url, access='read',
                       client_id=_cid, profile=info.get('profile', ''))
    except Exception as exc:
        logger.info('[BrowserFetch] access denied url=%s client=%s: %s',
                    url_for_log(url), (_cid or 'any')[:12], text_for_log(exc))
        _record_fallback(
            url, ok=False, client_id=_cid,
            owner_user_id=owner_user_id, detail='access_denied')
        return BrowserFetchOutcome('denied', reason='access_denied')

    navigation_timeout_ms = max(
        1_000, min(20_000, (max(1, int(timeout)) - 10) * 1_000))
    result, error, completed_transfer = _send_fetch_attempt(
        url,
        max_chars=max_chars,
        max_bytes=max_bytes,
        timeout=timeout,
        navigation_timeout_ms=navigation_timeout_ms,
        client_id=_cid,
        owner_user_id=owner_user_id,
        profile=info.get('profile', ''),
        enable_file_transfer=on_file_transfer is not None,
    )

    if error:
        logger.warning('[BrowserFetch] FAILED url=%s client=%s error=%s',
                       url_for_log(url), (_cid or 'any')[:12],
                       text_for_log(error, max_chars=200))
        _record_fallback(
            url, ok=False, client_id=_cid,
            owner_user_id=owner_user_id, detail=str(error))
        return BrowserFetchOutcome('unavailable', reason=_browser_command_failure_reason(error))

    if completed_transfer:
        _handoff_completed_transfer(
            url, completed_transfer,
            owner_user_id=owner_user_id,
            client_id=_cid,
            on_file_transfer=on_file_transfer,
        )
        return BrowserFetchOutcome('file_handoff')

    if isinstance(result, dict):
        # ── Login-wall gate: a fetch that landed on an SSO/login page is NOT
        # content. Detect it by final URL (netloc-based), engage the cookie-
        # capture chain (probe → login tab → store; auto-approved), and only
        # when a session was captured synchronously retry once inline.
        # Failing that, return None so the caller never mistakes wall text
        # for page content.
        final_url = result.get('url', '') or ''
        if final_url:
            try:
                from lib.browser.access import require_access
                from lib.browser.protocol import client_protocol
                info = client_protocol(_cid)
                require_access(owner_user_id, final_url, access='read',
                               client_id=_cid, profile=info.get('profile', ''))
            except Exception as exc:
                logger.info('[BrowserFetch] final redirect denied url=%s: %s',
                            url_for_log(final_url), text_for_log(exc))
                _record_fallback(
                    final_url, ok=False, client_id=_cid,
                    owner_user_id=owner_user_id,
                    detail='redirect_access_denied')
                return BrowserFetchOutcome('denied', reason='redirect_access_denied')
            import lib.browser.cookie_capture as cookie_capture
            if cookie_capture.looks_like_login_wall(url, final_url, result.get('title', '') or ''):
                captured = cookie_capture.handle_login_wall(
                    url,
                    final_url=final_url,
                    client_id=_cid,
                    user_id=owner_user_id,
                )
                if not captured:
                    logger.info('[BrowserFetch] login wall for %s (final=%s) — capture '
                                'flow engaged, failing this round',
                                url_for_log(url), url_for_log(final_url))
                    return BrowserFetchOutcome('unavailable', reason='login_wall')
                logger.info('[BrowserFetch] session captured for %s — retrying fetch inline',
                            url_for_log(url))
                result, error, completed_transfer = _send_fetch_attempt(
                    url,
                    max_chars=max_chars,
                    max_bytes=max_bytes,
                    timeout=timeout,
                    navigation_timeout_ms=navigation_timeout_ms,
                    client_id=_cid,
                    owner_user_id=owner_user_id,
                    profile=info.get('profile', ''),
                    enable_file_transfer=on_file_transfer is not None,
                )
                if error or not isinstance(result, dict):
                    logger.warning('[BrowserFetch] post-capture retry FAILED url=%s error=%s',
                                   url_for_log(url),
                                   text_for_log(error, max_chars=200))
                    return BrowserFetchOutcome('unavailable', reason=_browser_command_failure_reason(error))
                if completed_transfer:
                    _handoff_completed_transfer(
                        url, completed_transfer,
                        owner_user_id=owner_user_id,
                        client_id=_cid,
                        on_file_transfer=on_file_transfer,
                    )
                    return BrowserFetchOutcome('file_handoff')
                retry_final = result.get('url', '') or url
                try:
                    require_access(
                        owner_user_id, retry_final, access='read',
                        client_id=_cid, profile=info.get('profile', ''))
                except Exception as exc:
                    logger.info('[BrowserFetch] post-capture redirect denied '
                                'url=%s: %s', url_for_log(retry_final),
                                text_for_log(exc))
                    return BrowserFetchOutcome('denied', reason='redirect_access_denied')
                final_url = retry_final

        # File handoff and login remediation remain transport-owned above.
        # Every textual browser path now shares the same evidence acceptance.
        from lib.browser.content import collect_content, render_content
        payload = dict(result)
        payload.setdefault('url', url)
        content = collect_content(payload, owner_user_id=owner_user_id,
                                  max_chars=max_chars)
        status, retry_after = browser_fetch_document_http(result)
        kind = ('unknown' if status is None else
                'ok' if 200 <= status < 300 else 'http_error')
        body = None
        if content['status'] in ('ok', 'partial') and (content['content'] or content['records']):
            body = render_content(content, max_chars=max_chars)
            evidence_json = getattr(content, 'evidence_json', '')
            if evidence_json:
                from lib.tools.result_value import (CapturedToolResult,
                                                    ResultPart,
                                                    TrustedResultText)
                body = TrustedResultText(body, projection_normalized=True,
                                         source_omitted=getattr(content, 'source_omitted', False),
                                         canonical=CapturedToolResult(
                    (ResultPart('text', evidence_json),),
                    source_coverage=(
                        'partial' if (content.get('coverage') or {}).get('truncated')
                        else 'complete'),
                    retention_coverage='complete'))
        elif kind == 'ok':
            kind = 'empty'
        _record_fallback(url, ok=kind == 'ok', client_id=_cid,
                         owner_user_id=owner_user_id, detail=kind)
        return BrowserFetchOutcome(kind, status, retry_after, body, final_url)

    _record_fallback(
        url, ok=False, client_id=_cid,
        owner_user_id=owner_user_id, detail='empty')
    return BrowserFetchOutcome('unavailable', reason='empty_result')


def fetch_url_via_browser(
    url, max_chars=50000, max_bytes=20 * 1024 * 1024, timeout=35, *,
    client_id, owner_user_id, on_file_transfer=None,
):
    """Legacy text-only adapter: only a proven 2xx may become success text."""
    outcome = fetch_url_via_browser_outcome(
        url, max_chars=max_chars, max_bytes=max_bytes, timeout=timeout,
        client_id=client_id, owner_user_id=owner_user_id,
        on_file_transfer=on_file_transfer)
    return outcome.content if outcome.kind == 'ok' else None
