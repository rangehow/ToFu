"""lib/scheduler/timer/_poll.py — Thin delegate to pure-Rust timer poll engine."""

from __future__ import annotations

import json
import subprocess
import threading
import time
import uuid
from datetime import datetime
from typing import Any, Mapping

from lib.agent_loop.agent_loop import AbortSignal, run_agent_loop
from lib.log import audit_log, get_logger, log_context
from lib.scheduler._rust_bridge import call as _rust_call
from lib.scheduler._shared import (
    ReconcileOutcome,
    evaluate_predicate,
    fallback_streak_threshold,
    parse_json_decision,
    predicate_audit_fields,
    promotion_streak_threshold,
    run_readiness_command,
)

from ._crud import _timer_client
from ._state import _active_timers as _active_timers, _timers_lock as _timers_lock, remove_live_watcher as remove_live_watcher

logger = get_logger(__name__)
_reconcile_audit: dict[str, dict] = {}
_reconcile_audit_lock = threading.Lock()
_POLL_SYSTEM_PROMPT = str(_rust_call('timer.poll_system_prompt', {}))


def _count_trailing_ambiguous_code_polls(timer_id: str, *, user_id: int, lookback: int = 20) -> int:
    rows = _timer_client().query('timer.poll.log', {'timer_id': timer_id, 'user_id': int(user_id), 'limit': lookback})
    return int(_rust_call('proactive.count_trailing_ambiguous', {'rows': [dict(r) for r in rows]}))


def _apply_reconcile_poll(timer: dict, predicate_result, llm_ready, llm_available: bool):
    timer_id, kind, user_id = timer['id'], timer.get('condition_kind', 'llm'), int(timer['user_id'])
    rows = ([dict(r) for r in _timer_client().query('timer.poll.log', {'timer_id': timer_id, 'user_id': user_id, 'limit': 20})]
            if kind == 'code' else [])
    pred = None if predicate_result is None else {
        'matched': None if predicate_result.matched is None else bool(predicate_result.matched),
        'exit_code': int(getattr(predicate_result, 'exit_code', -1)),
        'error_note': str(getattr(predicate_result, 'error_note', '') or ''),
    }
    rec = _rust_call('proactive.reconcile_poll', {
        'id_key': 'timer_id', 'id_val': timer_id, 'user_id': user_id, 'kind': kind,
        'current_streak': int(timer.get('promotion_streak', 0) or 0), 'poll_log_rows': rows,
        'predicate': pred, 'llm_ready': None if llm_ready is None else bool(llm_ready),
        'llm_available': bool(llm_available), 'promotion_threshold': promotion_streak_threshold(),
        'fallback_threshold': fallback_streak_threshold(), 'allow_promotion': False,
        'allow_demotion': bool(str(timer.get('check_instruction') or '').strip()),
        'now_iso': datetime.now().isoformat(), 'expected_status': 'active',
        'cmd_prefix': 'timer.reconcile', 'cmd_suffix': uuid.uuid4().hex,
    })
    outcome = ReconcileOutcome(**rec['outcome'])
    if rec['update_fields'] is not None:
        _timer_client(write=True).command('timer.update', rec['update_fields'], rec['command_id'])
    if outcome.promoted:
        audit_log('timer_predicate_promoted', timer_id=timer_id, **predicate_audit_fields(timer), streak=outcome.new_streak)
        logger.info('[Timer:%s] ✅ Predicate PROMOTED to code (streak=%d) — LLM drops out of future polls', timer_id, outcome.new_streak)
    elif outcome.demoted:
        audit_log('timer_predicate_demoted', timer_id=timer_id, **predicate_audit_fields(timer), reason=rec['demote_reason_200'])
        logger.warning('[Timer:%s] ⚠️ Predicate DEMOTED to hybrid — %s', timer_id, outcome.note)
    with _reconcile_audit_lock:
        _reconcile_audit[timer_id] = rec['audit_entry']
    return outcome


