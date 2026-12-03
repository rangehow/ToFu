"""lib/browser/fetch.py — Fetch a URL using the browser extension (Rust-backed)."""

from dataclasses import dataclass
import time

from lib.browser import _rust_bridge
from lib.browser.log_safety import text_for_log, url_for_log
from lib.browser.queue import is_extension_connected, send_browser_command
from lib.log import get_logger

logger = get_logger(__name__)
__all__ = ['BrowserFetchOutcome', 'browser_fetch_document_http', 'fetch_url_via_browser',
           'fetch_url_via_browser_outcome', 'last_browser_fallback']


@dataclass(frozen=True)
class BrowserFetchOutcome:
    kind: str
    http_status: int | None = None
    retry_after: str | None = None
    content: str | None = None
    url: str = ''
    reason: str = ''


def browser_fetch_document_http(result):
    status, retry_after = _rust_bridge.call('fetch_document_http', {'result': result}, sanitize=True, nonjson_as_null=True)
    return status, retry_after


def _record_fallback(url, *, ok, client_id, owner_user_id, detail=''):
    _rust_bridge.call('fetch_record_fallback', {
        'url': str(url or ''), 'ok': bool(ok), 'client_id': str(client_id or ''),
        'owner_user_id': str(owner_user_id or ''), 'detail': str(detail or ''), 'now': time.time(),
    })


def last_browser_fallback(*, user_id: str | None = None) -> dict | None:
    res = _rust_bridge.call('fetch_last_fallback', {'user_id': None if user_id is None else str(user_id or '')})
    return dict(res) if isinstance(res, dict) else None


def _abort_opportunistic_transfer(store, transfer, *, owner_user_id: str, client_id: str) -> None:
    if store and transfer:
        store.abort(transfer['transferId'], owner_user_id=owner_user_id, client_id=client_id, internal=True)


def _send_fetch_attempt(url, *, max_chars, max_bytes, timeout, navigation_timeout_ms,
                        client_id, owner_user_id, profile, enable_file_transfer):
    transfer_store, transfer = None, None
    try:
        from lib.browser.protocol import BrowserCapability, require_capabilities
        require_capabilities(client_id, [BrowserCapability.FILE_EXPORT])
    except Exception as exc:
        logger.debug('[BrowserFetch] safe-file capability unavailable: %s', text_for_log(exc))
        return None, f'Browser extension upgrade required for safe file-aware fetch: {str(exc)[:200]}', None
    if enable_file_transfer:
        try:
            from lib.browser.file_transfer import file_transfer_store
            transfer_store = file_transfer_store
            transfer = transfer_store.create(owner_user_id=owner_user_id, client_id=client_id, profile=profile, source_url=url, max_bytes=max_bytes)
        except Exception as exc:
            logger.debug('[BrowserFetch] opportunistic staging unavailable: %s', exc)
            transfer_store, transfer = None, None
    params = _rust_bridge.call('fetch_build_command_params', {
        'url': str(url or ''), 'max_chars': int(max_chars), 'timeout': int(timeout),
        'navigation_timeout_ms': int(navigation_timeout_ms), 'transfer': transfer,
    }, sanitize=True)
    try:
        result, error = send_browser_command('fetch_url', params, timeout=timeout, client_id=client_id, owner_user_id=owner_user_id)
    except Exception:
        _abort_opportunistic_transfer(transfer_store, transfer, owner_user_id=owner_user_id, client_id=client_id)
        raise
    if error or not bool(_rust_bridge.call('fetch_is_completed_transfer', {'transfer': transfer, 'result': result}, sanitize=True)):
        _abort_opportunistic_transfer(transfer_store, transfer, owner_user_id=owner_user_id, client_id=client_id)
        return result, error, None
    return result, None, (transfer_store, transfer)


def _handoff_completed_transfer(url, completed, *, owner_user_id: str, client_id: str, on_file_transfer) -> None:
    store, transfer = completed
    if on_file_transfer is None:
        _abort_opportunistic_transfer(store, transfer, owner_user_id=owner_user_id, client_id=client_id)
        raise RuntimeError('Browser file response requires an exact task handoff callback')
    try:
        accepted = bool(on_file_transfer(url, transfer['transferId']))
    except Exception as exc:
        logger.warning('[BrowserFetch] file handoff failed for %s: %s', url_for_log(url), text_for_log(exc))
        accepted = False
    if not accepted:
        _abort_opportunistic_transfer(store, transfer, owner_user_id=owner_user_id, client_id=client_id)
        raise RuntimeError('Browser file response could not be bound to its task')
    _record_fallback(url, ok=True, client_id=client_id, owner_user_id=owner_user_id, detail='file_handoff')


_browser_command_failure_reason = lambda error: str(_rust_bridge.call('fetch_failure_reason', {'error': None if error is None else str(error)}))


