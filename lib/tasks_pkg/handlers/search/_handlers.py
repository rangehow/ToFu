# HOT_PATH
"""web_search / fetch_url tool-handler orchestrators (single + batch)."""

from __future__ import annotations

import threading
import time as _time
from urllib.parse import urlparse

from lib.agent_core.events import EventType, build_event
from lib.log import get_logger
from lib.tasks_pkg.executor import _finalize_tool_round, tool_registry
from lib.tasks_pkg.handlers._adapter import run_batch_concurrent
from lib.tasks_pkg.handlers.search._display import (
    _format_fetch_display, _format_search_display_for_results, _vertical_to_sse_payload,
)
from lib.tasks_pkg.handlers.search import _presentation as _search_pres
from lib.tasks_pkg.handlers.search._presentation import (
    failed_search_observation, fetch_failure_text, fetch_result_with_images,
    format_focused_fetch_passages, format_search_observations, join_fetch_results,
    oversized_query_refusal, retain_fetch_sources, search_observation,
)
from lib.tasks_pkg.manager import append_event
from lib.tasks_pkg.segments import _rust_bridge
from lib.tools.result_envelope import typed_tool_error

logger = get_logger(__name__)


def _load_search_backend():
    from lib.search.search_runtime import ensure_search_runtime
    ensure_search_runtime()
    from lib.tasks_pkg.handlers.search import _core as search_core
    from tofu_search.search import format_search_for_tool_response
    return search_core, format_search_for_tool_response


def _batch_progress_reporter(task, rn, round_entry, total, label_of):
    _done = {'n': 0}
    _lock = threading.Lock()

    def _on_item(idx, item, _result, ok):
        with _lock:
            _done['n'] += 1
            n_done = _done['n']
        try:
            label = label_of(idx, item)
        except Exception as e:
            logger.debug('[Search] batch label failed at idx=%d: %s', idx, e)
            label = str(idx + 1)
        try:
            _evt = build_event(
                EventType.TOOL_PROGRESS, roundNum=rn,
                toolCallId=(round_entry or {}).get('toolCallId', ''),
                toolName=(round_entry or {}).get('toolName') or '',
                detail='%d/%d · %s' % (n_done, total, label),
                batchItem=label, batchDone=n_done, batchTotal=total, batchOk=bool(ok),
            )
            _t_start = (round_entry or {}).get('tStart')
            if _t_start is not None:
                _evt['tStart'] = _t_start
            append_event(task, _evt)
        except Exception as e:
            logger.warning('[Search] batch progress emit failed at idx=%d (non-fatal): %s', idx, e)

    return _on_item


def _search_batch_progress_reporter(task, rn, round_entry, total):
    lock = threading.Lock()
    done = 0

    def report(index, query, ok, diagnostic=None, refusal=''):
        nonlocal done
        with lock:
            done += 1
            classified = _rust_bridge.call(
                'handlers.classify_search_batch_progress',
                {'index': int(index), 'query': str(query or ''),
                 'ok': bool(ok), 'aborted': bool(task.get('aborted')),
                 'diagnostic': diagnostic if isinstance(diagnostic, dict) else None,
                 'refusal': str(refusal or ''), 'done': done, 'total': int(total)},
                sanitize=True,
            )
            try:
                event = build_event(
                    EventType.TOOL_PROGRESS, roundNum=rn,
                    toolCallId=(round_entry or {}).get('toolCallId', ''),
                    toolName=(round_entry or {}).get('toolName') or '',
                    detail=classified['detail'], batchItem=query, batchDone=done,
                    batchTotal=total, batchOk=bool(classified['ok']))
                start = (round_entry or {}).get('tStart')
                if start is not None:
                    event['tStart'] = start
                append_event(task, event)
            except Exception as error:
                logger.warning('[Search] batch progress emit failed at idx=%d (non-fatal): %s',
                               index, error)

    return report


def _normalize_search_depth(value) -> str:
    return str(_rust_bridge.call('handlers.normalize_search_depth',
                                 {'value': value}, sanitize=True))


