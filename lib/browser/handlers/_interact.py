"""Current intent-based browser interaction handlers (Rust-backed formatting)."""

import json

from lib.browser import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)
_NO_TAB_ERR = ('Error: no tab to act on. Pass tab_id, or call browser_navigate first '
               '(it opens an automation tab), or pass the id of a tab the user already has open.')


def _retarget_if_tab_gone(note, tab_id, fn_args, runtime):
    if fn_args.get('tabId') is not None or not note or not _rust_bridge.call('handlers_tab_gone_matches', {'note': str(note)}):
        return None, note, False
    from lib.browser._resolve import forget_work_tab, resolve_work_tab
    forget_work_tab(runtime.route_key, tab_id)
    retry_tab = resolve_work_tab({}, route_key=runtime.route_key, send=runtime.send)
    return (None, note, True) if (retry_tab is None or retry_tab == tab_id) else (retry_tab, note, False)


_trusted_suffix = lambda result: str(_rust_bridge.call('handlers_trusted_suffix', {'result': result}, sanitize=True))


def _resolve_target_with_forward(fn_args, runtime, kinds, *, format_kind='control', missing_msg=None):
    from lib.browser._resolve import resolve_element, resolve_work_tab
    tab_id = resolve_work_tab(fn_args, route_key=runtime.route_key, send=runtime.send)
    if tab_id is None:
        return None, '', '', _NO_TAB_ERR
    selector, text_query = fn_args.get('selector', ''), fn_args.get('text', '')
    if not selector and not text_query:
        return None, '', '', (missing_msg or "Error: say WHICH control — text='同意协议' (fuzzy-matched) or selector='#id' (explicit).")
    if selector:
        return tab_id, selector, '', None
    el, note, candidates = resolve_element(tab_id, text_query, kinds, send=runtime.send)
    add_note = False
    if el is None:
        retry_tab, note, add_note = _retarget_if_tab_gone(note, tab_id, fn_args, runtime)
        if retry_tab is not None:
            tab_id = retry_tab
            el, note, candidates = resolve_element(tab_id, text_query, kinds, send=runtime.send)
    if el is None:
        err = str(_rust_bridge.call('handlers_format_no_match', {
            'kind': format_kind, 'query': str(text_query), 'note': str(note or ''),
            'candidates': list(candidates or ()), 'add_no_auto_note': add_note,
        }))
        return None, '', '', err
    return tab_id, el.get('selector', ''), el.get('targetSelector') or '', None


def _send_built(kind, fn_args, runtime, tab_id, selector='', forward_target=''):
    spec = _rust_bridge.call('handlers_build_interact_command', {
        'kind': kind, 'fn_args': fn_args, 'tab_id': int(tab_id), 'selector': str(selector), 'forward_target': str(forward_target),
    }, sanitize=True)
    if not spec.get('ok'):
        return None, None, str(spec['error'])
    res, err = runtime.send(spec['command'], spec['params'], timeout=int(spec['timeout']))
    return res, err, None


def _read_elements(fn_args, runtime):
    tab_id = fn_args.get('tabId')
    if tab_id is None:
        return 'Error: tabId is required. Use browser_list_tabs first.'
    result, error = runtime.send('get_interactive_elements', {
        'tabId': int(tab_id), 'maxElements': fn_args.get('maxElements', 200), 'viewport': fn_args.get('viewport', False),
    }, timeout=15)
    if error:
        return f'Error getting elements from tab {tab_id}: {error}'
    from ._tabs import _result_url_allowed
    if not _result_url_allowed(result, runtime):
        return 'Error: browser read result was denied by domain policy'
    if isinstance(result, dict):
        from lib.browser.presentation import BrowserPresentation
        pres = BrowserPresentation(runtime.owner_user_id)
        elements = result.get('elements', [])
        projected = [{
            'tag': el.get('tag', '?'), 'text': pres.text(el.get('text', '')),
            'selector': pres.text(el.get('selector', '')[:512]),
            'pointer': bool(el.get('pointer')), 'disabled': bool(el.get('disabled')),
            **{k: pres.text(str(el[k])) for k in ('role', 'type', 'ariaLabel', 'title', 'placeholder') if el.get(k)},
            **({'href': pres.url(el['href'])} if el.get('href') else {}),
        } for el in elements if isinstance(el, dict)]
        return str(_rust_bridge.call('handlers_format_interactive', {
            'title': pres.text(result.get('title', '')), 'url': pres.url(result.get('url', '')),
            'total': int(result.get('total', len(elements))), 'elements': projected,
        }, sanitize=True))
    return json.dumps(result, ensure_ascii=False, indent=2)


