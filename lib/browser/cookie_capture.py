"""lib/browser/cookie_capture.py — Login-wall-triggered cookie capture (Rust-backed)."""

from __future__ import annotations

from collections import OrderedDict
import threading
import time

from lib.browser import _rust_bridge
from lib.browser.log_safety import text_for_log, url_for_log
from lib.log import audit_log, get_logger

logger = get_logger(__name__)
__all__ = ['looks_like_login_wall', 'handle_login_wall']

_CAPTURE_POLL_S = 3.0
_CAPTURE_TIMEOUT_S = 600
_ATTEMPT_COOLDOWN_S = 900

_capture_lock = threading.RLock()
_capture_threads: dict[tuple[str, str, str], threading.Thread | None] = {}
_last_attempt: OrderedDict[tuple[str, str, str], float] = OrderedDict()


def _cooldown_active_locked(capture_key: tuple[str, str, str], *, now: float) -> bool:
    last_attempt = _last_attempt.get(capture_key)
    if last_attempt is None:
        return False
    if not _rust_bridge.call('cookie_is_cooldown_active', {
        'last_attempt': float(last_attempt), 'now': float(now), 'cooldown_s': float(_ATTEMPT_COOLDOWN_S),
    }):
        _last_attempt.pop(capture_key, None)
        return False
    _last_attempt.move_to_end(capture_key)
    return True


def _record_attempt_locked(capture_key: tuple[str, str, str], *, now: float) -> None:
    _last_attempt.pop(capture_key, None)
    _last_attempt[capture_key] = now
    for key, ts in list(_last_attempt.items()):
        if not _rust_bridge.call('cookie_is_cooldown_active', {
            'last_attempt': float(ts), 'now': float(now), 'cooldown_s': float(_ATTEMPT_COOLDOWN_S),
        }):
            _last_attempt.pop(key, None)


def looks_like_login_wall(target_url: str, final_url: str, title: str = '') -> bool:
    return bool(_rust_bridge.call('cookie_looks_like_login_wall', {
        'target_url': str(target_url or ''), 'final_url': str(final_url or ''), 'title': str(title or ''),
    }))


def _fetch_cookies(dom: str, *, client_id: str, owner_user_id: int | str) -> list:
    try:
        from lib.browser.queue import send_browser_command
        result, error = send_browser_command(
            'get_cookies', {'domain': dom}, timeout=10, client_id=client_id, owner_user_id=str(owner_user_id))
        if error or not isinstance(result, list):
            return []
        return list(_rust_bridge.call('cookie_filter_rows', {'result': result}, sanitize=True))
    except Exception as e:
        logger.warning('[CookieCapture] get_cookies failed domain=%s: %s', dom, e)
        return []


def _store_cookies(dom: str, cookies: list, source: str, *, user_id: int | str) -> None:
    from lib.auth_sources import upsert_source
    upsert_source(dom, enabled=True, cookies=cookies)
    audit_log('cookie_capture', domain=dom, source=source, cookie_count=len(cookies))
    logger.info('[CookieCapture] captured %d cookies for %s (source=%s, names=%s)',
                len(cookies), dom, source, sorted({str(c.get('name')) for c in cookies}))
    try:
        from lib.agent_core.push import push_event
        push_event('cookie_capture', 'consent', {'type': 'captured', 'domain': dom, 'cookieCount': len(cookies)}, user_id=user_id)
    except Exception as e:
        logger.debug('[CookieCapture] captured-push failed: %s', e)


def _probe_no_longer_walled(url: str, *, client_id: str, owner_user_id: int | str) -> bool:
    try:
        from lib.browser.protocol import BrowserCapability, require_capabilities
        from lib.browser.queue import send_browser_command
        require_capabilities(client_id, [BrowserCapability.FILE_EXPORT])
        result, error = send_browser_command(
            'fetch_url', {'url': url, 'maxChars': 20000, 'timeoutMs': 20000},
            timeout=25, client_id=client_id, owner_user_id=str(owner_user_id))
        if error or not isinstance(result, dict):
            return False
        return bool(_rust_bridge.call('cookie_evaluate_probe_result', {'url': str(url or ''), 'result': result}, sanitize=True))
    except Exception as e:
        logger.warning('[CookieCapture] probe failed for %s: %s', url_for_log(url), text_for_log(e))
        return False