def _prepare_web_search_batch(queries, freshness, batch_vertical, batch_depth='standard'):
    rows = _rust_bridge.call(
        'handlers.prepare_web_search_batch',
        {'queries': list(queries or ()), 'freshness': str(freshness or ''),
         'batch_vertical': str(batch_vertical or ''),
         'batch_depth': str(batch_depth or 'standard'),
         'max_query_chars': int(getattr(_search_pres, 'WEB_SEARCH_MAX_QUERY_CHARS', 500))},
        sanitize=True,
    )
    return [tuple(r) for r in rows]


@tool_registry.handler('web_search', category='search',
                       description='Perform a web search and return formatted results')
def _handle_web_search(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None):
    queries = fn_args.get('queries')
    if queries and isinstance(queries, list):
        return _handle_web_search_batch(task, tc, fn_name, tc_id, fn_args, queries, rn, round_entry, cfg, project_path, project_enabled, all_tools)

    handler_t0 = _time.time()
    query = fn_args.get('query', '')
    freshness = fn_args.get('freshness', '')
    vertical_param = fn_args.get('vertical', 'auto')
    depth_param = _normalize_search_depth(fn_args.get('depth'))
    user_question = task.get('lastUserQuery', '')
    ui_language = str(cfg.get('uiLang') or '')

    if not query or not query.strip():
        logger.debug('[Search] web_search short-circuit: empty query')
        tool_content = (
            'Error: "query" must be a non-empty string. '
            'Pass the search terms in the `query` field (or `queries` for batch mode).'
        )
    else:
        tool_content = oversized_query_refusal(query)
    if tool_content:
        round_entry['results'] = []
        round_entry['status'] = 'done'
        append_event(task, {'type': 'tool_result', 'roundNum': rn, 'query': query, 'results': [], 'status': 'done'})
        return tc_id, tool_content, False

    search_core, format_search_for_tool_response = _load_search_backend()
    from lib.search.search_bridge import bind_search_browser
    from lib.site_doctor.ownership import search_knowledge_scope
    with bind_search_browser(
            task=task, client_id=cfg.get('browserClientId') or '') as binding, search_knowledge_scope(
                task, binding, repair=True,
                emit=lambda event: append_event(task, {'type': 'tool_progress',
                    'roundNum': rn, 'toolCallId': tc_id, **event})):
        search_kwargs = {'vertical': vertical_param}
        if ui_language:
            search_kwargs['ui_language'] = ui_language
        if depth_param != 'standard':
            search_kwargs['depth'] = depth_param
        results, search_diag, engine_breakdown, vertical_result = search_core._web_search_one(
            query, user_question, freshness, **search_kwargs)
    display_results = _format_search_display_for_results(results)

    if not display_results:
        round_entry['_cacheableResult'] = False
    round_entry['results'] = display_results
    round_entry['status'] = 'done'
    event_payload = {'type': 'tool_result', 'roundNum': rn, 'query': query, 'results': display_results, 'status': 'done'}
    if engine_breakdown:
        round_entry['engineBreakdown'] = engine_breakdown
        event_payload['engineBreakdown'] = engine_breakdown
    if search_diag:
        round_entry['searchDiag'] = search_diag
        event_payload['searchDiag'] = search_diag
    vertical_payload = _vertical_to_sse_payload(vertical_result)
    if vertical_payload:
        round_entry['vertical'] = vertical_payload
        event_payload['vertical'] = vertical_payload
    append_event(task, event_payload)

    tool_content = format_search_observations([
        search_observation(query, results, search_diag, engine_breakdown, vertical_result)
    ], format_search_for_tool_response)

    handler_elapsed = _time.time() - handler_t0
    logger.info('[Search] web_search handler TOTAL: %.1fs  query=%r  results=%d  content_chars=%d  vertical=%s',
                handler_elapsed, query[:60], len(display_results),
                sum(r.get('fetchedChars', 0) for r in display_results),
                vertical_payload.get('domain') if vertical_payload else 'none')
    if handler_elapsed > 30:
        logger.warning('[Search] ⚠ web_search handler SLOW: %.1fs (>30s)  query=%r',
                       handler_elapsed, query[:60])
    return tc_id, tool_content, True