def _run_check_command(check_command: str, timer_id: str, *, owner_user_id: int, project_path: str = '') -> str:
    if not check_command.strip():
        return ''
    try:
        res = run_readiness_command(check_command, log_id=timer_id, owner_user_id=owner_user_id, project_path=project_path)
        return str(_rust_call('timer.format_check_output', {
            'stdout': res.stdout, 'stderr': res.stderr, 'returncode': int(res.returncode), 'error': res.error or '',
        }))
    except subprocess.TimeoutExpired:
        from lib.project_mod.command_log import command_log_fields
        logger.warning('[Timer:%s] Check command timed out after 30s %s', timer_id, command_log_fields(check_command))
        return '(check command timed out after 30s)'
    except Exception as e:
        logger.warning('[Timer:%s] Check command failed: %s', timer_id, e)
        return f'(check command error: {e})'


def _build_poll_tools(tools_config: dict, *, owner_user_id: int) -> list | None:
    try:
        from lib.tools.code_exec import CODE_EXEC_TOOL
        from lib.tools.project import PROJECT_TOOLS, READ_FILES_TOOL
        from lib.tools.search import build_fetch_url_tool, search_tool_for_request

        browser_clients: list[dict] = []
        if tools_config.get('browserEnabled', False):
            try:
                from lib.browser.queue import get_connected_clients
                browser_clients = [
                    {'client_id': str(r.get('client_id') or ''), 'last_poll': r.get('last_poll', 0)}
                    for r in get_connected_clients(owner_user_id=str(owner_user_id))
                ]
            except Exception as e:
                logger.debug('[Timer] Browser tools skipped: %s', e)
        plan = _rust_call('timer.plan_poll_tools', {
            'tools_config': {k: tools_config[k] for k in ('projectPath', 'searchMode', 'fetchEnabled', 'codeExecEnabled', 'browserEnabled', 'browserClientId', 'imageGenEnabled') if k in tools_config},
            'browser_clients': browser_clients,
        })
        tool_list = []
        if plan['search_enabled']:
            tool_list.append(search_tool_for_request())
        if plan['fetch_enabled']:
            tool_list.append(build_fetch_url_tool())
        tool_list.append(READ_FILES_TOOL)
        if plan['project_enabled']:
            tool_list.extend(PROJECT_TOOLS)
        elif plan['code_exec_enabled']:
            tool_list.append(CODE_EXEC_TOOL)
        if plan['browser_enabled']:
            try:
                tools_config['_resolvedBrowserClientId'] = str(plan.get('selected_browser_client_id') or '')
                from lib.browser.advanced import ADVANCED_BROWSER_TOOLS
                from lib.tools.browser import browser_tools
                tool_list.extend(browser_tools())
                tool_list.extend(ADVANCED_BROWSER_TOOLS)
            except Exception as e:
                logger.debug('[Timer] Browser tools skipped: %s', e)
        if plan['image_gen_enabled']:
            try:
                from lib.tools.image_gen import GENERATE_IMAGE_TOOL
                tool_list.append(GENERATE_IMAGE_TOOL)
            except Exception as e:
                logger.debug('[Timer] Image gen tool skipped: %s', e)
        return tool_list or None
    except Exception as e:
        logger.warning('[Timer] Failed to build poll tools: %s', e, exc_info=True)
        return None


