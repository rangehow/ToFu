"""Current compound browser interactions: menu selection and form fill (Rust-backed)."""

import base64
import mimetypes
import os
import time
import uuid
from typing import Any

from lib.browser import _rust_bridge
from lib.browser._resolve import resolve_element
from lib.log import get_logger
from lib.runtime.runtime_paths import get_runtime_base

logger = get_logger(__name__)

__all__ = [
    'fill_form_single_pass', 'menu_click',
    'ADVANCED_BROWSER_TOOLS', 'ADVANCED_BROWSER_TOOL_NAMES',
    'ADVANCED_BROWSER_TOOL_FILL_FORM',
    'ADVANCED_BROWSER_TOOL_MENU_CLICK',
]

_SNAPSHOT_DIR = os.path.join(get_runtime_base(), 'browser_snapshots')
_SNAPSHOT_KEEP = 10
_SNAPSHOT_MAX_BYTES = 1_000_000
_SNAPSHOT_PAGE_CHARS = 240_000
_MAX_UPLOAD_BYTES = 20 * 1024 * 1024


def _match_menu_item(elements: list, needle: str):
    res = _rust_bridge.call(
        'advanced_match_menu_item',
        {'elements': elements, 'needle': str(needle or '')},
        sanitize=True,
    )
    return res.get('element'), list(res.get('available_items') or ())


def _right_click_menu_select(
    tab_id: int,
    target_selector: str,
    menu_item_text: str,
    submenu_item_text: str | None = None,
    menu_wait: float = 0.5,
    timeout: float = 5.0,
    *,
    send,
) -> dict[str, Any]:
    """Right-click an element and select from the custom context menu."""
    start_time = time.time()
    steps = 0
    try:
        _res, error = send('get_interactive_elements', {
            'tabId': tab_id, 'viewport': False, 'maxElements': 200
        }, timeout=min(timeout, 3))
        if error:
            return {'success': False, 'steps_completed': 0, 'error': f"Failed to get elements: {error}"}
        steps = 1

        result, error = send('click_element', {
            'tabId': tab_id, 'selector': target_selector, 'rightClick': True, 'scrollTo': True
        }, timeout=min(timeout - (time.time() - start_time), 3))
        if error or not (isinstance(result, dict) and result.get('clicked')):
            return {'success': False, 'steps_completed': 1, 'error': f"Right-click failed: {error or 'Unknown error'}"}
        steps = 2

        time.sleep(menu_wait)
        steps = 3

        result, error = send('get_interactive_elements', {
            'tabId': tab_id, 'viewport': True, 'maxElements': 100
        }, timeout=min(timeout - (time.time() - start_time), 3))
        if error:
            return {'success': False, 'steps_completed': 3, 'error': f"Failed to get menu elements: {error}"}
        elements = (result or {}).get('elements', []) if isinstance(result, dict) else []
        steps = 4

        menu_item, available = _match_menu_item(elements, menu_item_text)
        if not menu_item:
            return {
                'success': False, 'steps_completed': 5,
                'error': f"Menu item '{menu_item_text}' not found",
                'available_items': available,
            }

        result, error = send('click_element', {
            'tabId': tab_id, 'selector': menu_item['selector'],
            'rightClick': False, 'scrollTo': False
        }, timeout=min(timeout - (time.time() - start_time), 3))
        if error or not (isinstance(result, dict) and result.get('clicked')):
            return {'success': False, 'steps_completed': 6, 'error': f"Click menu item failed: {error or 'Unknown error'}"}
        steps = 7

        if submenu_item_text:
            time.sleep(0.3)
            result, error = send('get_interactive_elements', {
                'tabId': tab_id, 'viewport': True, 'maxElements': 100
            }, timeout=min(timeout - (time.time() - start_time), 3))
            if error:
                return {'success': False, 'steps_completed': 7, 'error': f"Failed to get submenu elements: {error}"}
            elements = (result or {}).get('elements', []) if isinstance(result, dict) else []
            steps = 8

            submenu_item, sub_avail = _match_menu_item(elements, submenu_item_text)
            if not submenu_item:
                return {
                    'success': False, 'steps_completed': 8,
                    'error': f"Submenu item '{submenu_item_text}' not found",
                    'available_items': sub_avail,
                }
            result, error = send('click_element', {
                'tabId': tab_id, 'selector': submenu_item['selector'],
                'rightClick': False, 'scrollTo': False
            }, timeout=min(timeout - (time.time() - start_time), 3))
            if error or not (isinstance(result, dict) and result.get('clicked')):
                return {'success': False, 'steps_completed': 9, 'error': f"Click submenu item failed: {error or 'Unknown error'}"}
            steps = 9

        elapsed = time.time() - start_time
        return {
            'success': True, 'steps_completed': steps,
            'elapsed_ms': round(elapsed * 1000, 2),
            'details': {'target': target_selector, 'menu_item': menu_item_text, 'submenu_item': submenu_item_text}
        }
    except Exception as e:
        logger.warning('right_click_menu_select failed for target=%s menu_item=%s after %d steps: %s',
                       target_selector, menu_item_text, steps, e, exc_info=True)
        return {'success': False, 'steps_completed': steps, 'error': f"Exception: {str(e)}",
                'elapsed_ms': round((time.time() - start_time) * 1000, 2)}


