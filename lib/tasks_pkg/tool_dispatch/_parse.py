# HOT_PATH
"""Tool-call parsing — parse (or repair) raw ``tool_calls`` into structured tuples (Rust-backed)."""

from __future__ import annotations

import uuid
from typing import Any

from lib.llm_sanitize import _UNNAMED_TOOL_NAME
from lib.log import audit_log, get_logger, task_log_tag
from lib.tasks_pkg.executor import SWARM_TOOL_NAMES
from lib.tasks_pkg.manager import append_event
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call
from lib.tasks_pkg.tool_display import _build_tool_round_entry
from lib.tool_results.tool_caller_identity import normalize_tool_caller
from lib.tool_input_repair import HALLUCINATION_ABORT_THRESHOLD, ingest_tool_call
from lib.tool_results.tool_rejection import stamp_tool_rejection

from lib.tasks_pkg.tool_dispatch._labels import _known_tool_names
from lib.tasks_pkg.tool_dispatch._repair import _apply_repair_to_round, _build_repair_summary

logger = get_logger(__name__)


def _declared_mcp_tool_names(task: dict[str, Any]) -> set[str]:
    """MCP names shown to the model, never execution grants of their own."""
    from lib.tools.disclosure_state import disclosed_entries
    return {
        name for schema in (task.get('_tool_schema') or [])
        if isinstance(schema, dict)
        and isinstance(schema.get('function'), dict)
        and isinstance(name := schema['function'].get('name'), str)
        and name.startswith('mcp__')
    } | {row['name'] for row in disclosed_entries(task)
         if row['name'].startswith('mcp__')}


def _stamp_presentation_parent(target: dict[str, Any],
                               tool_call: dict[str, Any]) -> None:
    """Attach a non-authority parent edge for nested/recovery presentation."""
    parent_id = str(tool_call.get('_presentationParentToolCallId') or '')
    caller = tool_call.get('caller')
    if (not parent_id and isinstance(caller, dict)
            and caller.get('type') == 'program'):
        parent_id = str(caller.get('caller_id') or '')
    if parent_id:
        target['parentToolCallId'] = parent_id


def _invalid_caller_rejection(
    tool_call: dict[str, Any], tool_name: str,
) -> tuple[str, dict[str, Any]] | None:
    """Reject attributed calls whose authority envelope is not trustworthy."""
    if 'caller' not in tool_call or tool_call.get('caller') is None:
        return None
    normalized_caller, reason = normalize_tool_caller(
        tool_call.get('caller'), require_program_identity=False)
    if reason is None:
        if normalized_caller is not None:
            tool_call['caller'] = normalized_caller
        return None
    res = _rust_call('dispatch.format_parse_rejection', {
        'kind': 'invalid_caller', 'tool_name': tool_name, 'reason': reason,
    })
    return str(res['message']), res['meta']


def _unavailable_tool_rejection(
    fn_name: str | None, known: set[str], declared_mcp: set[str],
    *, task: dict[str, Any] | None = None,
) -> tuple[str, dict[str, Any]] | None:
    """Receipt for a real tool this task cannot run; it is not a hallucination."""
    if not isinstance(fn_name, str) or not fn_name or fn_name in known:
        return None
    if isinstance(task, dict):
        disabled_rules = task.get('_disabledTools') or ()
        if disabled_rules:
            from lib.tools.gateway import matching_disabled_rule
            ns_map = task.get('_executableToolNamespaceByName') or {}
            rule = (
                (task.get('_disabledToolRuleByName') or {}).get(fn_name)
                or matching_disabled_rule(fn_name, str(ns_map.get(fn_name) or ''), disabled_rules)
            )
            if rule:
                res = _rust_call('dispatch.format_parse_rejection', {
                    'kind': 'disabled_by_user',
                    'fn_name': fn_name,
                    'rule': rule,
                })
                return str(res['message']), res['meta']
        plan_blocked = task.get('_planBlockedToolNames') or ()
        if fn_name in plan_blocked:
            res = _rust_call('dispatch.format_parse_rejection', {
                'kind': 'plan_mode_soft_revoked',
                'fn_name': fn_name,
            })
            return str(res['message']), res['meta']
    from lib.tools.environment_capabilities import environment_unavailable_tool
    refusal = environment_unavailable_tool(fn_name)
    if refusal is not None:
        res = _rust_call('dispatch.format_parse_rejection', {
            'kind': 'unavailable_env',
            'fn_name': fn_name,
            'message': refusal['message'],
            'recovery_hint': refusal['recovery_hint'],
            'missing_capabilities': refusal['missing_capabilities'],
        })
        return str(res['message']), res['meta']
    if fn_name not in declared_mcp:
        return None
    res = _rust_call('dispatch.format_parse_rejection', {
        'kind': 'unavailable_mcp', 'fn_name': fn_name,
    })
    return str(res['message']), res['meta']