def _execute_poll_tool(
    tool_call: dict, timer_id: str, project_path: str, *, owner_user_id: int,
    browser_client_id: str = '', tool_contract_documents_by_name: Mapping[str, Any] | None = None,
) -> tuple[str, float, bool]:
    fn_info, t0 = tool_call.get('function', {}), time.time()
    try:
        from lib.tool_input_repair import ingest_tool_call as _ingest
        v2 = tool_contract_documents_by_name is not None
        ing = _ingest(tool_call, known_tools=(set(tool_contract_documents_by_name) if v2 else None),
                      conv_id=timer_id, reject_hallucinated=v2,
                      contract_documents_by_name=tool_contract_documents_by_name)
    except Exception as ie:
        if tool_contract_documents_by_name is not None:
            logger.error('[Timer:%s] tool-call ingestion failed inside v2 epoch; rejecting without execution: %s', timer_id, ie, exc_info=True)
            return ('ERROR: Tool call was NOT executed. [tool_contract_ingest_failed] The current execution contract could not validate this call. Retry with a currently visible tool or report the failure.',
                    time.time() - t0, True)
        logger.warning('[Timer:%s] legacy tool-call ingestion failed (dispatching raw): %s', timer_id, ie)
        ing = None
    if ing is not None and ing.dropped:
        return f'Error: ignored malformed tool name {fn_info.get("name", "?")!r} ({ing.drop_reason}).', time.time() - t0, True
    if ing is not None:
        if ing.alias_kind:
            logger.info('[Timer:%s] Aliased tool name %r → %r (%s)', timer_id, ing.raw_name, ing.fn_name, ing.alias_kind)
        fn_name = fn_info['name'] = ing.fn_name
        if ing.parse_error:
            logger.warning('[Timer:%s] Invalid JSON args for %s: %s', timer_id, fn_name, ing.parse_error)
            return ing.parse_error, time.time() - t0, True
        fn_args = ing.fn_args if isinstance(ing.fn_args, dict) else {}
    else:
        fn_name, fn_args = fn_info.get('name', '?'), {}
    try:
        from lib.tasks_pkg.executor import _execute_tool_one
        prep = _rust_call('timer.prepare_poll_tool_exec', {
            'timer_id': timer_id, 'owner_user_id': int(owner_user_id),
            'browser_client_id': str(browser_client_id or ''),
            'fn_name': fn_name, 'fn_args_preview': str(fn_args)[:60],
        })
        task_proxy = prep['task_proxy']
        task_proxy['events_lock'] = threading.Lock()
        if tool_contract_documents_by_name is not None:
            task_proxy['_toolContractDocumentsByName'] = dict(tool_contract_documents_by_name)
        _, tool_content, _ = _execute_tool_one(
            task_proxy, tool_call, fn_name, tool_call.get('id', uuid.uuid4().hex[:8]),
            fn_args, 0, prep['round_entry'], prep['cfg'], project_path, bool(project_path))
        result = str(_rust_call('timer.truncate_tool_result', {'text': '' if tool_content is None else str(tool_content)}))
        return result, time.time() - t0, False
    except Exception as e:
        elapsed = time.time() - t0
        logger.warning('[Timer:%s] Tool %s FAILED in %.2fs: %s', timer_id, fn_name, elapsed, e, exc_info=True)
        return f'Tool error ({fn_name}): {type(e).__name__}: {e}', elapsed, True