def _handle_web_search_batch(task, tc, fn_name, tc_id, fn_args, queries, rn, round_entry, cfg, project_path, project_enabled, all_tools=None):
    handler_t0 = _time.time()
    user_question = task.get('lastUserQuery', '')
    freshness = fn_args.get('freshness', '')
    batch_vertical = fn_args.get('vertical', 'auto')
    batch_depth = _normalize_search_depth(fn_args.get('depth'))
    ui_language = str(cfg.get('uiLang') or '')

    query_specs = _prepare_web_search_batch(queries, freshness, batch_vertical, batch_depth)
    query_list = [q for _, q, _, _, _, _, _, _ in query_specs]
    n = len(query_specs)
    report = _search_batch_progress_reporter(task, rn, round_entry, n)
    for index, _query, _f, _v, code, refusal, label, _d in query_specs:
        if refusal:
            report(index, label, False, refusal=code)
    if not any(query for query in query_list):
        tool_content = 'Error: "queries" must contain at least one {query} entry.'
        _finalize_tool_round(task, rn, round_entry, [{'type': 'error', 'content': tool_content}])
        return tc_id, tool_content, False

    search_core, format_search_for_tool_response = _load_search_backend()
    runnable = [spec for spec in query_specs if not spec[5]]

    def _worker(spec):
        _index, q, f, v, _code, _refusal, _label, d = spec
        from lib.search.search_bridge import bind_search_browser
        from lib.site_doctor.ownership import search_knowledge_scope
        with bind_search_browser(
                task=task, client_id=cfg.get('browserClientId') or '') as binding, search_knowledge_scope(
                    task, binding, repair=True,
                    emit=lambda event: append_event(task, {'type': 'tool_progress',
                        'roundNum': rn, 'toolCallId': tc_id, **event})):
            search_kwargs = {'vertical': v}
            if ui_language:
                search_kwargs['ui_language'] = ui_language
            if d != 'standard':
                search_kwargs['depth'] = d
            results, search_diag, engine_breakdown, vertical_result = search_core._web_search_one(
                q, user_question, f, **search_kwargs)
        return (q, results, search_diag, engine_breakdown, vertical_result)

    def _on_item(_idx, spec, result, ok):
        report(spec[0], spec[6], ok, result[2] if result is not None else None)

    ran = iter(run_batch_concurrent(runnable, _worker, max_workers=5, tag='Search',
                                    abort=lambda: bool(task.get('aborted')),
                                    on_item=_on_item))

    all_display_results, all_search_diags, search_observations, all_verticals = [], [], [], []
    for _index, q, _f, _v, _code, refusal, _label, _d in query_specs:
        if refusal:
            search_observations.append(failed_search_observation(q, refusal))
            continue
        item = next(ran)
        if item is None:
            search_observations.append(failed_search_observation(q))
            continue
        _q, results, _diag, _breakdown, vertical_result = item
        search_observations.append(search_observation(q, results, _diag, _breakdown, vertical_result))
        if _diag:
            all_search_diags.append({'query': q, **_diag})
        display_results = _format_search_display_for_results(results)
        for dr in display_results:
            dr['_q'] = q
        all_display_results.extend(display_results)
        if vertical_result:
            v_payload = _vertical_to_sse_payload(vertical_result)
            if v_payload:
                all_verticals.append({**v_payload, 'query': q})

    round_entry['results'] = all_display_results
    round_entry['status'] = 'done'
    round_entry['_batchQueries'] = query_list
    event_payload = {
        'type': 'tool_result', 'roundNum': rn, 'query': f'🔍 {n} searches',
        'results': all_display_results, '_batchQueries': query_list, 'status': 'done',
    }
    if all_search_diags:
        round_entry['searchDiags'] = all_search_diags
        event_payload['searchDiags'] = all_search_diags
        primary_diag = next(
            (d for d in all_search_diags if d.get('reason') != 'no_matches'),
            all_search_diags[0],
        )
        round_entry['searchDiag'] = primary_diag
        event_payload['searchDiag'] = primary_diag
    if not all_display_results:
        round_entry['_cacheableResult'] = False
    if all_verticals:
        round_entry['verticals'] = all_verticals
        event_payload['verticals'] = all_verticals
    append_event(task, event_payload)

    tool_content = format_search_observations(search_observations, format_search_for_tool_response)
    logger.info('[Search] web_search BATCH: %d queries in %.1fs  total_results=%d  content_chars=%d',
                n, _time.time() - handler_t0, len(all_display_results), len(tool_content))
    return tc_id, tool_content, True