def menu_click(
    tab_id: int,
    item_text: str,
    target_selector: str | None = None,
    target_text: str | None = None,
    via: str = 'hover',
    submenu_item_text: str | None = None,
    menu_wait: float = 0.5,
    timeout: float = 5.0,
    *,
    send,
) -> dict[str, Any]:
    """Open a menu and click one visible item in a single call."""
    start_time = time.time()
    if not target_selector:
        if not target_text:
            return {'success': False, 'error': 'target_selector or target_text is required'}
        el, note, candidates = resolve_element(tab_id, target_text, 'clickable', send=send)
        if el is None:
            return {'success': False, 'error': f'menu target "{target_text}": {note}',
                    'available_items': [c.strip() for c in candidates]}
        target_selector = el.get('selector', '')
    if via == 'right_click':
        return _right_click_menu_select(
            tab_id, target_selector, item_text, submenu_item_text,
            menu_wait, timeout, send=send)
    try:
        result, error = send('hover_element', {
            'tabId': tab_id, 'selector': target_selector,
        }, timeout=min(timeout, 3))
        hovered = isinstance(result, dict) and (result.get('hovered') or result.get('success'))
        if error or not hovered:
            return {'success': False, 'error': f'Hover failed: {error or (result or {}).get("error", "unknown")}'}
        time.sleep(menu_wait)
        result, error = send('get_interactive_elements', {
            'tabId': tab_id, 'viewport': True, 'maxElements': 100,
        }, timeout=min(timeout - (time.time() - start_time), 3))
        if error:
            return {'success': False, 'error': f'Failed to enumerate revealed menu: {error}'}
        elements = (result or {}).get('elements', []) if isinstance(result, dict) else []
        menu_item, available = _match_menu_item(elements, item_text)
        if not menu_item:
            return {'success': False, 'error': f"Menu item '{item_text}' not found",
                    'available_items': available}
        result, error = send('click_element', {
            'tabId': tab_id, 'selector': menu_item['selector'], 'scrollTo': False,
        }, timeout=min(timeout - (time.time() - start_time), 3))
        if error or not (isinstance(result, dict) and result.get('clicked')):
            return {'success': False, 'error': f"Click menu item failed: {error or 'unknown'}"}
        if submenu_item_text:
            time.sleep(0.3)
            result, error = send('get_interactive_elements', {
                'tabId': tab_id, 'viewport': True, 'maxElements': 100,
            }, timeout=min(timeout - (time.time() - start_time), 3))
            elements = (result or {}).get('elements', []) if isinstance(result, dict) else []
            submenu, sub_avail = _match_menu_item(elements, submenu_item_text)
            if not submenu:
                return {'success': False, 'error': f"Submenu item '{submenu_item_text}' not found",
                        'available_items': sub_avail}
            result, error = send('click_element', {
                'tabId': tab_id, 'selector': submenu['selector'], 'scrollTo': False,
            }, timeout=min(timeout - (time.time() - start_time), 3))
            if error or not (isinstance(result, dict) and result.get('clicked')):
                return {'success': False, 'error': f"Click submenu item failed: {error or 'unknown'}"}
        return {
            'success': True,
            'elapsed_ms': round((time.time() - start_time) * 1000, 2),
            'details': {'via': 'hover', 'target': target_selector,
                        'menu_item': item_text, 'submenu_item': submenu_item_text},
        }
    except Exception as e:
        logger.warning('menu_click failed for target=%s item=%s: %s',
                       target_selector, item_text, e, exc_info=True)
        return {'success': False, 'error': f'Exception: {e}',
                'elapsed_ms': round((time.time() - start_time) * 1000, 2)}