def poll_timer(timer_id: str, *, user_id: int) -> tuple[bool, str, int, bool, bool, str, str, list, str]:
    from lib.llm_dispatch import smart_chat
    import lib.scheduler.timer as _timer_pkg

    timer = _timer_pkg._get_timer_row(timer_id, user_id=user_id)
    ctx = _rust_call('timer.prepare_poll_context', {'timer': timer})
    if not ctx['active']:
        return False, 'Timer no longer active', 0, False, False, '', '', [], ''
    tools_config, project_path = ctx['tools_config'], ctx['project_path']
    if ctx['condition_kind'] == 'code':
        pred = evaluate_predicate(ctx['condition_command'], ctx['condition_regex'], log_id=timer_id, owner_user_id=user_id, project_path=project_path)
        outcome = _apply_reconcile_poll(timer, pred, llm_ready=None, llm_available=False)
        return outcome.authoritative_ready, outcome.note, 0, False, bool(pred.errored), pred.output, 'predicate', [], ''

    cmd_output = _run_check_command(ctx['check_command'], timer_id, owner_user_id=user_id, project_path=project_path)
    poll_tools = _build_poll_tools(tools_config, owner_user_id=int(user_id))
    try:
        from lib.tools.contracts import compile_execution_contract_documents
        poll_tool_contracts = compile_execution_contract_documents(poll_tools or (), namespace='timer')
    except Exception as e:
        logger.error('[Timer:%s] Failed to compile poll ToolContractV2 epoch; disabling tools for this poll: %s', timer_id, e, exc_info=True)
        audit_log('timer_tool_contract_compile_failed', timer_id=timer_id, owner_user_id=int(user_id), error=type(e).__name__)
        poll_tools, poll_tool_contracts = None, {}
    project_path = tools_config.get('projectPath', '')
    browser_client_id = str(tools_config.get('_resolvedBrowserClientId') or '')
    messages = _rust_call('timer.build_poll_messages', {
        'check_instruction': ctx['check_instruction'], 'check_command': ctx['check_command'],
        'cmd_output': cmd_output, 'now_display': datetime.now().strftime('%Y-%m-%d %H:%M:%S'),
        'poll_count': ctx['poll_count'],
    })
    state = {'content': '', 'tokens': 0, 'model': '', 'round': 0}
    tool_trace: list = []

    def _cancelled():
        cur = _timer_pkg._get_timer_row(timer_id, user_id=user_id)
        return not cur or cur.get('status') != 'active'

    def _dispatch(rnd, _tools):
        state['round'] = rnd
        with log_context('timer_poll', logger=logger):
            c, usage = smart_chat(
                messages, max_tokens=4096 if poll_tools else 256, temperature=0, thinking_enabled=False,
                tools=poll_tools, capability='cheap', owner_user_id=int(user_id),
                abort_check=_cancelled, log_prefix=f'[Timer:{timer_id}:R{rnd}]')
        ex = _rust_call('timer.extract_poll_round', {'content': c if isinstance(c, str) else None, 'usage': usage if isinstance(usage, dict) else {}})
        state['content'] = ex['content']
        state['tokens'] += int(ex['tokens_delta'])
        if ex['poll_model']:
            state['model'] = ex['poll_model']
        return ex['assistant_msg'], None, usage

    def _on_tool_round(rnd, msg):
        logger.info('[Timer:%s] Round %d: %d tool call(s) → %s', timer_id, rnd, len(msg.get('tool_calls') or ()),
                    [tc.get('function', {}).get('name', '?') for tc in (msg.get('tool_calls') or ())])
        messages.append(msg)

    def _exec(rnd, tc):
        fn = tc.get('function', {})
        res, elapsed, is_err = _timer_pkg._execute_poll_tool(
            tc, timer_id, project_path, owner_user_id=int(user_id),
            browser_client_id=browser_client_id, tool_contract_documents_by_name=poll_tool_contracts)
        from lib.project_mod import format_tool_args_brief
        tool_trace.append({
            'name': fn.get('name', '?'), 'elapsed': round(elapsed, 2), 'isError': bool(is_err),
            'argsBrief': format_tool_args_brief(fn.get('name', '?'), fn.get('arguments', ''), max_len=120),
        })
        messages.append({'role': 'tool', 'tool_call_id': tc.get('id', uuid.uuid4().hex[:8]), 'content': res})
        return res

    try:
        loop_out = run_agent_loop(
            abort=AbortSignal.from_callback(_cancelled), round_tools=poll_tools,
            dispatch=_dispatch, execute_tool=_exec, on_tool_round=_on_tool_round,
            max_consecutive_no_progress_rounds=2)
        if not loop_out.completed:
            raise RuntimeError(f'verification stopped: {loop_out.exit_reason}')
    except Exception as e:
        logger.error('[Timer:%s] Poll LLM call failed (round %d): %s', timer_id, state['round'], e, exc_info=True)
        return False, f'LLM error: {e}', state['tokens'], False, True, cmd_output, state['model'], tool_trace, ''

    raw_content, parse_error = state['content'], False
    try:
        ready, reason = parse_json_decision(raw_content, key='ready')
    except (json.JSONDecodeError, TypeError, AttributeError) as e:
        logger.warning('[Timer:%s] Poll #%d parse FAILURE (model=%s): %s — raw(%d chars): %r',
                       timer_id, ctx['poll_count'] + 1, state['model'] or '?', e, len(raw_content), raw_content[:2000])
        ready, parse_error = False, True
        reason = 'Could not parse the verification decision (LLM did not return valid JSON). See raw output below.'
    if ctx['condition_kind'] == 'hybrid':
        pred = evaluate_predicate(ctx['condition_command'], ctx['condition_regex'], log_id=timer_id, owner_user_id=user_id, project_path=project_path)
        outcome = _apply_reconcile_poll(timer, pred, llm_ready=ready, llm_available=not parse_error)
        ready = outcome.authoritative_ready
        if not parse_error:
            reason = f'{reason} [{outcome.note}]'
    return ready, reason, state['tokens'], False, parse_error, cmd_output, state['model'], tool_trace, raw_content