@tool_registry.handler('fetch_url', category='search',
                       description='Fetch and extract content from a URL')
def _handle_fetch_url(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None):
    from lib.tasks_pkg.tool_dispatch._prefetch import consume_prefetch
    prefetched_items = consume_prefetch(task, fn_name, tc_id, fn_args, round_entry, project_path)
    urls = fn_args.get('urls')
    if urls and isinstance(urls, list):
        return _handle_fetch_url_batch(task, tc, fn_name, tc_id, fn_args, urls, rn, round_entry, cfg, project_path, project_enabled, all_tools,
                                       prefetched_items=prefetched_items)

    user_question = task.get('lastUserQuery', '')
    validated = _rust_bridge.call(
        'handlers.validate_fetch_url_arg',
        {'target_url': str(fn_args.get('url') or '')},
        sanitize=True,
    )
    if not validated.get('valid'):
        if validated.get('kind') == 'empty':
            logger.warning('[Fetch] fetch_url called with no URL: args=%.200s', str(fn_args)[:200])
        else:
            logger.warning('[Fetch] Rejected non-HTTP URL scheme=%r: %s',
                           validated.get('scheme'), str(fn_args.get('url') or '')[:120])
        _finalize_tool_round(task, rn, round_entry, [validated['dr']],
                             query_override=validated['query_override'])
        return tc_id, validated['tool_content'], False
    target_url = validated['url']

    search_core, _ = _load_search_backend()
    from lib.search.search_bridge import bind_search_browser
    with bind_search_browser(task=task, client_id=cfg.get('browserClientId') or ''):
        item = (prefetched_items[0] if prefetched_items is not None
                else search_core._fetch_url_one(target_url, user_question))

    from lib.tasks_pkg.tool_display import _short_url
    dr = _format_fetch_display(item, _short_url)
    if not item['page_content'] and item.get('reason') != 'irrelevant':
        failure = fetch_failure_text(item, task=task, round_entry=round_entry)
        round_entry['_cacheableResult'] = False
        _finalize_tool_round(task, rn, round_entry, [dr],
                             query_override=f'📄 {target_url}', status='error')
        return tc_id, failure, False
    _finalize_tool_round(task, rn, round_entry, [dr], query_override=f'📄 {target_url}')

    page_content = item['page_content']
    filtered_chars = item['filtered_chars']
    error_msg = item.get('error_msg')
    browser_status_unknown = bool(item.get('browser_status_unknown'))
    unknown_note = (' [HTTP status unknown: the browser did not report the final '
                    'document status; content is unverified.]'
                    if browser_status_unknown else '')
    round_entry['_cacheableResult'] = bool(page_content)
    if item.get('source_truncated') or browser_status_unknown:
        from lib.tools.result_projection import TOOL_RESULT_PRODUCER_METADATA_KEY
        metadata = dict(round_entry.get(TOOL_RESULT_PRODUCER_METADATA_KEY) or {})
        if item.get('source_truncated'):
            metadata['truncated'] = True
        if browser_status_unknown:
            metadata['browserHttpStatusUnknown'] = True
        round_entry[TOOL_RESULT_PRODUCER_METADATA_KEY] = metadata

    item_images = tuple(item.get('image_contents') or ())

    def _retain_fetched_source(text, *, force=False):
        return fetch_result_with_images(
            retain_fetch_sources(text, [(target_url, item, text)], force=force), item_images)

    extract_q = str(fn_args.get('extract') or '').strip()
    if page_content and extract_q:
        try:
            from lib.agent_core.execution_budget import model_budget_admission
            from lib.identity import require_user_id
            from lib.search.search_extract import extract_answer
            from lib.tasks_pkg.manager import make_task_abort_check
            abort_check = make_task_abort_check(task, nonblocking_storage=True)
            answer = extract_answer(
                extract_q, target_url, item.get('fetched_source') or page_content,
                model_budget_admit=model_budget_admission(task, cancelled=abort_check),
                abort_check=abort_check,
                owner_user_id=require_user_id(task.get('_userId'), context='fetch extract owner'))
            round_entry['extractMode'] = True
            tool_content = f"Extract from {target_url} — {extract_q}\n\n{answer}{unknown_note}"
            return tc_id, _retain_fetched_source(tool_content, force=True), True
        except Exception as _exc:
            logger.warning('[Fetch] extract mode failed, returning raw content: %s', _exc)
            tool_content = (
                f"(extract mode unavailable: {_exc} — raw content follows)\n\n"
                f"Content from {target_url} ({filtered_chars:,} chars):\n\n"
                f"{page_content}{unknown_note}")
            return tc_id, _retain_fetched_source(tool_content), True

    focus_q = str(fn_args.get('query') or '').strip()
    if page_content and focus_q:
        tool_content, trimmed = format_focused_fetch_passages(
            target_url, focus_q, item.get('fetched_source') or page_content,
            unknown_note=unknown_note)
        if trimmed:
            from lib.tools.result_projection import TOOL_RESULT_PRODUCER_METADATA_KEY
            metadata = dict(round_entry.get(TOOL_RESULT_PRODUCER_METADATA_KEY) or {})
            metadata['truncated'] = True
            round_entry[TOOL_RESULT_PRODUCER_METADATA_KEY] = metadata
        return tc_id, _retain_fetched_source(tool_content, force=True), True

    tool_content = (f"Content from {target_url} ({filtered_chars:,} chars):\n\n{page_content}{unknown_note}"
                    if page_content
                    else f"Failed to fetch {target_url}." + (f' ({error_msg})' if error_msg else ''))
    return tc_id, _retain_fetched_source(tool_content), True