def _resolve_upload_path(value: str, project_path: str | None):
    raw = str(value or '').strip()
    if not raw:
        return None, 'empty file path'
    expanded = os.path.expanduser(raw)
    if os.path.isabs(expanded):
        path = os.path.realpath(expanded)
    else:
        if not project_path:
            return None, (f"'{raw}' is relative but no workspace is active; "
                          'pass an absolute path')
        from lib.project_mod.path_resolution import _resolve_base
        try:
            base, rel = _resolve_base(project_path, raw)
        except Exception as exc:
            logger.debug('resolve upload base failed: %s', exc)
            return None, f'cannot resolve path {raw!r}: {exc}'
        path = os.path.realpath(os.path.join(base, rel))
    if not os.path.isfile(path):
        return None, f'file not found: {raw}'
    return path, None


def _prepare_upload(field: dict, project_path: str | None):
    path, err = _resolve_upload_path(field.get('value'), project_path)
    if err:
        return {'ok': False, 'error': err}
    try:
        size = os.path.getsize(path)
    except OSError as exc:
        return {'ok': False, 'error': f'cannot stat {path}: {exc}'}
    if size > _MAX_UPLOAD_BYTES:
        return {'ok': False,
                'error': (f"'{os.path.basename(path)}' is "
                          f'{size / 1048576:.1f} MB — over the 20 MB browser '
                          'upload limit; attach it manually or compress it')}
    try:
        with open(path, 'rb') as fh:
            data = fh.read()
    except OSError as exc:
        return {'ok': False, 'error': f'cannot read {path}: {exc}'}
    filename = os.path.basename(path)
    mime, _guess = mimetypes.guess_type(path)
    return {'ok': True,
            'payload': {'data': base64.b64encode(data).decode('ascii'),
                        'filename': filename,
                        'mimeType': mime or 'application/octet-stream'},
            'expectFile': filename}


def _write_form_snapshot(owner_user_id, tab_id, html) -> str | None:
    if not html:
        return None
    try:
        owner = str(_rust_bridge.call(
            'advanced_sanitize_snapshot_owner',
            {'owner': str(owner_user_id or 'unknown')},
        ))
        directory = os.path.join(_SNAPSHOT_DIR, f'owner-{owner}')
        os.makedirs(directory, exist_ok=True)
        stamp = time.strftime('%Y%m%d-%H%M%S')
        path = os.path.join(
            directory, f'fill-tab{int(tab_id)}-{stamp}-{uuid.uuid4().hex[:6]}.html')
        data = html.encode('utf-8', 'replace')[:_SNAPSHOT_MAX_BYTES]
        tmp_path = path + '.part'
        with open(tmp_path, 'wb') as fh:
            fh.write(data)
        os.replace(tmp_path, path)
        files = sorted(
            (os.path.join(directory, f) for f in os.listdir(directory)
             if f.endswith('.html')),
            key=os.path.getmtime)
        for old in files[:max(0, len(files) - _SNAPSHOT_KEEP)]:
            try:
                os.unlink(old)
            except OSError:
                pass
        return path
    except Exception as exc:
        logger.debug('form snapshot write failed: %s', exc)
        return None


def _fill_failure(shape: str, total: int, **extra) -> dict[str, Any]:
    out = {'success': False, 'fields_filled': 0, 'fields_failed': total,
           'field_results': [], 'submitted': False, 'steps_completed': 0,
           'error': shape}
    out.update(extra)
    return out


