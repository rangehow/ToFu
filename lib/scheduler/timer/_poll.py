"""lib/scheduler/timer/_poll.py — Timer poll logic (LLM poll agent loop).

Pure prompt construction, reconcile field transitions, poll-tool policy,
check-command output formatting, result truncation, and poll commit payload
building execute in Rust (``tofu-scheduler-cli``).
"""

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
    evaluate_predicate,
    predicate_audit_fields,
    reconcile_and_decide,
    run_readiness_command,
)

from ._state import _active_timers as _active_timers, _timers_lock as _timers_lock, remove_live_watcher as remove_live_watcher
from ._crud import _timer_client

logger = get_logger(__name__)

_reconcile_audit: dict[str, dict] = {}
_reconcile_audit_lock = threading.Lock()


def _count_trailing_ambiguous_code_polls(
    timer_id: str, *, user_id: int, lookback: int = 20,
) -> int:
    """Count consecutive most-recent ``code``-tier ambiguous polls."""
    rows = _timer_client().query(
        'timer.poll.log', {
            'timer_id': timer_id, 'user_id': int(user_id),
            'limit': lookback})
    return int(_rust_call('proactive.count_trailing_ambiguous', {
        'rows': [dict(r) for r in rows],
    }))


def _apply_reconcile_poll(timer: dict, predicate_result, llm_ready,
                          llm_available: bool):
    """Run reconcile_and_decide for a code/hybrid timer and persist its effects."""
    timer_id = timer['id']
    kind = timer.get('condition_kind', 'llm')
    current_streak = int(timer.get('promotion_streak', 0) or 0)
    user_id = int(timer['user_id'])
    fallback_streak = (_count_trailing_ambiguous_code_polls(
        timer_id, user_id=user_id)
                       if kind == 'code' else 0)

    outcome = reconcile_and_decide(
        kind=kind,
        predicate=predicate_result,
        llm_ready=llm_ready,
        llm_available=llm_available,
        current_streak=current_streak,
        fallback_streak=fallback_streak,
        allow_promotion=False,
        allow_demotion=bool(str(timer.get('check_instruction') or '').strip()),
    )

    now = datetime.now().isoformat()
    fields = _rust_call('proactive.reconcile_update_fields', {
        'id_key': 'timer_id',
        'id_val': timer_id,
        'user_id': user_id,
        'now_text': now,
        'kind': kind,
        'current_streak': current_streak,
        'outcome': {
            'authoritative_ready': outcome.authoritative_ready,
            'tier': outcome.tier,
            'new_kind': outcome.new_kind,
            'new_streak': outcome.new_streak,
            'new_fallback_streak': outcome.new_fallback_streak,
            'predicate_matched': outcome.predicate_matched,
            'llm_agreed': outcome.llm_agreed,
            'fallback_to_llm': outcome.fallback_to_llm,
            'promoted': outcome.promoted,
            'demoted': outcome.demoted,
            'note': outcome.note,
        },
        'expected_status': 'active',
    })
    if fields is not None:
        _timer_client(write=True).command(
            'timer.update', fields,
            f'timer.reconcile:{timer_id}:{uuid.uuid4().hex}')
    if outcome.promoted:
        audit_log('timer_predicate_promoted', timer_id=timer_id,
                  **predicate_audit_fields(timer), streak=outcome.new_streak)
        logger.info('[Timer:%s] ✅ Predicate PROMOTED to code (streak=%d) — '
                    'LLM drops out of future polls', timer_id, outcome.new_streak)
    elif outcome.demoted:
        audit_log('timer_predicate_demoted', timer_id=timer_id,
                  **predicate_audit_fields(timer), reason=outcome.note[:200])
        logger.warning('[Timer:%s] ⚠️ Predicate DEMOTED to hybrid — %s',
                       timer_id, outcome.note)

    with _reconcile_audit_lock:
        _reconcile_audit[timer_id] = {
            'tier': outcome.tier,
            'predicate_matched': outcome.predicate_matched,
            'llm_agreed': outcome.llm_agreed,
        }
    return outcome


_POLL_SYSTEM_PROMPT = str(_rust_call('timer.poll_system_prompt', {}))