def _reject_undispatched(tc, display_name, tc_id, receipt_msg, rejected_meta,
                         task, tool_round_num, round_num, project_enabled,
                         early_entry=None):
    """Give an UNDELIVERABLE tool call a rejected round + a model-facing receipt."""
    if early_entry is not None:
        rn, round_entry = early_entry
        round_entry['toolName'] = display_name
        round_entry['toolCallId'] = tc_id
        round_entry['toolArgs'] = '{}'
        event_payload = None
    else:
        tool_round_num, round_entry, event_payload = _build_tool_round_entry(
            display_name, {}, tc_id, '{}', tool_round_num, project_enabled,
            conv_id=task.get('convId') or task.get('id'), task=task)
        rn = round_entry['roundNum']
        round_entry['llmRound'] = round_num
        event_payload['llmRound'] = round_num
    round_entry['status'] = 'rejected'
    rejection = stamp_tool_rejection(
        round_entry, rejected_meta, tool_name=display_name, reason=receipt_msg)
    _source = str(tc.get('source') or 'native_direct')
    round_entry['source'] = _source
    if isinstance(tc.get('caller'), dict):
        round_entry['caller'] = dict(tc['caller'])
        if tc['caller'].get('type') == 'program' and tc['caller'].get('caller_id'):
            round_entry['_programCallId'] = tc['caller']['caller_id']
    _stamp_presentation_parent(round_entry, tc)
    if event_payload is not None:
        event_payload['status'] = 'rejected'
        stamp_tool_rejection(event_payload, rejection)
        event_payload['source'] = _source
        if isinstance(tc.get('caller'), dict):
            event_payload['caller'] = dict(tc['caller'])
            if (tc['caller'].get('type') == 'program'
                    and tc['caller'].get('caller_id')):
                event_payload['programCallId'] = tc['caller']['caller_id']
        _stamp_presentation_parent(event_payload, tc)
        task['toolRounds'].append(round_entry)
        append_event(task, event_payload)
    return ((tc, display_name, tc_id, {}, rn, round_entry, receipt_msg),
            tool_round_num)


def _tool_round_arguments(raw_arguments: Any, fn_args: dict, *,
                          json_repaired: bool, repair_log) -> str:
    """Keep untouched JSON-object bytes; serialize actual argument repairs."""
    return str(_rust_call('dispatch.tool_round_arguments', {
        'raw_arguments': raw_arguments if isinstance(raw_arguments, str) else None,
        'fn_args': fn_args if isinstance(fn_args, dict) else {},
        'json_repaired': bool(json_repaired),
        'has_repair_log': bool(repair_log),
    }))


def publish_tool_call_entry(task, round_entry, event_payload, name, number):
    """Announce one prepared occurrence only when its execution owner enters."""
    task['toolRounds'].append(round_entry)
    append_event(task, event_payload)
    if name in SWARM_TOOL_NAMES:
        task['_swarmRoundNum'] = number


def _stamp_thinking(round_entry: dict, event_payload: dict | None, value: str, *,
                    key: str = 'thinking') -> None:
    round_entry[key] = value
    if event_payload is not None:
        event_payload[key] = value


def _stamp_round_prose(round_entry: dict, event_payload: dict | None,
                       model_text: str, public_text: str) -> None:
    if model_text:
        round_entry['assistantModelContent'] = model_text
    if public_text:
        round_entry['assistantContent'] = public_text
        if event_payload is not None:
            event_payload['assistantContent'] = public_text


def _stamp_round_state(round_entry: dict, event_payload: dict | None, state: dict) -> None:
    _stamp_round_prose(round_entry, event_payload, state['model_text'], state['public_text'])
    if state['thinking']:
        _stamp_thinking(round_entry, event_payload, state['thinking'])
    if state['signature']:
        _stamp_thinking(round_entry, event_payload, state['signature'], key='thinkingSignature')
    if state['responses_items']:
        round_entry['_responsesItems'] = state['responses_items']
    if state['anthropic_blocks']:
        round_entry['_anthropicContentBlocks'] = state['anthropic_blocks']