def fill_form_single_pass(
    tab_id: int, fields: list[dict[str, str]],
    submit_selector: str | None = None,
    field_delay: float = 0.2, timeout: float = 45.0,
    submit_text: str | None = None,
    *,
    send,
    owner_user_id=None,
    project_path=None,
) -> dict[str, Any]:
    """Fill a whole form with ONE page-side pass and verify every field."""
    start_time = time.time()
    try:
        fields = list(fields or [])
        if not fields:
            return _fill_failure('no fields given', 0)
        plan_fields = _rust_bridge.call(
            'advanced_compile_plan_fields', {'fields': fields}, sanitize=True,
        )

        pre_failures: dict[int, str] = {}
        file_fields = [f for f in plan_fields if f['kind'] == 'file']
        uploads: dict[int, dict] = {}
        if file_fields:
            for f in file_fields:
                prepared = _prepare_upload(f, project_path)
                if not prepared['ok']:
                    pre_failures[f['index']] = prepared['error']
                else:
                    uploads[f['index']] = prepared
                    f['expectFile'] = prepared['expectFile']
            tag_targets = [f for f in file_fields
                           if f['index'] in uploads and not f['selector']]
            if tag_targets:
                tag_code = str(_rust_bridge.call(
                    'advanced_build_tag_file_script',
                    {'tag_targets': tag_targets},
                    sanitize=True,
                ))
                tag_page, tag_error = send('execute_js', {
                    'tabId': int(tab_id), 'code': tag_code,
                }, timeout=20)
                tagged: set[int] = set()
                if tag_error:
                    for f in tag_targets:
                        pre_failures[f['index']] = f'could not locate the file input: {tag_error}'
                elif isinstance(tag_page, dict) and tag_page.get('__error'):
                    for f in tag_targets:
                        pre_failures[f['index']] = (
                            f"could not locate the file input: {tag_page.get('message', 'unknown')}")
                elif isinstance(tag_page, dict):
                    for r in tag_page.get('results') or []:
                        if r.get('ok'):
                            tagged.add(r.get('index'))
                        else:
                            pre_failures[r.get('index')] = r.get('error', 'file input not found')
                for f in tag_targets:
                    if f['index'] not in tagged and f['index'] not in pre_failures:
                        pre_failures[f['index']] = 'file input not tagged'
            for f in file_fields:
                if f['index'] in pre_failures or f['index'] not in uploads:
                    continue
                params = {'tabId': int(tab_id), **uploads[f['index']]['payload']}
                if f['selector']:
                    params['selector'] = f['selector']
                else:
                    params['ref'] = f"tofu-upload-{f['index']}"
                _res, up_error = send('page_upload', params, timeout=60)
                if up_error:
                    pre_failures[f['index']] = f'upload failed: {up_error}'

        script_fields = [f for f in plan_fields
                         if f['kind'] != 'file' or f['index'] not in pre_failures]
        built = _rust_bridge.call(
            'advanced_build_fill_form_script',
            {
                'script_fields': script_fields,
                'field_delay': float(field_delay),
                'timeout': float(timeout),
                'submit_selector': str(submit_selector or ''),
                'submit_text': str(submit_text or ''),
                'has_pre_failures': bool(pre_failures),
            },
            sanitize=True,
        )
        page, error = send('execute_js', {
            'tabId': int(tab_id), 'code': built['code'],
        }, timeout=int(built['send_timeout']))
        if error:
            return _fill_failure(f'form fill command failed: {error}', len(fields))
        if isinstance(page, dict) and page.get('__error'):
            return _fill_failure(f"page script error: {page.get('message', 'unknown')}", len(fields))
        if not isinstance(page, dict) or not isinstance(page.get('results'), list):
            return _fill_failure('page returned no field results', len(fields))

        snapshot_path = _write_form_snapshot(owner_user_id, tab_id, page.get('formHtml') or '')
        return _rust_bridge.call(
            'advanced_reconcile_fill_form',
            {
                'plan_fields': plan_fields,
                'page': page,
                'pre_failures': {str(k): v for k, v in pre_failures.items()},
                'submit_selector': str(submit_selector or ''),
                'submit_text': str(submit_text or ''),
                'snapshot_path': snapshot_path,
                'elapsed_ms': (time.time() - start_time) * 1000.0,
            },
            sanitize=True,
        )
    except Exception as exc:
        logger.warning('fill_form_single_pass failed: %s', exc, exc_info=True)
        return _fill_failure(f'Exception: {exc}', len(fields or []),
                             elapsed_ms=round((time.time() - start_time) * 1000, 2))


_TOOL_DEFS = _rust_bridge.call('advanced_tool_definitions')
ADVANCED_BROWSER_TOOL_MENU_CLICK = _TOOL_DEFS['ADVANCED_BROWSER_TOOL_MENU_CLICK']
ADVANCED_BROWSER_TOOL_FILL_FORM = _TOOL_DEFS['ADVANCED_BROWSER_TOOL_FILL_FORM']
ADVANCED_BROWSER_TOOLS = list(_TOOL_DEFS['ADVANCED_BROWSER_TOOLS'])
ADVANCED_BROWSER_TOOL_NAMES = set(_TOOL_DEFS['ADVANCED_BROWSER_TOOL_NAMES'])