def _background_capture(dom: str, url: str, *, client_id: str, user_id: int | str, capture_key: tuple[str, str, str]) -> None:
    try:
        from lib.browser.queue import send_browser_command
        result, error = send_browser_command(
            'create_tab', {'url': url, 'active': True}, timeout=15, client_id=client_id, owner_user_id=str(user_id))
        if error or not isinstance(result, dict):
            logger.warning('[CookieCapture] create_tab failed for %s: %s', url_for_log(url), text_for_log(error, max_chars=160))
            return
        tab_id = result.get('id')
        audit_log('cookie_capture_login_tab', domain=dom, url=url_for_log(url))
        deadline, tab_errors = time.time() + _CAPTURE_TIMEOUT_S, 0
        while time.time() < deadline:
            time.sleep(_CAPTURE_POLL_S)
            loc, loc_err = send_browser_command(
                'execute_js', {'tabId': int(tab_id), 'code': 'location.href'},
                timeout=10, client_id=client_id, owner_user_id=str(user_id))
            if loc_err:
                tab_errors += 1
                if tab_errors >= 3:
                    return
                continue
            tab_errors = 0
            tab_url = loc if isinstance(loc, str) else ''
            if tab_url and not looks_like_login_wall(url, tab_url, ''):
                cookies = _fetch_cookies(dom, client_id=client_id, owner_user_id=user_id)
                if cookies:
                    _store_cookies(dom, cookies, source='extension', user_id=user_id)
                    return
    except Exception as e:
        logger.error('[CookieCapture] background capture failed domain=%s: %s', dom, text_for_log(e))
    finally:
        with _capture_lock:
            _capture_threads.pop(capture_key, None)


def handle_login_wall(url: str, final_url: str = '', *, client_id: str, user_id: int | str) -> bool:
    from lib.auth_sources import match_source, normalize_domain
    from lib.browser.queue import is_extension_connected

    dom = normalize_domain(url)
    if not dom:
        return False
    if not client_id or user_id in (None, ''):
        raise ValueError('login-wall capture requires client_id and user_id')
    if not is_extension_connected(client_id, owner_user_id=str(user_id)):
        return False
    capture_key = (str(user_id), str(client_id), dom)
    existing = match_source(url)
    if existing and _rust_bridge.call('cookie_is_auth_source_fresh', {
        'updated_at': float(existing.get('updated_at', 0.0)), 'now': time.time(),
    }):
        return False
    with _capture_lock:
        if capture_key in _capture_threads or _cooldown_active_locked(capture_key, now=time.time()):
            return False
        _capture_threads[capture_key] = None

    keep_background_slot, attempt_at, thread, missing_slot = False, None, None, object()
    try:
        if _probe_no_longer_walled(url, client_id=client_id, owner_user_id=user_id):
            cookies = _fetch_cookies(dom, client_id=client_id, owner_user_id=user_id)
            if cookies:
                _store_cookies(dom, cookies, source='extension', user_id=user_id)
                return True
        thread = threading.Thread(
            target=_background_capture, args=(dom, url),
            kwargs={'client_id': client_id, 'user_id': user_id, 'capture_key': capture_key},
            name=f'cookie-capture-{dom}', daemon=True)
        with _capture_lock:
            if _capture_threads.get(capture_key, missing_slot) is not None:
                return False
            attempt_at = time.time()
            _record_attempt_locked(capture_key, now=attempt_at)
            _capture_threads[capture_key] = thread
        thread.start()
        keep_background_slot = True
        return False
    finally:
        if not keep_background_slot:
            with _capture_lock:
                current = _capture_threads.get(capture_key, missing_slot)
                if current is None or current is thread:
                    _capture_threads.pop(capture_key, None)
                if attempt_at is not None and _last_attempt.get(capture_key) == attempt_at:
                    _last_attempt.pop(capture_key, None)
