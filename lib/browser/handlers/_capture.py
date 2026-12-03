"""Current browser capture, scripting, cookies, and history handlers (Rust-backed)."""

import base64
import json

from lib.browser import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)


def _handle_execute_js(fn_args, runtime):
    code = fn_args.get('code', '')
    if not code:
        return 'Error: code is required.'
    from lib.browser._resolve import resolve_work_tab
    resolution_list = None

    def resolution_send(command, params=None, timeout=30):
        nonlocal resolution_list
        res, err = runtime.send(command, params, timeout=timeout)
        if command == 'list_tabs':
            resolution_list = (res, err)
        return res, err

    tab_id = resolve_work_tab(fn_args, route_key=runtime.route_key, send=resolution_send)
    if tab_id is None:
        return ('Error: no tab to run JS in. Pass tab_id, or call browser_navigate first '
                '(it opens an automation tab), or pass the id of a tab the user already has open.')
    if runtime.display_metadata is not None:
        try:
            result, error = resolution_list if resolution_list is not None else runtime.send('list_tabs', {}, timeout=5)
            if not error and isinstance(result, list):
                from lib.browser.tab_titles import ingest_tab_list, tab_title
                ingest_tab_list(runtime.owner_user_id, runtime.client_id, result)
                title = tab_title(runtime.owner_user_id, tab_id, client_ids=[runtime.client_id])
                if title:
                    from lib.browser.presentation import BrowserPresentation
                    projected = BrowserPresentation(runtime.owner_user_id).text(title)
                    runtime.display_metadata['tabTitle'] = str(_rust_bridge.call('handlers_clip_utf16_title', {'title': projected, 'max_bytes': 480}))
        except Exception as exc:
            logger.debug('JS tab title unavailable: %s', type(exc).__name__)
    result, error = runtime.send('execute_js', {'tabId': int(tab_id), 'code': code}, timeout=30)
    if error:
        return f'Error executing JS in tab {tab_id}: {error}'
    return str(_rust_bridge.call('handlers_format_execute_js', {'result': result}, sanitize=True))


def _handle_screenshot(fn_args, runtime):
    from lib.browser._resolve import resolve_work_tab
    tab_id = resolve_work_tab(fn_args, route_key=runtime.route_key, send=runtime.send)
    if tab_id is None:
        return 'Error: no tab to screenshot. Pass tab_id (see browser_list_tabs), or call browser_navigate first.'
    req = _rust_bridge.call('handlers_prepare_screenshot', {'fn_args': fn_args, 'tab_id': int(tab_id)}, sanitize=True)
    result, error = runtime.send('screenshot_tab', req['params'], timeout=int(req['timeout']))
    if error:
        return f'Error taking screenshot: {error}'
    if isinstance(result, dict) and result.get('dataUrl'):
        data_url, fmt = result['dataUrl'], result.get('format', 'png')
        if result.get('fallbackReason'):
            logger.warning('[Screenshot] full-page CDP capture failed, used viewport fallback: %s', result['fallbackReason'])
        original_size, compressed_url, compression_applied = len(data_url), data_url, False
        if original_size > 500 * 1024:
            from lib.browser.preview import _compress_shot
            raw = base64.b64decode(data_url.split(',', 1)[1] if ',' in data_url else data_url)
            compressed_bytes, compression_applied = _compress_shot(raw, bool(result.get('fullPage')), force=True)
            if compression_applied:
                compressed_url = 'data:image/jpeg;base64,' + base64.b64encode(compressed_bytes).decode('ascii')
                fmt = 'jpeg'
        return _rust_bridge.call('handlers_build_screenshot_envelope', {
            'result': {k: v for k, v in result.items() if k != 'dataUrl'},
            'compressed_url': compressed_url, 'fmt': fmt,
            'original_size': original_size, 'compression_applied': compression_applied,
        }, sanitize=True)
    return json.dumps(result, ensure_ascii=False, indent=2)


def _filter_allowed_rows(rows, owner_user_id, url_fn, label):
    try:
        from lib.browser.access import is_read_allowed
        return [row for row in rows if is_read_allowed(owner_user_id, url_fn(row))]
    except Exception as exc:
        logger.debug('%s access filtering failed closed: %s', label, exc)
        return []


def _handle_get_cookies(fn_args, runtime):
    result, error = runtime.send('get_cookies', {k: fn_args[k] for k in ('url', 'domain', 'name') if fn_args.get(k)}, timeout=10)
    if error:
        return f'Error getting cookies: {error}'
    if isinstance(result, list):
        allowed = _filter_allowed_rows(result, runtime.owner_user_id, lambda r: r.get('domain') or fn_args.get('url') or '', 'cookie')
        return str(_rust_bridge.call('handlers_format_cookies_list', {'cookies': allowed}, sanitize=True))
    return json.dumps(result, ensure_ascii=False, indent=2)


def _handle_get_history(fn_args, runtime):
    result, error = runtime.send('get_history', {'query': fn_args.get('query', ''), 'maxResults': fn_args.get('maxResults', 100)}, timeout=10)
    if error:
        return f'Error getting history: {error}'
    if isinstance(result, list):
        allowed = _filter_allowed_rows(result, runtime.owner_user_id, lambda r: r.get('url') or '', 'history')
        return str(_rust_bridge.call('handlers_format_history_list', {'rows': allowed}, sanitize=True))
    return json.dumps(result, ensure_ascii=False, indent=2)