def _run_check_command(check_command: str, timer_id: str, *,
                       owner_user_id: int, project_path: str = '') -> str:
    """Run the optional shell check command and return formatted output."""
    if not check_command.strip():
        return ''

    try:
        result = run_readiness_command(
            check_command, log_id=timer_id, owner_user_id=owner_user_id,
            project_path=project_path)
        return str(_rust_call('timer.format_check_output', {
            'stdout': result.stdout,
            'stderr': result.stderr,
            'returncode': int(result.returncode),
            'error': result.error or '',
        }))
    except subprocess.TimeoutExpired:
        from lib.project_mod.command_log import command_log_fields
        logger.warning('[Timer:%s] Check command timed out after 30s %s',
                       timer_id, command_log_fields(check_command))
        return '(check command timed out after 30s)'
    except Exception as e:
        logger.warning('[Timer:%s] Check command failed: %s', timer_id, e)
        return f'(check command error: {e})'


def _build_poll_tools(
    tools_config: dict,
    *,
    owner_user_id: int,
) -> list | None:
    """Build a tool list for the timer poll based on Rust poll-tool policy."""
    try:
        from lib.tools.code_exec import CODE_EXEC_TOOL
        from lib.tools.project import PROJECT_TOOLS, READ_FILES_TOOL
        from lib.tools.search import build_fetch_url_tool, search_tool_for_request

        browser_clients: list[dict] = []
        if tools_config.get('browserEnabled', False):
            try:
                from lib.browser.queue import get_connected_clients
                raw_clients = get_connected_clients(owner_user_id=str(owner_user_id))
                browser_clients = [
                    {
                        'client_id': str(row.get('client_id') or ''),
                        'last_poll': row.get('last_poll', 0),
                    }
                    for row in raw_clients
                ]
            except Exception as e:
                logger.debug('[Timer] Browser tools skipped: %s', e)

        safe_cfg = {
            key: tools_config[key]
            for key in (
                'projectPath', 'searchMode', 'fetchEnabled', 'codeExecEnabled',
                'browserEnabled', 'browserClientId', 'imageGenEnabled',
            )
            if key in tools_config
        }
        plan = _rust_call('timer.plan_poll_tools', {
            'tools_config': safe_cfg,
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
                tools_config['_resolvedBrowserClientId'] = str(
                    plan.get('selected_browser_client_id') or '')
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

        return tool_list if tool_list else None

    except Exception as e:
        logger.warning('[Timer] Failed to build poll tools: %s', e, exc_info=True)
        return None


def _execute_poll_tool(
    tool_call: dict,
    timer_id: str,
    project_path: str,
    *,
    owner_user_id: int,
    browser_client_id: str = '',
    tool_contract_documents_by_name: Mapping[str, Any] | None = None,
) -> tuple[str, float, bool]:
    """Execute a single tool call within a timer poll."""
    import threading as _threading

    fn_info = tool_call.get('function', {})
    t0 = time.time()

    try:
        from lib.tool_input_repair import ingest_tool_call as _ingest
        _v2_epoch = tool_contract_documents_by_name is not None
        _ing = _ingest(
            tool_call,
            known_tools=(set(tool_contract_documents_by_name)
                         if _v2_epoch else None),
            conv_id=timer_id,
            reject_hallucinated=_v2_epoch,
            contract_documents_by_name=tool_contract_documents_by_name,
        )
    except Exception as _ie:
        if tool_contract_documents_by_name is not None:
            logger.error(
                '[Timer:%s] tool-call ingestion failed inside v2 epoch; '
                'rejecting without execution: %s', timer_id, _ie,
                exc_info=True)
            return (
                'ERROR: Tool call was NOT executed. '
                '[tool_contract_ingest_failed] The current execution contract '
                'could not validate this call. Retry with a currently visible '
                'tool or report the failure.',
                time.time() - t0,
                True,
            )
        logger.warning('[Timer:%s] legacy tool-call ingestion failed '
                       '(dispatching raw): %s', timer_id, _ie)
        _ing = None

    if _ing is not None and _ing.dropped:
        return (f'Error: ignored malformed tool name '
                f'{fn_info.get("name", "?")!r} ({_ing.drop_reason}).',
                time.time() - t0, True)
    if _ing is not None:
        if _ing.alias_kind:
            logger.info('[Timer:%s] Aliased tool name %r → %r (%s)',
                        timer_id, _ing.raw_name, _ing.fn_name, _ing.alias_kind)
        fn_name = _ing.fn_name
        fn_info['name'] = fn_name
        if _ing.parse_error:
            logger.warning('[Timer:%s] Invalid JSON args for %s: %s',
                           timer_id, fn_name, _ing.parse_error)
            return (_ing.parse_error, time.time() - t0, True)
        fn_args = _ing.fn_args
    else:
        fn_name = fn_info.get('name', '?')
        fn_args = {}

    logger.debug('[Timer:%s] Tool call: %s args=%.300s', timer_id, fn_name, str(fn_args)[:300])

    if not isinstance(fn_args, dict):
        fn_args = {}

    try:
        from lib.tasks_pkg.executor import _execute_tool_one

        task_proxy = {
            'id': timer_id,
            'convId': '',
            'status': 'running',
            'events': [],
            'events_lock': _threading.Lock(),
            'toolRounds': [],
            'phase': None,
            '_suppressEvents': True,
            '_userId': int(owner_user_id),
        }
        if tool_contract_documents_by_name is not None:
            task_proxy['_toolContractDocumentsByName'] = dict(
                tool_contract_documents_by_name)

        tc_id = tool_call.get('id', uuid.uuid4().hex[:8])
        round_entry = {
            'roundNum': 0,
            'query': f'{fn_name}({str(fn_args)[:60]})',
            'results': None,
            'status': 'searching',
            'toolName': fn_name,
        }
        cfg = {
            'model': '',
            'thinking_enabled': False,
            'search_mode': 'multi',
            'userId': int(owner_user_id),
            'browserClientId': str(browser_client_id or ''),
        }
        project_enabled = bool(project_path)

        _, tool_content, _ = _execute_tool_one(
            task_proxy, tool_call, fn_name, tc_id, fn_args,
            0, round_entry, cfg, project_path, project_enabled,
        )

        result = str(tool_content) if tool_content is not None else ''
        result = str(_rust_call('timer.truncate_tool_result', {'text': result}))
        elapsed = time.time() - t0
        logger.debug('[Timer:%s] Tool %s completed in %.2fs result_len=%d',
                     timer_id, fn_name, elapsed, len(result))
        return result, elapsed, False

    except Exception as e:
        elapsed = time.time() - t0
        logger.warning('[Timer:%s] Tool %s FAILED in %.2fs: %s',
                       timer_id, fn_name, elapsed, e, exc_info=True)
        return f'Tool error ({fn_name}): {type(e).__name__}: {e}', elapsed, True


def poll_timer(
    timer_id: str, *, user_id: int,
) -> tuple[bool, str, int, bool, bool, str, str, list, str]:
    """Run a single independent poll for a timer."""
    from lib.llm_dispatch import smart_chat
    import lib.scheduler.timer as _timer_pkg

    timer = _timer_pkg._get_timer_row(timer_id, user_id=user_id)
    if not timer or timer['status'] != 'active':
        return False, 'Timer no longer active', 0, False, False, '', '', [], ''

    check_instruction = timer['check_instruction']
    check_command = timer.get('check_command', '')
    condition_kind = timer.get('condition_kind', 'llm')
    condition_command = timer.get('condition_command', '') or ''
    condition_regex = timer.get('condition_regex', '') or ''

    raw_tools_config = timer.get('tools_config', {})
    try:
        tools_config = (dict(raw_tools_config) if isinstance(raw_tools_config, dict)
                        else json.loads(raw_tools_config or '{}'))
        if not isinstance(tools_config, dict):
            tools_config = {}
    except (json.JSONDecodeError, TypeError, ValueError):
        tools_config = {}
    project_path = str(tools_config.get('projectPath') or '')

    if condition_kind == 'code':
        pred = evaluate_predicate(condition_command, condition_regex,
                                  log_id=timer_id, owner_user_id=user_id,
                                  project_path=project_path)
        outcome = _apply_reconcile_poll(timer, pred, llm_ready=None,
                                        llm_available=False)
        return (outcome.authoritative_ready, outcome.note, 0, False, bool(pred.errored),
                pred.output, 'predicate', [], '')

    cmd_output = _run_check_command(
        check_command, timer_id, owner_user_id=user_id, project_path=project_path)

    poll_tools = _build_poll_tools(
        tools_config, owner_user_id=int(user_id))
    try:
        from lib.tools.contracts import compile_execution_contract_documents
        poll_tool_contracts = compile_execution_contract_documents(
            poll_tools or (), namespace='timer')
    except Exception as e:
        logger.error(
            '[Timer:%s] Failed to compile poll ToolContractV2 epoch; '
            'disabling tools for this poll: %s', timer_id, e, exc_info=True)
        audit_log(
            'timer_tool_contract_compile_failed', timer_id=timer_id,
            owner_user_id=int(user_id), error=type(e).__name__)
        poll_tools = None
        poll_tool_contracts = {}
    project_path = tools_config.get('projectPath', '')
    browser_client_id = str(
        tools_config.get('_resolvedBrowserClientId') or '')

    messages = _rust_call('timer.build_poll_messages', {
        'check_instruction': check_instruction,
        'check_command': check_command,
        'cmd_output': cmd_output,
        'now_display': datetime.now().strftime('%Y-%m-%d %H:%M:%S'),
        'poll_count': int(timer.get('poll_count', 0) or 0),
    })

    total_tokens = 0
    poll_model = ''
    tool_trace: list = []
    content = ''
    _last_round = [0]

    def _poll_dispatch(rnd, _tools):
        nonlocal content, total_tokens, poll_model
        _last_round[0] = rnd
        with log_context('timer_poll', logger=logger):
            _content, usage = smart_chat(
                messages,
                max_tokens=4096 if poll_tools else 256,
                temperature=0,
                thinking_enabled=False,
                tools=poll_tools,
                capability='cheap',
                owner_user_id=int(user_id),
                abort_check=_poll_cancelled,
                log_prefix=f'[Timer:{timer_id}:R{rnd}]',
            )
        content = _content or ''
        tool_calls = []
        if isinstance(usage, dict):
            total_tokens += usage.get('total_tokens', 0)
            _disp = usage.get('_dispatch')
            if isinstance(_disp, dict) and _disp.get('model'):
                poll_model = _disp['model']
            tool_calls = usage.get('_tool_calls', [])
        msg = {'role': 'assistant', 'content': _content or None,
               'tool_calls': tool_calls}
        return msg, None, usage

    def _poll_on_tool_round(rnd, msg):
        tcs = msg.get('tool_calls') or []
        logger.info('[Timer:%s] Round %d: %d tool call(s) → %s',
                    timer_id, rnd, len(tcs),
                    [tc.get('function', {}).get('name', '?') for tc in tcs])
        messages.append(msg)

    def _poll_execute(rnd, tc):
        tc_id = tc.get('id', uuid.uuid4().hex[:8])
        _fn = tc.get('function', {})
        result, _elapsed, _is_err = _timer_pkg._execute_poll_tool(
            tc,
            timer_id,
            project_path,
            owner_user_id=int(user_id),
            browser_client_id=browser_client_id,
            tool_contract_documents_by_name=poll_tool_contracts,
        )
        from lib.project_mod import format_tool_args_brief
        tool_trace.append({
            'name': _fn.get('name', '?'),
            'argsBrief': format_tool_args_brief(
                _fn.get('name', '?'), _fn.get('arguments', ''), max_len=120),
            'elapsed': round(_elapsed, 2),
            'isError': bool(_is_err),
        })
        messages.append({
            'role': 'tool',
            'tool_call_id': tc_id,
            'content': result,
        })
        return result

    def _poll_cancelled():
        current = _timer_pkg._get_timer_row(timer_id, user_id=user_id)
        return not current or current.get('status') != 'active'

    try:
        outcome = run_agent_loop(
            abort=AbortSignal.from_callback(_poll_cancelled),
            round_tools=poll_tools,
            dispatch=_poll_dispatch,
            execute_tool=_poll_execute,
            on_tool_round=_poll_on_tool_round,
            max_consecutive_no_progress_rounds=2,
        )
        if not outcome.completed:
            raise RuntimeError(f'verification stopped: {outcome.exit_reason}')
    except Exception as e:
        logger.error('[Timer:%s] Poll LLM call failed (round %d): %s',
                     timer_id, _last_round[0], e, exc_info=True)
        return (False, f'LLM error: {e}', total_tokens, False, True,
                cmd_output, poll_model, tool_trace, '')

    raw_content = content or ''
    parse_error = False
    try:
        from lib.scheduler._shared import parse_json_decision
        ready, reason = parse_json_decision(content, key='ready')
    except (json.JSONDecodeError, TypeError, AttributeError) as e:
        poll_num = (timer.get('poll_count', 0) or 0) + 1
        logger.warning('[Timer:%s] Poll #%d parse FAILURE (model=%s): %s — raw(%d chars): %r',
                       timer_id, poll_num, poll_model or '?', e,
                       len(raw_content), raw_content[:2000])
        ready = False
        parse_error = True
        reason = ('Could not parse the verification decision (LLM did not '
                  'return valid JSON). See raw output below.')

    if condition_kind == 'hybrid':
        pred = evaluate_predicate(condition_command, condition_regex,
                                  log_id=timer_id, owner_user_id=user_id,
                                  project_path=project_path)
        outcome = _apply_reconcile_poll(
            timer, pred, llm_ready=ready, llm_available=not parse_error)
        ready = outcome.authoritative_ready
        if not parse_error:
            reason = f'{reason} [{outcome.note}]'

    return (ready, reason, total_tokens, False, parse_error, cmd_output,
            poll_model, tool_trace, raw_content)


def _record_poll(timer_id: str, decision: str, reason: str,
                 tokens_used: int, check_output: str = '',
                 model: str = '', poll_id: str = '',
                 raw_output: str = '', *, user_id: int) -> None:
    """Write a poll decision to the timer_poll_log table."""
    with _reconcile_audit_lock:
        _audit = _reconcile_audit.pop(timer_id, None)
    commit = _rust_call('timer.prepare_poll_commit', {
        'timer_id': timer_id,
        'user_id': int(user_id),
        'now_iso': datetime.now().isoformat(),
        'decision': decision,
        'reason': reason,
        'check_output': check_output,
        'tokens_used': int(tokens_used),
        'model': model,
        'poll_id': poll_id,
        'raw_output': raw_output,
        'tier': _audit['tier'] if _audit else 'llm',
        'predicate_matched': _audit['predicate_matched'] if _audit else -1,
        'llm_agreed': _audit['llm_agreed'] if _audit else -1,
        'fallback_hex': uuid.uuid4().hex,
    })
    result = _timer_client(write=True).command(
        commit['operation'], commit['payload'], commit['command_id'])
    if result.get('advanced'):
        from ._notify import notify_timer_changed
        notify_timer_changed('progress', user_id=user_id)


def _increment_poll_count(
    timer_id: str, decision: str, reason: str, *, user_id: int,
) -> None:
    """Update the timer's poll count and last-poll fields in DB."""
    now = datetime.now().isoformat()
    changed = bool(_timer_client(write=True).command(
        'timer.progress', {
            'timer_id': timer_id, 'user_id': int(user_id),
            'poll_time': now, 'decision': decision, 'reason': reason,
        }, f'timer.progress:{timer_id}:{uuid.uuid4().hex}').get('changed'))
    if changed:
        from ._notify import notify_timer_changed
        notify_timer_changed('progress', user_id=user_id)


def _mark_exhausted(timer_id: str, *, user_id: int) -> bool:
    """Mark a timer as exhausted (max_polls reached)."""
    try:
        result = _timer_client(write=True).command(
            'timer.update', {'timer_id': timer_id, 'user_id': int(user_id),
                             'status': 'exhausted',
                             'updated_at': datetime.now().isoformat(),
                             'expected_status': 'active'},
            f'timer.exhausted:{timer_id}:{uuid.uuid4().hex}')
        changed = bool(result.get('changed'))
    except Exception as e:
        logger.warning('[Timer:%s] Failed to mark exhausted: %s', timer_id, e, exc_info=True)
        return False
    remove_live_watcher(timer_id)
    with _reconcile_audit_lock:
        _reconcile_audit.pop(timer_id, None)
    if changed:
        from ._notify import notify_timer_changed
        notify_timer_changed('exhausted', user_id=user_id)
    return changed


def _mark_expired(timer_id: str, *, user_id: int) -> bool:
    """Mark a timer as expired (over-age zombie auto-retired on resume)."""
    try:
        now = datetime.now().isoformat()
        changed = bool(_timer_client(write=True).command(
            'timer.update', {'timer_id': timer_id, 'user_id': int(user_id),
                             'status': 'expired',
                             'updated_at': now, 'expected_status': 'active'},
            f'timer.expired:{timer_id}:{uuid.uuid4().hex}').get('changed'))
    except Exception as e:
        logger.warning('[Timer:%s] Failed to mark expired: %s', timer_id, e, exc_info=True)
        return False
    remove_live_watcher(timer_id)
    with _reconcile_audit_lock:
        _reconcile_audit.pop(timer_id, None)
    if changed:
        from ._notify import notify_timer_changed
        notify_timer_changed('expired', user_id=user_id)
    return changed
