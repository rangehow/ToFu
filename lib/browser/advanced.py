"""Current compound browser interactions: menu selection and form fill (Rust-backed)."""

import base64
import mimetypes
import os
import time
from typing import Any
import uuid

from lib.browser import _rust_bridge
from lib.browser._resolve import resolve_element
from lib.log import get_logger
from lib.runtime.runtime_paths import get_runtime_base

logger = get_logger(__name__)
__all__ = [
    'fill_form_single_pass', 'menu_click',
    'ADVANCED_BROWSER_TOOLS', 'ADVANCED_BROWSER_TOOL_NAMES',
    'ADVANCED_BROWSER_TOOL_FILL_FORM', 'ADVANCED_BROWSER_TOOL_MENU_CLICK',
]

_SNAPSHOT_DIR = os.path.join(get_runtime_base(), 'browser_snapshots')
_SNAPSHOT_KEEP, _SNAPSHOT_MAX_BYTES, _SNAPSHOT_PAGE_CHARS = 10, 1_000_000, 240_000
_MAX_UPLOAD_BYTES = 20 * 1024 * 1024


def _match_menu_item(elements: list, needle: str):
    res = _rust_bridge.call('advanced_match_menu_item', {'elements': elements, 'needle': str(needle or '')}, sanitize=True)
    return res.get('element'), list(res.get('available_items') or ())


def _menu_err(kind: str, label: str = '', detail: str = '', needle: str = '', avail=None, step=None) -> dict[str, Any]:
    return _rust_bridge.call('advanced_format_menu_step_error', {
        'kind': kind, 'label': label, 'detail': detail, 'needle': needle, 'avail': avail, 'step': step,
    }, sanitize=True)


def _select_revealed_item(tab_id: int, needle: str, label: str, remaining_fn, *, send, right_click_step=None):
    res, err = send('get_interactive_elements', {'tabId': tab_id, 'viewport': True, 'maxElements': 100}, timeout=min(remaining_fn(), 3))
    if err:
        return None, _menu_err('enum_rc' if right_click_step else 'enum_hover', label, str(err), step=right_click_step[0] if right_click_step else None)
    elements = (res or {}).get('elements', []) if isinstance(res, dict) else []
    item, avail = _match_menu_item(elements, needle)
    if not item:
        return None, _menu_err('not_found', label, needle=needle, avail=avail, step=right_click_step[1] if right_click_step else None)
    click_params = {'tabId': tab_id, 'selector': item['selector'], 'scrollTo': False, **({'rightClick': False} if right_click_step else {})}
    click_res, click_err = send('click_element', click_params, timeout=min(remaining_fn(), 3))
    if click_err or not (isinstance(click_res, dict) and click_res.get('clicked')):
        return None, _menu_err('click_fail', label, str(click_err or ('Unknown error' if right_click_step else 'unknown')), step=right_click_step[2] if right_click_step else None)
    return item, None


def _right_click_menu_select(tab_id: int, target_selector: str, menu_item_text: str,
                             submenu_item_text: str | None = None, menu_wait: float = 0.5,
                             timeout: float = 5.0, *, send) -> dict[str, Any]:
    start_time, steps = time.time(), 0
    rem = lambda: timeout - (time.time() - start_time)
    try:
        _res, err = send('get_interactive_elements', {'tabId': tab_id, 'viewport': False, 'maxElements': 200}, timeout=min(timeout, 3))
        if err:
            return _menu_err('raw', detail=f'Failed to get elements: {err}', step=0)
        steps = 1
        res, err = send('click_element', {'tabId': tab_id, 'selector': target_selector, 'rightClick': True, 'scrollTo': True}, timeout=min(rem(), 3))
        if err or not (isinstance(res, dict) and res.get('clicked')):
            return _menu_err('raw', detail=f"Right-click failed: {err or 'Unknown error'}", step=1)
        time.sleep(menu_wait)
        steps = 3
        _item, fail = _select_revealed_item(tab_id, menu_item_text, 'menu', rem, send=send, right_click_step=(3, 5, 6))
        if fail:
            return fail
        steps = 7
        if submenu_item_text:
            time.sleep(0.3)
            _sub, fail = _select_revealed_item(tab_id, submenu_item_text, 'submenu', rem, send=send, right_click_step=(7, 8, 9))
            if fail:
                return fail
            steps = 9
        return _rust_bridge.call('advanced_format_menu_success', {
            'target': target_selector, 'menu_item': menu_item_text, 'submenu_item': submenu_item_text,
            'elapsed_ms': (time.time() - start_time) * 1000.0, 'steps': steps,
        })
    except Exception as e:
        logger.warning('right_click_menu_select failed for target=%s menu_item=%s after %d steps: %s', target_selector, menu_item_text, steps, e, exc_info=True)
        return {'success': False, 'steps_completed': steps, 'error': f'Exception: {e}', 'elapsed_ms': round((time.time() - start_time) * 1000, 2)}