def _record_poll(timer_id: str, decision: str, reason: str, tokens_used: int, check_output: str = '',
                 model: str = '', poll_id: str = '', raw_output: str = '', *, user_id: int) -> None:
    with _reconcile_audit_lock:
        audit = _reconcile_audit.pop(timer_id, None)
    commit = _rust_call('timer.prepare_poll_commit', {
        'timer_id': timer_id, 'user_id': int(user_id), 'now_iso': datetime.now().isoformat(),
        'decision': decision, 'reason': reason, 'check_output': check_output,
        'tokens_used': int(tokens_used), 'model': model, 'poll_id': poll_id, 'raw_output': raw_output,
        'tier': audit['tier'] if audit else 'llm',
        'predicate_matched': audit['predicate_matched'] if audit else -1,
        'llm_agreed': audit['llm_agreed'] if audit else -1, 'fallback_hex': uuid.uuid4().hex,
    })
    if _timer_client(write=True).command(commit['operation'], commit['payload'], commit['command_id']).get('advanced'):
        from ._notify import notify_timer_changed
        notify_timer_changed('progress', user_id=user_id)


def _increment_poll_count(timer_id: str, decision: str, reason: str, *, user_id: int) -> None:
    req = _rust_call('timer.prepare_status_transition', {
        'timer_id': timer_id, 'user_id': int(user_id), 'kind': 'progress',
        'now_iso': datetime.now().isoformat(), 'cmd_suffix': uuid.uuid4().hex,
        'decision': decision, 'reason': reason,
    })
    if _timer_client(write=True).command(req['operation'], req['payload'], req['command_id']).get('changed'):
        from ._notify import notify_timer_changed
        notify_timer_changed(req['notify_change'], user_id=user_id)


def _retire_timer_status(timer_id: str, kind: str, *, user_id: int) -> bool:
    try:
        req = _rust_call('timer.prepare_status_transition', {
            'timer_id': timer_id, 'user_id': int(user_id), 'kind': kind,
            'now_iso': datetime.now().isoformat(), 'cmd_suffix': uuid.uuid4().hex,
        })
        changed = bool(_timer_client(write=True).command(req['operation'], req['payload'], req['command_id']).get('changed'))
    except Exception as e:
        logger.warning('[Timer:%s] Failed to mark %s: %s', timer_id, kind, e, exc_info=True)
        return False
    remove_live_watcher(timer_id)
    with _reconcile_audit_lock:
        _reconcile_audit.pop(timer_id, None)
    if changed:
        from ._notify import notify_timer_changed
        notify_timer_changed(req['notify_change'], user_id=user_id)
    return changed


def _mark_exhausted(timer_id: str, *, user_id: int) -> bool:
    return _retire_timer_status(timer_id, 'exhausted', user_id=user_id)


def _mark_expired(timer_id: str, *, user_id: int) -> bool:
    return _retire_timer_status(timer_id, 'expired', user_id=user_id)