def _handle_click(fn_args, runtime):
    from lib.browser._resolve import action_receipt, auto_wait, tab_snapshot
    text_query = fn_args.get('text', '')
    tab_id, selector, fwd, err = _resolve_target_with_forward(
        fn_args, runtime, 'clickable', format_kind='click',
        missing_msg="Error: say WHAT to click — text='登录' (fuzzy-matched) or selector='#id' (explicit).")
    if err:
        return err
    matched_note = f' [matched "{text_query}"]' if (not fn_args.get('selector') and text_query) else ''
    wait_note = '' if text_query else auto_wait(tab_id, selector, send=runtime.send)
    before = tab_snapshot(tab_id, send=runtime.send)
    result, error, _ = _send_built('click', fn_args, runtime, tab_id, selector, fwd)
    if error:
        return f'Error clicking element in tab {tab_id}: {error}'
    if isinstance(result, dict):
        from lib.browser.presentation import BrowserPresentation
        pres = BrowserPresentation(runtime.owner_user_id)
        presented = {
            'targetCode': pres.text(str(result['targetCode'])) if result.get('targetCode') else '',
            'obscuring': pres.text(str(result['obscuring'])) if result.get('obscuring') else '',
            'error': pres.text(str(result.get('error', 'unknown error'))),
            'tag': pres.text(str(result.get('tag', '?'))), 'text': pres.text(str(result.get('text', ''))),
        }
        receipt = action_receipt(tab_id, before, route_key=runtime.route_key, send=runtime.send) if result.get('clicked') else ''
        return str(_rust_bridge.call('handlers_format_click', {
            'result': result, 'selector': str(selector), 'matched_note': matched_note,
            'wait_note': wait_note, 'receipt': receipt, 'presented': presented,
        }, sanitize=True))
    return json.dumps(result, ensure_ascii=False, indent=2)


def _handle_type(fn_args, runtime):
    from lib.browser._resolve import action_receipt, resolve_work_tab, tab_snapshot
    if fn_args.get('value') is None:
        return _NO_TAB_ERR if resolve_work_tab(fn_args, route_key=runtime.route_key, send=runtime.send) is None else 'Error: value is required (the text to type into the field).'
    value, text_query = fn_args.get('value'), fn_args.get('text', '')
    tab_id, selector, _fwd, err = _resolve_target_with_forward(
        fn_args, runtime, 'input', format_kind='type',
        missing_msg="Error: say WHICH field — text='搜索' (matches placeholder/label) or selector='#input'.")
    if err:
        return err
    matched_note = f' [matched "{text_query}"]' if (not fn_args.get('selector') and text_query) else ''
    before = tab_snapshot(tab_id, send=runtime.send)
    result, error, _ = _send_built('type', fn_args, runtime, tab_id, selector)
    if error:
        return f'Error typing into tab {tab_id}: {error}'
    receipt = '' if (isinstance(result, dict) and result.get('error')) else action_receipt(tab_id, before, route_key=runtime.route_key, send=runtime.send)
    return str(_rust_bridge.call('handlers_format_type', {
        'result': result, 'value_len': len(str(value)), 'selector': str(selector),
        'clear_first': bool(fn_args.get('clearFirst', True)), 'matched_note': matched_note, 'receipt': receipt,
    }, sanitize=True))