@tool_registry.handler(
    'browser_download_url_to_server', category='browser',
    description='Download one remote URL or browser link into server staging')
def _handle_browser_download_url_to_server(
    task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None,
):
    target_url = str((fn_args or {}).get('url') or '').strip()
    resolved_browser_client_id = ''
    if not target_url and ((fn_args or {}).get('text') or (fn_args or {}).get('selector')):
        from lib.browser.download_target import BrowserDownloadTargetError, resolve_browser_download_element
        try:
            target_url, resolved_browser_client_id = resolve_browser_download_element(
                owner_user_id=task.get('_userId', '') or '',
                client_id=cfg.get('browserClientId') or '',
                tab_id=(fn_args or {}).get('tab_id'),
                text=(fn_args or {}).get('text') or '',
                selector=(fn_args or {}).get('selector') or '',
            )
        except BrowserDownloadTargetError as exc:
            failure = typed_tool_error(
                exc.code, retryable=exc.retryable, next_action=exc.next_action, message=exc.message,
            ).to_envelope_text()
            _finalize_tool_round(
                task, rn, round_entry,
                [{'title': 'Browser download link unavailable', 'snippet': exc.message,
                  'url': '', 'source': 'Browser', 'fetched': False,
                  'fetchedChars': 0, 'badge': exc.code}],
                query_override='⬇ browser link', status='error')
            return tc_id, failure, False

    parsed = urlparse(target_url)
    if parsed.scheme.lower() not in {'http', 'https'} or not parsed.hostname:
        failure = typed_tool_error(
            'server_download_invalid_url', retryable=False,
            next_action='Pass one complete http:// or https:// URL. Use read_files for a local path.',
            message='browser_download_url_to_server requires a complete remote URL or a browser element target.',
        ).to_envelope_text()
        _finalize_tool_round(
            task, rn, round_entry,
            [{'title': 'Server download rejected', 'snippet': 'A valid http(s) URL is required',
              'url': '', 'source': 'Server staging', 'fetched': False,
              'fetchedChars': 0, 'badge': 'invalid URL'}],
            query_override='⬇ server download', status='error')
        return tc_id, failure, False

    search_core, _ = _load_search_backend()
    from lib.search.search_bridge import bind_search_browser
    with bind_search_browser(
            task=task, client_id=(resolved_browser_client_id or cfg.get('browserClientId') or ''),
            required_capabilities=('file_export',)):
        result = search_core.download_url_to_server(
            target_url, owner_user_id=task.get('_userId', '') or '')

    if result.get('error_code'):
        failure = typed_tool_error(
            result['error_code'], retryable=bool(result.get('retryable')),
            next_action=result.get('next_action') or '',
            message=result.get('error_msg') or 'The URL could not be downloaded.',
        ).to_envelope_text()
        _finalize_tool_round(
            task, rn, round_entry,
            [{'title': 'Server download failed',
              'snippet': result.get('error_msg') or result['error_code'],
              'url': '', 'source': 'Server staging', 'fetched': False,
              'fetchedChars': 0, 'badge': result['error_code']}],
            query_override=f'⬇ {parsed.hostname}', status='error')
        return tc_id, failure, False

    built = _rust_bridge.call(
        'handlers.build_download_receipt_payload',
        {'result': result, 'hostname': parsed.hostname},
        sanitize=True,
    )
    _finalize_tool_round(task, rn, round_entry, [built['dr']],
                         query_override=built['query_override'])
    return tc_id, built['tool_content'], False