def menu_click(tab_id: int, item_text: str, target_selector: str | None = None, target_text: str | None = None,
               via: str = 'hover', submenu_item_text: str | None = None, menu_wait: float = 0.5,
               timeout: float = 5.0, *, send) -> dict[str, Any]:
    start_time = time.time()
    rem = lambda: timeout - (time.time() - start_time)
    if not target_selector:
        if not target_text:
            return {'success': False, 'error': 'target_selector or target_text is required'}
        el, note, candidates = resolve_element(tab_id, target_text, 'clickable', send=send)
        if el is None:
            return {'success': False, 'error': f'menu target "{target_text}": {note}', 'available_items': [c.strip() for c in candidates]}
        target_selector = el.get('selector', '')
    if via == 'right_click':
        return _right_click_menu_select(tab_id, target_selector, item_text, submenu_item_text, menu_wait, timeout, send=send)
    try:
        res, err = send('hover_element', {'tabId': tab_id, 'selector': target_selector}, timeout=min(timeout, 3))
        if err or not (isinstance(res, dict) and (res.get('hovered') or res.get('success'))):
            return {'success': False, 'error': f'Hover failed: {err or (res or {}).get("error", "unknown")}'}
        time.sleep(menu_wait)
        for text, lbl, wait in ((item_text, 'menu', 0.0), *(([(submenu_item_text, 'submenu', 0.3)] if submenu_item_text else []))):
            if wait:
                time.sleep(wait)
            _it, fail = _select_revealed_item(tab_id, text, lbl, rem, send=send)
            if fail:
                return fail
        return _rust_bridge.call('advanced_format_menu_success', {
            'via': 'hover', 'target': target_selector, 'menu_item': item_text,
            'submenu_item': submenu_item_text, 'elapsed_ms': (time.time() - start_time) * 1000.0,
        })
    except Exception as e:
        logger.warning('menu_click failed for target=%s item=%s: %s', target_selector, item_text, e, exc_info=True)
        return {'success': False, 'error': f'Exception: {e}', 'elapsed_ms': round((time.time() - start_time) * 1000, 2)}


def _resolve_upload_path(value: str, project_path: str | None):
    raw = str(value or '').strip()
    if not raw:
        return None, 'empty file path'
    expanded = os.path.expanduser(raw)
    if os.path.isabs(expanded):
        path = os.path.realpath(expanded)
    else:
        if not project_path:
            return None, f"'{raw}' is relative but no workspace is active; pass an absolute path"
        from lib.project_mod.path_resolution import _resolve_base
        try:
            base, rel = _resolve_base(project_path, raw)
        except Exception as exc:
            return None, f'cannot resolve path {raw!r}: {exc}'
        path = os.path.realpath(os.path.join(base, rel))
    return (path, None) if os.path.isfile(path) else (None, f'file not found: {raw}')


def _prepare_upload(field: dict, project_path: str | None):
    path, err = _resolve_upload_path(field.get('value'), project_path)
    if err:
        return {'ok': False, 'error': err}
    try:
        size = os.path.getsize(path)
    except OSError as exc:
        return {'ok': False, 'error': f'cannot stat {path}: {exc}'}
    size_err = _rust_bridge.call('advanced_validate_upload_size', {'basename': os.path.basename(path), 'size': int(size)})
    if size_err:
        return {'ok': False, 'error': str(size_err)}
    try:
        with open(path, 'rb') as fh:
            data = fh.read()
    except OSError as exc:
        return {'ok': False, 'error': f'cannot read {path}: {exc}'}
    filename = os.path.basename(path)
    mime = mimetypes.guess_type(path)[0] or 'application/octet-stream'
    return {'ok': True, 'payload': {'data': base64.b64encode(data).decode('ascii'), 'filename': filename, 'mimeType': mime}, 'expectFile': filename}


def _write_form_snapshot(owner_user_id, tab_id, html) -> str | None:
    if not html:
        return None
    try:
        owner = str(_rust_bridge.call('advanced_sanitize_snapshot_owner', {'owner': str(owner_user_id or 'unknown')}))
        directory = os.path.join(_SNAPSHOT_DIR, f'owner-{owner}')
        os.makedirs(directory, exist_ok=True)
        path = os.path.join(directory, f'fill-tab{int(tab_id)}-{time.strftime("%Y%m%d-%H%M%S")}-{uuid.uuid4().hex[:6]}.html')
        tmp_path = path + '.part'
        with open(tmp_path, 'wb') as fh:
            fh.write(html.encode('utf-8', 'replace')[:_SNAPSHOT_MAX_BYTES])
        os.replace(tmp_path, path)
        files = sorted((os.path.join(directory, f) for f in os.listdir(directory) if f.endswith('.html')), key=os.path.getmtime)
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
    out = _rust_bridge.call('advanced_fill_failure', {'shape': str(shape), 'total': int(total), 'elapsed_ms': extra.pop('elapsed_ms', None)})
    out.update(extra)
    return out