def _check_read_access(owner_user_id: str, client_id: str, target_url: str, *, refresh_info=None):
    from lib.browser.access import require_access
    from lib.browser.protocol import client_protocol
    info = client_protocol(client_id) if refresh_info is None else refresh_info
    require_access(owner_user_id, target_url, access='read', client_id=client_id, profile=info.get('profile', ''))
    return info


def fetch_url_via_browser_outcome(url, max_chars=50000, max_bytes=20 * 1024 * 1024, timeout=35, *,
                                  client_id, owner_user_id, on_file_transfer=None):
    _cid, owner_user_id = str(client_id or '').strip(), str(owner_user_id or '').strip()
    def _fail(kind, reason, detail=None, target=url):
        _record_fallback(target, ok=False, client_id=_cid, owner_user_id=owner_user_id, detail=reason if detail is None else detail)
        return BrowserFetchOutcome(kind, reason=reason)
    if not is_extension_connected(_cid, owner_user_id=owner_user_id):
        return _fail('unavailable', 'extension_offline')
    try:
        info = _check_read_access(owner_user_id, _cid, url)
    except Exception as exc:
        logger.info('[BrowserFetch] access denied url=%s client=%s: %s', url_for_log(url), (_cid or 'any')[:12], text_for_log(exc))
        return _fail('denied', 'access_denied')
    nav_ms = max(1_000, min(20_000, (max(1, int(timeout)) - 10) * 1_000))
    attempt_kw = dict(max_chars=max_chars, max_bytes=max_bytes, timeout=timeout, navigation_timeout_ms=nav_ms,
                      client_id=_cid, owner_user_id=owner_user_id, enable_file_transfer=on_file_transfer is not None)
    result, error, completed_transfer = _send_fetch_attempt(url, profile=info.get('profile', ''), **attempt_kw)
    if error:
        logger.warning('[BrowserFetch] FAILED url=%s client=%s error=%s', url_for_log(url), (_cid or 'any')[:12], text_for_log(error, max_chars=200))
        return _fail('unavailable', _browser_command_failure_reason(error), detail=str(error))
    if completed_transfer:
        _handoff_completed_transfer(url, completed_transfer, owner_user_id=owner_user_id, client_id=_cid, on_file_transfer=on_file_transfer)
        return BrowserFetchOutcome('file_handoff')
    if not isinstance(result, dict):
        return _fail('unavailable', 'empty_result', detail='empty')
    final_url = result.get('url', '') or ''
    if final_url:
        try:
            info = _check_read_access(owner_user_id, _cid, final_url)
        except Exception as exc:
            logger.info('[BrowserFetch] final redirect denied url=%s: %s', url_for_log(final_url), text_for_log(exc))
            return _fail('denied', 'redirect_access_denied', target=final_url)
        import lib.browser.cookie_capture as cookie_capture
        if cookie_capture.looks_like_login_wall(url, final_url, result.get('title', '') or ''):
            if not cookie_capture.handle_login_wall(url, final_url=final_url, client_id=_cid, user_id=owner_user_id):
                return BrowserFetchOutcome('unavailable', reason='login_wall')
            result, error, completed_transfer = _send_fetch_attempt(url, profile=info.get('profile', ''), **attempt_kw)
            if error or not isinstance(result, dict):
                return BrowserFetchOutcome('unavailable', reason=_browser_command_failure_reason(error))
            if completed_transfer:
                _handoff_completed_transfer(url, completed_transfer, owner_user_id=owner_user_id, client_id=_cid, on_file_transfer=on_file_transfer)
                return BrowserFetchOutcome('file_handoff')
            retry_final = result.get('url', '') or url
            try:
                _check_read_access(owner_user_id, _cid, retry_final, refresh_info=info)
            except Exception:
                return BrowserFetchOutcome('denied', reason='redirect_access_denied')
            final_url = retry_final
    from lib.browser.content import collect_content, render_content, wrap_evidence_text
    content = collect_content({**result, 'url': result.get('url') or url}, owner_user_id=owner_user_id, max_chars=max_chars)
    classified = _rust_bridge.call('fetch_classify_content_outcome', {'result': result, 'content': dict(content)}, sanitize=True, nonjson_as_null=True)
    kind = str(classified['kind'])
    body = wrap_evidence_text(render_content(content, max_chars=max_chars), content) if classified.get('render_body') else None
    _record_fallback(url, ok=kind == 'ok', client_id=_cid, owner_user_id=owner_user_id, detail=kind)
    return BrowserFetchOutcome(kind, classified.get('status'), classified.get('retry_after'), body, final_url)


def fetch_url_via_browser(url, max_chars=50000, max_bytes=20 * 1024 * 1024, timeout=35, *,
                          client_id, owner_user_id, on_file_transfer=None):
    outcome = fetch_url_via_browser_outcome(
        url, max_chars=max_chars, max_bytes=max_bytes, timeout=timeout,
        client_id=client_id, owner_user_id=owner_user_id, on_file_transfer=on_file_transfer)
    return outcome.content if outcome.kind == 'ok' else None