def _handle_fetch_url_batch(task, tc, fn_name, tc_id, fn_args, urls_specs, rn, round_entry, cfg, project_path, project_enabled, all_tools=None, *, prefetched_items=None):
    handler_t0 = _time.time()
    user_question = task.get('lastUserQuery', '')
    url_list = list(_rust_bridge.call(
        'handlers.normalize_fetch_batch_urls',
        {'urls_specs': list(urls_specs or ())},
        sanitize=True,
    ))
    if not url_list:
        tool_content = 'Error: "urls" must contain at least one {url} entry.'
        _finalize_tool_round(task, rn, round_entry, [{'type': 'error', 'content': tool_content}])
        return tc_id, tool_content, False

    search_core, _ = _load_search_backend()
    n = len(url_list)

    def _worker(target_url):
        from lib.search.search_bridge import bind_search_browser
        with bind_search_browser(task=task, client_id=cfg.get('browserClientId') or ''):
            return search_core._fetch_url_one(target_url, user_question)

    ordered = prefetched_items
    if ordered is None:
        ordered = run_batch_concurrent(
            url_list, _worker, max_workers=8, tag='Fetch',
            abort=lambda: bool(task.get('aborted')),
            on_item=_batch_progress_reporter(task, rn, round_entry, n, lambda idx, _u: url_list[idx]))

    from lib.tasks_pkg.tool_display import _short_url
    all_display_results, all_parts, all_image_contents, source_entries = [], [], [], []
    source_truncated = browser_unknown = False

    for idx, item in enumerate(ordered):
        target_url = url_list[idx]
        if item is None:
            item = {'url': target_url, 'page_content': None, 'is_pdf': False,
                    'raw_chars': 0, 'filtered_chars': 0,
                    'error_msg': 'internal fetch error (see logs)'}
        all_display_results.append(_format_fetch_display(item, _short_url))
        source_truncated |= bool(item.get('source_truncated'))
        browser_unknown |= bool(item.get('browser_status_unknown'))

        page_content = item['page_content']
        if page_content:
            note = (' [HTTP status unknown: the browser did not report the final '
                    'document status; content is unverified.]'
                    if item.get('browser_status_unknown') else '')
            part = f"Content from {target_url} ({item['filtered_chars']:,} chars):\n\n{page_content}{note}"
        else:
            part = fetch_failure_text(item, task=task, round_entry=round_entry)
        all_image_contents.extend(tuple(item.get('image_contents') or ()))
        all_parts.append(part)
        source_entries.append((target_url, item, part))

    round_entry['_cacheableResult'] = bool(all_display_results) and all(
        bool(row.get('fetched')) for row in all_display_results)
    if source_truncated or browser_unknown:
        from lib.tools.result_projection import TOOL_RESULT_PRODUCER_METADATA_KEY
        metadata = {'truncated': True} if source_truncated else {}
        if browser_unknown:
            metadata['browserHttpStatusUnknown'] = True
        round_entry[TOOL_RESULT_PRODUCER_METADATA_KEY] = metadata
    tool_content = retain_fetch_sources(join_fetch_results(all_parts), source_entries)
    from lib.tools.result_value import tool_result_failure_verdict
    _finalize_tool_round(task, rn, round_entry, all_display_results,
                         query_override=f'📄 {n} URLs',
                         status=tool_result_failure_verdict(tool_content) or 'done')
    tool_content = fetch_result_with_images(tool_content, all_image_contents)
    logger.info('[Fetch] fetch_url BATCH: %d URLs (%d OK) in %.1fs  content_chars=%d',
                n, sum(1 for dr in all_display_results if dr.get('fetched')),
                _time.time() - handler_t0, len(tool_content))
    return tc_id, tool_content, True