def parse_tool_calls(
    assistant_msg: dict[str, Any],
    task: dict[str, Any],
    round_num: int,
    tool_round_num: int,
    project_enabled: bool,
    early_announced: dict[str, tuple] | None = None,
    *, tool_entry_publisher=None,
) -> tuple[list[tuple], int]:
    """Parse raw tool_calls from the assistant message into structured tuples."""
    tid = task_log_tag(task['id'])
    raw_tool_calls = assistant_msg.get('tool_calls')
    if isinstance(raw_tool_calls, list):
        tool_calls = raw_tool_calls
    elif isinstance(raw_tool_calls, tuple):
        tool_calls = list(raw_tool_calls)
    elif raw_tool_calls is None:
        tool_calls = []
    else:
        tool_calls = [raw_tool_calls]
    assistant_msg['tool_calls'] = tool_calls
    parsed_tcs = []
    _early = early_announced or {}
    _early_claimed: set[str] = set()

    def _take_early(tc_id: str):
        if tc_id in _early_claimed:
            return None
        candidate = _early.get(tc_id)
        if not (isinstance(candidate, tuple) and len(candidate) == 2):
            return None
        _early_claimed.add(tc_id)
        return candidate

    raw_assistant_content = assistant_msg.get('content')
    _assistant_content = (
        raw_assistant_content.strip()
        if isinstance(raw_assistant_content, str) else ''
    )
    _assistant_model_content = _assistant_content
    if _assistant_content:
        from lib.tasks_pkg.stream_handler._intent_stall import strip_silent_turn_marker
        _assistant_content = strip_silent_turn_marker(_assistant_content)
    _ac_tagged = False

    raw_assistant_thinking = assistant_msg.get('reasoning_content')
    _assistant_thinking = (
        raw_assistant_thinking.strip()
        if isinstance(raw_assistant_thinking, str) else ''
    )
    raw_thinking_signature = assistant_msg.get('thinking_signature')
    _assistant_thinking_signature = (
        raw_thinking_signature if isinstance(raw_thinking_signature, str) else ''
    )
    raw_responses_items = assistant_msg.get('_responses_items')
    _assistant_responses_items = (
        raw_responses_items if isinstance(raw_responses_items, list) else []
    )
    raw_anthropic_blocks = assistant_msg.get('_anthropic_content_blocks')
    _assistant_anthropic_blocks = (
        raw_anthropic_blocks if isinstance(raw_anthropic_blocks, list) else []
    )

    def _round_state() -> dict:
        return {'model_text': _assistant_model_content, 'public_text': _assistant_content,
                'thinking': _assistant_thinking, 'signature': _assistant_thinking_signature,
                'responses_items': _assistant_responses_items,
                'anthropic_blocks': _assistant_anthropic_blocks}

    def _has_round_thinking() -> bool:
        return bool(_assistant_model_content or _assistant_thinking
                    or _assistant_thinking_signature or _assistant_responses_items
                    or _assistant_anthropic_blocks)

    _known = _known_tool_names(task)
    _declared_mcp = _declared_mcp_tool_names(task)
    for tool_call_index, raw_tc in enumerate(tool_calls):
        if not isinstance(raw_tc, dict):
            tc_id = f'call_{uuid.uuid4().hex[:12]}'
            tc = {
                'id': tc_id, 'type': 'function',
                'function': {'name': _UNNAMED_TOOL_NAME, 'arguments': '{}'},
            }
            tool_calls[tool_call_index] = tc
            rej = _rust_call('dispatch.format_parse_rejection', {
                'kind': 'malformed_entry', 'index': tool_call_index,
                'shape': type(raw_tc).__name__,
            })
            _receipt, tool_round_num = _reject_undispatched(
                tc, rej['display_name'], tc_id, rej['message'], rej['meta'],
                task, tool_round_num, round_num, project_enabled)
            parsed_tcs.append(_receipt)
            continue

        tc = raw_tc
        raw_tc_id = tc.get('id')
        tc_id = str(raw_tc_id or '').strip()[:200] or f'call_{uuid.uuid4().hex[:12]}'
        if raw_tc_id != tc_id:
            tc['id'] = tc_id

        raw_fn_obj = tc.get('function')
        if raw_fn_obj is not None and not isinstance(raw_fn_obj, dict):
            tc['function'] = {'name': _UNNAMED_TOOL_NAME, 'arguments': '{}'}
            rej = _rust_call('dispatch.format_parse_rejection', {
                'kind': 'malformed_function', 'tc_id': tc_id,
                'shape': type(raw_fn_obj).__name__,
            })
            _receipt, tool_round_num = _reject_undispatched(
                tc, rej['display_name'], tc_id, rej['message'], rej['meta'],
                task, tool_round_num, round_num, project_enabled,
                early_entry=_take_early(tc_id))
            parsed_tcs.append(_receipt)
            continue

        fn_obj = raw_fn_obj or {}
        tc['function'] = fn_obj
        raw_fn_name = fn_obj.get('name')
        if raw_fn_name is not None and not isinstance(raw_fn_name, str):
            fn_obj['name'] = _UNNAMED_TOOL_NAME
            fn_obj['arguments'] = '{}'
            tc['function'] = fn_obj
            rej = _rust_call('dispatch.format_parse_rejection', {
                'kind': 'malformed_name', 'tc_id': tc_id,
                'shape': type(raw_fn_name).__name__,
            })
            _receipt, tool_round_num = _reject_undispatched(
                tc, rej['display_name'], tc_id, rej['message'], rej['meta'],
                task, tool_round_num, round_num, project_enabled,
                early_entry=_take_early(tc_id))
            parsed_tcs.append(_receipt)
            continue

        fn_name = fn_obj.get('name', '')
        _unavailable = _unavailable_tool_rejection(
            fn_name, _known, _declared_mcp, task=task)
        if _unavailable is not None:
            _unavailable_msg, _unavailable_meta = _unavailable
            _receipt, tool_round_num = _reject_undispatched(
                tc, fn_name, tc_id, _unavailable_msg, _unavailable_meta,
                task, tool_round_num, round_num, project_enabled,
                early_entry=_take_early(tc_id))
            parsed_tcs.append(_receipt)
            continue

        _ingested = ingest_tool_call(
            tool_call=tc, known_tools=_known,
            model=task.get('model', '') or '',
            conv_id=task.get('convId', '') or '',
            contract_documents_by_name=(
                task.get('_toolContractDocumentsByName')
                if '_toolContractDocumentsByName' in task else None),
        )
        if _ingested.dropped:
            if _ingested.drop_reason == 'internal_artifact':
                logger.warning('[Task %s] Skipping spurious/internal tool call name: %s', tid, fn_name)
            elif _ingested.drop_reason == 'malformed':
                logger.warning('[Task %s] Skipping malformed tool name (non-alphanumeric): %.80s', tid, fn_name)
            else:
                logger.warning('[Task %s] Skipping tool call with missing function name: %s', tid, tc)
            tc_id = tc.get('id') or f'call_{uuid.uuid4().hex[:12]}'
            if not tc.get('id'):
                tc['id'] = tc_id
            _fn_wire = tc.get('function')
            if isinstance(_fn_wire, dict) and not (_fn_wire.get('name') or ''):
                _fn_wire['name'] = _UNNAMED_TOOL_NAME
            rej = _rust_call('dispatch.format_parse_rejection', {
                'kind': 'dropped_artifact',
                'fn_name': fn_name or '',
                'fn_name_repr': repr(fn_name),
                'tc_id': tc_id,
                'drop_reason': _ingested.drop_reason or 'missing',
            })
            _receipt, tool_round_num = _reject_undispatched(
                tc, rej['display_name'], tc_id, rej['message'], rej['meta'],
                task, tool_round_num, round_num, project_enabled,
                early_entry=_take_early(tc_id))
            parsed_tcs.append(_receipt)
            continue

        _tool_name_aliased = _ingested.raw_name if _ingested.alias_kind else None
        if _ingested.alias_kind:
            logger.info('[Task %s] Aliased tool name %r → %r (%s)',
                        tid, _ingested.raw_name, _ingested.fn_name, _ingested.alias_kind)
        fn_name = _ingested.fn_name
        fn_obj['name'] = fn_name
        _hallucinated = _ingested.rejection
        _contract_error = _ingested.contract_error
        if _hallucinated:
            logger.warning(
                '[Task %s] conv=%s Rejected hallucinated tool %r '
                '(suggestions=%s, repeat=%d)',
                tid, task.get('convId', '') or '', fn_name,
                _hallucinated.get('suggestions'), _ingested.repeat_count)

        tc_id = tc.get('id') or f'call_{uuid.uuid4().hex[:12]}'
        if not tc.get('id'):
            tc['id'] = tc_id
        _json_repaired = _ingested.json_repaired
        _repair_log = _ingested.repair_log or None
        _args_parse_error = _ingested.parse_error
        fn_args = _ingested.fn_args
        _rejection_meta = _rust_call('dispatch.format_parse_rejection', {
            'kind': 'rejection_meta',
            'fn_name': fn_name,
            'hallucinated': _hallucinated,
            'contract_error': _contract_error,
            'parse_error': _args_parse_error or '',
        })

        if _hallucinated:
            _repeat_n = _ingested.repeat_count
            if (_repeat_n >= HALLUCINATION_ABORT_THRESHOLD
                    and not (_hallucinated.get('suggestions') or [])):
                try:
                    if not task.get('_attended'):
                        logger.warning(
                            '[Task %s] conv=%s Unattended execution loop breaker: tool %r '
                            'invented %d× in a row — aborting task to stop the loop',
                            tid, task.get('convId', ''), fn_name, _repeat_n)
                        audit_log('hallucination_loop_break',
                                  tool=fn_name, repeat=_repeat_n,
                                  conv_id=task.get('convId', '') or '',
                                  task_id=task.get('id', '') or '',
                                  model=task.get('model', '') or '')
                        task['aborted'] = True
                        task['_abort_reason'] = 'hallucination_loop'
                except Exception as _e_brk:
                    logger.debug('[Task %s] unattended loop-breaker check skipped: %s', tid, _e_brk)
        elif _repair_log:
            logger.debug('[Task %s] tool=%s tc_id=%s: repaired %d arg(s) %s',
                         tid, fn_name, tc_id, len(_repair_log), _repair_log)

        _repair_summary = _build_repair_summary(
            _json_repaired, _repair_log, tool_name_aliased=_tool_name_aliased,
            resolved_tool_name=fn_name,
            warnings=() if _rejection_meta else _ingested.warnings)

        _caller_rejection = _invalid_caller_rejection(tc, fn_name)
        if _caller_rejection:
            _caller_msg, _caller_meta = _caller_rejection
            _early_entry = _take_early(tc_id)
            if _early_entry is not None:
                rn, round_entry = _early_entry
                round_entry['status'] = 'rejected'
                stamp_tool_rejection(round_entry, _caller_meta, tool_name=fn_name, reason=_caller_msg)
                parsed_tcs.append((tc, fn_name, tc_id, {}, rn, round_entry, _caller_msg))
            else:
                _receipt, tool_round_num = _reject_undispatched(
                    tc, fn_name, tc_id, _caller_msg, _caller_meta,
                    task, tool_round_num, round_num, project_enabled)
                parsed_tcs.append(_receipt)
            continue

        from lib.tasks_pkg.orchestrator._programmatic import reject_programmatic_call
        _program_rejection = reject_programmatic_call(task, tc, fn_name)
        _early_entry = _take_early(tc_id)
        if _program_rejection:
            _program_msg, _program_meta = _program_rejection
            if _early_entry is not None:
                rn, round_entry = _early_entry
                round_entry['status'] = 'rejected'
                stamp_tool_rejection(round_entry, _program_meta, tool_name=fn_name, reason=_program_msg)
                parsed_tcs.append((tc, fn_name, tc_id, {}, rn, round_entry, _program_msg))
            else:
                _receipt, tool_round_num = _reject_undispatched(
                    tc, fn_name, tc_id, _program_msg, _program_meta,
                    task, tool_round_num, round_num, project_enabled)
                parsed_tcs.append(_receipt)
            continue

        tc_args_str = _tool_round_arguments(
            fn_obj.get('arguments'), fn_args,
            json_repaired=_json_repaired, repair_log=_repair_log)

        if _early_entry is not None:
            rn, round_entry = _early_entry
            round_entry['source'] = str(
                tc.get('source') or round_entry.get('source') or 'native_direct')
            if isinstance(tc.get('caller'), dict):
                round_entry['caller'] = dict(tc['caller'])
                if (tc['caller'].get('type') == 'program'
                        and tc['caller'].get('caller_id')):
                    round_entry['_programCallId'] = tc['caller']['caller_id']
            _stamp_presentation_parent(round_entry, tc)
            if _repair_summary:
                _patched = _apply_repair_to_round(
                    round_entry, fn_name, fn_args, _repair_summary,
                    project_enabled, task.get('convId') or task.get('id'), task=task)
                if _patched is not None:
                    from lib.agent_core.events import EventType, emit as _emit_ev
                    _emit_ev(task, EventType.TOOL_PROGRESS,
                             roundNum=rn, toolCallId=tc_id, toolName=fn_name,
                             query=_patched, _repaired=_repair_summary)
            round_entry['toolArgs'] = tc_args_str
            if _rejection_meta:
                round_entry['status'] = 'rejected'
                stamp_tool_rejection(round_entry, _rejection_meta, tool_name=fn_name,
                                     reason=_args_parse_error or '')
            if _contract_error:
                round_entry['status'] = 'rejected'
                round_entry['_contractError'] = _contract_error
            if not _ac_tagged and _has_round_thinking():
                _stamp_round_state(round_entry, None, _round_state())
                _ac_tagged = True
            if tc.get('extra_content'):
                round_entry['extraContent'] = tc['extra_content']
            logger.debug('[Task %s] Reusing early-announced tool_start for %s tc_id=%s rn=%d',
                         tid, fn_name, tc_id, rn)
            if fn_name in SWARM_TOOL_NAMES:
                task['_swarmRoundNum'] = rn
            parsed_tcs.append((tc, fn_name, tc_id, fn_args, rn, round_entry, _args_parse_error))
            continue

        tool_round_num, round_entry, event_payload = _build_tool_round_entry(
            fn_name, fn_args, tc_id, tc_args_str,
            tool_round_num, project_enabled,
            conv_id=task.get('convId') or task.get('id'), task=task,
        )
        rn = round_entry['roundNum']
        round_entry['llmRound'] = round_num
        event_payload['llmRound'] = round_num
        _source = str(tc.get('source') or 'native_direct')
        round_entry['source'] = _source
        event_payload['source'] = _source
        if isinstance(tc.get('caller'), dict):
            round_entry['caller'] = dict(tc['caller'])
            event_payload['caller'] = dict(tc['caller'])
            if (tc['caller'].get('type') == 'program'
                    and tc['caller'].get('caller_id')):
                round_entry['_programCallId'] = tc['caller']['caller_id']
                event_payload['programCallId'] = tc['caller']['caller_id']
        _stamp_presentation_parent(round_entry, tc)
        _stamp_presentation_parent(event_payload, tc)
        if _repair_summary:
            round_entry['_repaired'] = _repair_summary
            event_payload['_repaired'] = _repair_summary
        if _rejection_meta:
            round_entry['status'] = 'rejected'
            event_payload['status'] = 'rejected'
            rejection = stamp_tool_rejection(
                round_entry, _rejection_meta, tool_name=fn_name,
                reason=_args_parse_error or '')
            stamp_tool_rejection(event_payload, rejection)
        if _contract_error:
            round_entry['status'] = 'rejected'
            round_entry['_contractError'] = _contract_error
            event_payload['status'] = 'rejected'
            event_payload['_contractError'] = _contract_error
        if not _ac_tagged and _has_round_thinking():
            _stamp_round_state(round_entry, event_payload, _round_state())
            _ac_tagged = True
        if tc.get('extra_content'):
            round_entry['extraContent'] = tc['extra_content']
            event_payload['extraContent'] = tc['extra_content']
        publisher = publish_tool_call_entry if tool_entry_publisher is None else tool_entry_publisher
        publisher(task, round_entry, event_payload, fn_name, rn)

        parsed_tcs.append((tc, fn_name, tc_id, fn_args, rn, round_entry, _args_parse_error))

    _heal_segment_mirror(task, tid)
    return parsed_tcs, tool_round_num


def _heal_segment_mirror(task, tid):
    """Heal the at-rest segment mirror after the pre-tool prose stamp."""
    if task.get('content') or task.get('thinking'):
        return
    try:
        from lib.conversation_sync.settled_rows import settle_items
        from lib.tasks_pkg.segments import assemble_segments
        task['segments'] = settle_items(
            assemble_segments(task), previous=task.get('segments'))
    except Exception:
        logger.debug('[Task %s] post-parse segment mirror refresh failed',
                     tid, exc_info=True)