def fill_form_single_pass(tab_id: int, fields: list[dict[str, str]], submit_selector: str | None = None,
                          field_delay: float = 0.2, timeout: float = 45.0, submit_text: str | None = None,
                          *, send, owner_user_id=None, project_path=None) -> dict[str, Any]:
    start_time = time.time()
    try:
        fields = list(fields or [])
        if not fields:
            return _fill_failure('no fields given', 0)
        plan_fields = _rust_bridge.call('advanced_compile_plan_fields', {'fields': fields}, sanitize=True)
        pre_failures: dict[int, str] = {}
        file_fields = [f for f in plan_fields if f['kind'] == 'file']
        uploads: dict[int, dict] = {}
        if file_fields:
            for f in file_fields:
                prepared = _prepare_upload(f, project_path)
                if not prepared['ok']:
                    pre_failures[f['index']] = prepared['error']
                else:
                    uploads[f['index']], f['expectFile'] = prepared, prepared['expectFile']
            tag_targets = [f for f in file_fields if f['index'] in uploads and not f['selector']]
            if tag_targets:
                tag_code = str(_rust_bridge.call('advanced_build_tag_file_script', {'tag_targets': tag_targets}, sanitize=True))
                tag_page, tag_error = send('execute_js', {'tabId': int(tab_id), 'code': tag_code}, timeout=20)
                classified = _rust_bridge.call('advanced_classify_tag_results', {
                    'tag_targets': tag_targets, 'tag_page': tag_page, 'tag_error': tag_error,
                }, sanitize=True)
                pre_failures.update({int(k): str(msg) for k, msg in classified.items()})
            for f in file_fields:
                if f['index'] in pre_failures or f['index'] not in uploads:
                    continue
                target_kw = {'selector': f['selector']} if f['selector'] else {'ref': f"tofu-upload-{f['index']}"}
                _res, up_err = send('page_upload', {'tabId': int(tab_id), **uploads[f['index']]['payload'], **target_kw}, timeout=60)
                if up_err:
                    pre_failures[f['index']] = f'upload failed: {up_err}'
        script_fields = [f for f in plan_fields if f['kind'] != 'file' or f['index'] not in pre_failures]
        built = _rust_bridge.call('advanced_build_fill_form_script', {
            'script_fields': script_fields, 'field_delay': float(field_delay), 'timeout': float(timeout),
            'submit_selector': str(submit_selector or ''), 'submit_text': str(submit_text or ''), 'has_pre_failures': bool(pre_failures),
        }, sanitize=True)
        page, error = send('execute_js', {'tabId': int(tab_id), 'code': built['code']}, timeout=int(built['send_timeout']))
        invalid = _rust_bridge.call('advanced_validate_fill_page_result', {'page': page, 'error': error, 'total': len(fields)}, sanitize=True)
        if invalid is not None:
            return invalid
        snapshot_path = _write_form_snapshot(owner_user_id, tab_id, page.get('formHtml') or '')
        return _rust_bridge.call('advanced_reconcile_fill_form', {
            'plan_fields': plan_fields, 'page': page, 'pre_failures': {str(k): v for k, v in pre_failures.items()},
            'submit_selector': str(submit_selector or ''), 'submit_text': str(submit_text or ''),
            'snapshot_path': snapshot_path, 'elapsed_ms': (time.time() - start_time) * 1000.0,
        }, sanitize=True)
    except Exception as exc:
        logger.warning('fill_form_single_pass failed: %s', exc, exc_info=True)
        return _fill_failure(f'Exception: {exc}', len(fields or []), elapsed_ms=(time.time() - start_time) * 1000.0)


_TOOL_DEFS = _rust_bridge.call('advanced_tool_definitions')
ADVANCED_BROWSER_TOOL_MENU_CLICK = _TOOL_DEFS['ADVANCED_BROWSER_TOOL_MENU_CLICK']
ADVANCED_BROWSER_TOOL_FILL_FORM = _TOOL_DEFS['ADVANCED_BROWSER_TOOL_FILL_FORM']
ADVANCED_BROWSER_TOOLS = list(_TOOL_DEFS['ADVANCED_BROWSER_TOOLS'])
ADVANCED_BROWSER_TOOL_NAMES = set(_TOOL_DEFS['ADVANCED_BROWSER_TOOL_NAMES'])