def _handle_press_key(fn_args, runtime):
    from lib.browser._resolve import action_receipt, resolve_work_tab, tab_snapshot
    tab_id = resolve_work_tab(fn_args, route_key=runtime.route_key, send=runtime.send)
    if tab_id is None:
        return _NO_TAB_ERR
    before = tab_snapshot(tab_id, send=runtime.send) if fn_args.get('keys') else None
    result, error, val_err = _send_built('press', fn_args, runtime, tab_id)
    if val_err:
        return val_err
    if error:
        return f'Error sending keyboard input in tab {tab_id}: {error}'
    receipt = action_receipt(tab_id, before, route_key=runtime.route_key, send=runtime.send) if isinstance(result, dict) and result.get('success') else ''
    return str(_rust_bridge.call('handlers_format_press', {'result': result, 'keys': str(fn_args.get('keys', '')), 'receipt': receipt}, sanitize=True))


def _handle_check(fn_args, runtime):
    from lib.browser._resolve import action_receipt, tab_snapshot
    tab_id, selector, fwd, err = _resolve_target_with_forward(fn_args, runtime, 'clickable')
    if err:
        return err
    before = tab_snapshot(tab_id, send=runtime.send)
    result, error, _ = _send_built('check', fn_args, runtime, tab_id, selector, fwd)
    if error:
        return f'Error setting checked in tab {tab_id}: {error}'
    if isinstance(result, dict):
        receipt = action_receipt(tab_id, before, route_key=runtime.route_key, send=runtime.send) if result.get('applied') else ''
        return str(_rust_bridge.call('handlers_format_check', {'result': result, 'selector': str(selector), 'receipt': receipt}, sanitize=True))
    return json.dumps(result, ensure_ascii=False, indent=2)


def _handle_select_option(fn_args, runtime):
    from lib.browser._resolve import action_receipt, tab_snapshot
    option = fn_args.get('option')
    if option is None or str(option) == '':
        return 'Error: option is required (the visible option text to choose).'
    tab_id, selector, fwd, err = _resolve_target_with_forward(fn_args, runtime, 'clickable')
    if err:
        return err
    before = tab_snapshot(tab_id, send=runtime.send)
    result, error, _ = _send_built('select', fn_args, runtime, tab_id, selector, fwd)
    if error:
        return f'Error selecting option in tab {tab_id}: {error}'
    if isinstance(result, dict):
        from lib.browser.presentation import BrowserPresentation
        pres = BrowserPresentation(runtime.owner_user_id)
        opts = result.get('options')
        presented = {
            'text': pres.text(str(result.get('text', ''))), 'error': pres.text(str(result.get('error', 'unknown error'))),
            'options': [pres.text(str(o)) for o in opts[:8]] if isinstance(opts, list) else None,
        }
        receipt = action_receipt(tab_id, before, route_key=runtime.route_key, send=runtime.send) if result.get('selected') else ''
        return str(_rust_bridge.call('handlers_format_select', {
            'result': result, 'selector': str(selector), 'receipt': receipt, 'presented': presented,
        }, sanitize=True))
    return json.dumps(result, ensure_ascii=False, indent=2)


def _handle_scroll(fn_args, runtime):
    from lib.browser._resolve import resolve_work_tab
    tab_id = resolve_work_tab(fn_args, route_key=runtime.route_key, send=runtime.send)
    if tab_id is None:
        return _NO_TAB_ERR
    result, error, _ = _send_built('scroll', fn_args, runtime, tab_id)
    if error:
        return f'Error scrolling in tab {tab_id}: {error}'
    return str(_rust_bridge.call('handlers_format_scroll', {
        'result': result, 'selector': fn_args.get('selector'), 'direction': str(fn_args.get('direction', 'down')),
    }, sanitize=True))
