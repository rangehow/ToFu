"""lib/llm/responses_outbound/_to_responses.py — Chat Completions → Responses API (Rust-backed)."""

from __future__ import annotations

import json

from lib.conversation_sync.settled_rows import is_settled, memo_get, memo_put, settle
from lib.llm._rust_bridge import RustRpcError, call as _rust_call
from lib.llm.conversion import (
    ProtocolConversionError, checked_conversion, conversion_report, object_arguments,
    stop_sequences, tool_name_reverse, validate_request,
)
from lib.llm.responses_outbound._message_phase import replay_phase_messages
from lib.llm.responses_replay import ReplayOrderError, custom_call_indices, ordered_replay
from lib.llm.tool_call_ids import tool_call_id_contract, wire_tool_call_ids
from lib.log import get_logger
from lib.tool_results.tool_history_pairing import adjacent_tool_call_result_pairs

logger = get_logger(__name__)

__all__ = [
    'RESPONSES_PROFILES',
    'openai_body_to_responses',
    'responses_reasoning_replay',
]

#: Per-upstream dialect knobs. ``instructions=None`` → omit the field.
RESPONSES_PROFILES: dict = {
    'default': {
        'instructions': None,
        'drop_params': (),
        'map_max_tokens': True,
        'reasoning_summary': None,
        'include': (),
        'parallel_tool_calls': True,
    },
    'codex': {
        'instructions': '',
        'drop_params': ('temperature', 'top_p', 'max_tokens'),
        'map_max_tokens': False,
        'reasoning_summary': 'auto',
        'include': ('reasoning.encrypted_content',),
        'parallel_tool_calls': True,
    },
}

_MAX_TOOL_NAME = 64

_REPLAY_RESPONSE_ITEM_TYPES = frozenset({
    'reasoning', 'program', 'program_output',
    'tool_search_call', 'tool_search_output',
    'multi_agent_call', 'multi_agent_call_output', 'agent_message',
    'shell_call', 'shell_call_output', 'code_interpreter_call',
    'web_search_call', 'file_search_call', 'computer_call',
})

_ENVELOPE_BODY_KEYS = (
    'model', 'parallel_tool_calls', 'temperature', 'top_p', 'top_k',
    'presence_penalty', 'frequency_penalty', 'max_tokens', 'text',
    'response_format', '_text_verbosity', 'output_config', 'reasoning',
    'reasoning_effort', 'effort', '_reasoning_mode', '_safety_identifier',
)


def _call_responses_out(op, payload):
    try:
        return _rust_call(op, payload)
    except RustRpcError as exc:
        if exc.error_type == 'ProtocolConversionError':
            raise ProtocolConversionError(exc.code or exc.message) from None
        raise


def _is_gpt_56(model: str) -> bool:
    from lib.model_info._openai_gpt56 import is_official_gpt56_model
    return is_official_gpt56_model(model)


def _legacy_feature_gates(body: dict, profile: str) -> tuple[bool, bool]:
    is_gpt_56 = _is_gpt_56(body.get('model', ''))
    feature_profile = str(
        body.get('_responses_feature_profile') or '').strip().lower()
    public = is_gpt_56 and profile != 'codex' and feature_profile == 'openai'
    stateful = (is_gpt_56 and (public or not feature_profile)) or profile == 'codex'
    return public, stateful


def responses_reasoning_replay(body: dict, *, profile: str = 'default') -> bool:
    from lib.llm.route_features import body_route_profile, route_feature
    declared = route_feature(body_route_profile(body), 'responses_reasoning_replay',
                             protocol='responses',
                             oauth='codex' if profile == 'codex' else '')
    return _legacy_feature_gates(body, profile)[1] if declared is None else declared


def _add_stable_prefix_breakpoint(items: list[dict]) -> bool:
    pos = _rust_call("responses_out_stable_prefix_breakpoint_pos", {"items": items})
    if pos is None:
        return False
    items[pos[0]]['content'][pos[1]]['prompt_cache_breakpoint'] = {'mode': 'explicit'}
    return True


def _response_items(msg: dict, *, allow_compaction: bool) -> list[dict]:
    raw = msg.get('_responses_items') or ()
    if not raw:
        return []
    return _rust_call("responses_out_filter_items", {
        "items": list(raw), "allow_compaction": bool(allow_compaction),
    })


def _responses_text_format(response_format) -> dict | None:
    return _call_responses_out("responses_out_text_format", {
        "response_format": response_format,
    })


def _programmatic_eligible_names() -> set[str]:
    try:
        from lib.tools.programmatic import eligible_programmatic_tool_names
        return eligible_programmatic_tool_names()
    except Exception as exc:
        logger.warning('[Responses] PTC eligibility lookup failed: %s', exc)
        return set()


def _enable_programmatic_tools(tools: list[dict], *,
                               eligible: set[str] | None = None) -> list[dict]:
    if eligible is None:
        eligible = _programmatic_eligible_names()
    from lib.tools.programmatic import programmatic_output_schema
    converted: list[dict] = []
    enabled = 0
    for tool in tools:
        copied = dict(tool)
        if copied.get('type') == 'function' and copied.get('name') in eligible:
            copied['allowed_callers'] = ['direct', 'programmatic']
            copied['output_schema'] = programmatic_output_schema()
            enabled += 1
        converted.append(copied)
    if enabled:
        converted.append({'type': 'programmatic_tool_calling'})
    return converted


def _truncate_name(name: str, reverse: dict) -> str:
    if len(name) <= _MAX_TOOL_NAME:
        return name
    for alias, original in reverse.items():
        if original == name:
            return alias
    allocated = tool_name_reverse({'tools': [{'type': 'function', 'function': {
        'name': name}}]})
    alias = next(iter(allocated))
    if alias in reverse and reverse[alias] != name:
        raise ProtocolConversionError('tool_name_collision')
    reverse.update(allocated)
    return alias


def openai_body_to_responses_checked(body: dict, *, profile: str = 'default',
                                     stream: bool = False):
    return checked_conversion(_convert_body_to_responses, body, profile=profile, stream=stream)


def openai_body_to_responses(body: dict, *, profile: str = 'default',
                             stream: bool = False) -> tuple:
    result = openai_body_to_responses_checked(body, profile=profile, stream=stream)
    return result.require_payload(), result.tool_name_reverse


def _convert_body_to_responses(body: dict, *, profile: str = 'default',
                               stream: bool = False) -> tuple:
    validate_request(body, 'responses')

    if stop_sequences(body):
        raise ProtocolConversionError('stop_sequences_unrepresentable')
    if not isinstance(profile, str) or profile not in RESPONSES_PROFILES:
        raise ProtocolConversionError('unsupported_responses_profile')
    prof = RESPONSES_PROFILES[profile]

    model = body.get('model', '')
    is_gpt_56 = _is_gpt_56(model)
    from lib.llm.route_features import body_route_profile, route_feature
    selected = body_route_profile(body)
    legacy_public, legacy_stateful = _legacy_feature_gates(body, profile)

    def supports(feature, legacy=legacy_public):
        declared = route_feature(selected, feature, protocol='responses',
                                 oauth='codex' if profile == 'codex' else '')
        return legacy if declared is None else declared

    replay_enabled = responses_reasoning_replay(body, profile=profile)
    custom_execute = (supports('responses_custom_tool', False) and any(
        isinstance(tool, dict) and tool.get('type') == 'function'
        and isinstance(tool.get('function'), dict)
        and tool['function'].get('name') == 'execute'
        and tool['function'].get('x-tofu-freeform') is True
        for tool in body.get('tools') or ()))

    summary_enabled = supports(
        'responses_reasoning_summary', profile == 'codex' or legacy_public)
    cache_enabled = supports('responses_prompt_cache', legacy_stateful)
    compaction_enabled = supports('responses_compaction')
    breakpoint_mode = str(
        body.get('_gpt56_breakpoint_mode') or 'implicit').lower()
    programmatic_mode = str(
        body.get('_programmatic_tool_calling') or 'off').lower()
    from lib.tools.programmatic import ACTIVE_PROGRAMMATIC_MODES
    programmatic_enabled = (
        supports('responses_programmatic')
        and programmatic_mode in ACTIVE_PROGRAMMATIC_MODES)
    _resolved_ptc = str(
        body.get('_resolved_programmatic_backend') or '').lower()
    if _resolved_ptc and _resolved_ptc != 'native_openai':
        programmatic_enabled = False
    multi_agent_enabled = (
        supports('responses_multi_agent')
        and str(body.get('_multi_agent_mode') or '').lower() == 'read_only')
    _resolved_multi_agent = str(
        body.get('_resolved_multi_agent_backend') or '').lower()
    if _resolved_multi_agent and _resolved_multi_agent != 'native_openai':
        multi_agent_enabled = False
    programmatic_names = (_programmatic_eligible_names()
                          if programmatic_enabled else set())

    normalized_gpt56_effort = None
    if selected is None and is_gpt_56:
        from lib.llm.reasoning import ReasoningContractError, native_reasoning_effort
        from lib.model_info._openai_gpt56 import normalize_gpt56_reasoning_effort
        try:
            raw_eff = native_reasoning_effort(body)
        except ReasoningContractError:
            raw_eff = None
        if raw_eff:
            normalized_gpt56_effort = normalize_gpt56_reasoning_effort(raw_eff)

    envelope_body = {k: body[k] for k in _ENVELOPE_BODY_KEYS if k in body}
    env = _call_responses_out("responses_out_build_envelope", {
        "body": envelope_body,
        "profile": profile,
        "stream": bool(stream),
        "prof": {
            "instructions": prof['instructions'],
            "drop_params": list(prof['drop_params']),
            "map_max_tokens": bool(prof['map_max_tokens']),
            "reasoning_summary": prof['reasoning_summary'],
            "include": list(prof['include']),
            "parallel_tool_calls": bool(prof['parallel_tool_calls']),
        },
        "selected": selected if isinstance(selected, dict) else None,
        "is_gpt_56": bool(is_gpt_56),
        "replay_enabled": bool(replay_enabled),
        "summary_enabled": bool(summary_enabled),
        "supports_text_verbosity": bool(supports('responses_text_verbosity')),
        "supports_reasoning_mode": bool(supports('responses_reasoning_mode')),
        "supports_safety_identifier": bool(supports('responses_safety_identifier')),
        "multi_agent_enabled": bool(multi_agent_enabled),
        "normalized_gpt56_effort": normalized_gpt56_effort,
    })
    out: dict = env["out"]

    reverse: dict = tool_name_reverse(body)

    messages = body.get('messages') or []
    retired_lineage_state = 0
    if replay_enabled:
        from lib.llm.cache_affinity import (
            CACHE_AFFINITY_SCOPE_KEY, affinity_selects_cache_domain,
            cache_affinity_headers, cache_affinity_key)
        from lib.llm.responses_replay import retire_foreign_lineage_state
        affinity_key = cache_affinity_key(body)
        carriers = cache_affinity_headers(
            selected, protocol='responses', oauth='codex' if profile == 'codex' else '',
            key=affinity_key)
        lineage_scope = ''
        if any(affinity_selects_cache_domain(name) for name in carriers):
            lineage_scope = (body.get(CACHE_AFFINITY_SCOPE_KEY) or body.get('_conv_id')
                             or body.get('_task_id') or '')
        if lineage_scope:
            from copy import deepcopy
            messages = deepcopy(messages)
            retired_lineage_state = retire_foreign_lineage_state(messages, lineage_scope)

    from lib.llm_sanitize.lineage import ProjectionLineage
    lineage = ProjectionLineage(body, 'responses_projection')
    out['input'] = _messages_to_input(
        messages, reverse,
        wire_ids=wire_tool_call_ids(
            body.get('messages') or [],
            tool_call_id_contract(
                'responses', body.get('_admission_logical_model') or model)),
        replay_response_items=replay_enabled,
        allow_compaction=compaction_enabled,
        programmatic_tool_names=programmatic_names,
        custom_execute=custom_execute,
        lineage=lineage,
        default_image_detail=(
            'original' if (supports('responses_image_detail')
                           and str(body.get('_image_detail') or '').lower()
                           == 'original') else ''),
    )

    if cache_enabled:
        from lib.llm.cache_affinity import cache_affinity_key
        cache_key = cache_affinity_key(body) if cache_enabled else ''
        if cache_key:
            out['prompt_cache_key'] = cache_key

    tools = body.get('tools')
    if tools:
        out['tools'] = _convert_tools(tools, reverse)
        if custom_execute:
            out['tools'] = _custom_execute_tools(tools, out['tools'])
        if programmatic_enabled:
            out['tools'] = _enable_programmatic_tools(
                out['tools'], eligible=programmatic_names)

    if supports('responses_cache_breakpoints'):
        marked = _add_stable_prefix_breakpoint(out['input'])
        if breakpoint_mode == 'explicit' and marked:
            out['prompt_cache_options'] = {'mode': 'explicit'}
        elif breakpoint_mode == 'explicit':
            logger.warning('[Responses] explicit-only cache requested but no '
                           'stable text prefix was available; retaining '
                           'implicit mode for this request')
    choice = body.get('tool_choice')
    if choice:
        out['tool_choice'] = _convert_tool_choice(choice, reverse, custom_execute=custom_execute)

    report = conversion_report(
        body, 'responses', replay_reasoning=replay_enabled,
        replay_types=_REPLAY_RESPONSE_ITEM_TYPES | ({'compaction'} if compaction_enabled else set()))
    report.update(env["omitted_report"])
    if retired_lineage_state:
        report['foreign_lineage_reasoning_retired'] = retired_lineage_state
    if report:
        out['_conversion_report'] = report
    lineage.finish(out)
    return out, reverse


def _input_image_part(block: dict, default_image_detail: str) -> dict:
    return _rust_call("responses_out_input_image_part", {
        "block": block, "default_image_detail": default_image_detail,
    })


def _function_call_items(msg: dict, reverse: dict,
                         wire_ids: dict | None = None, *, custom_execute=False) -> list[dict]:
    res = _call_responses_out("responses_out_function_call_items", {
        "msg": msg,
        "reverse": dict(reverse),
        "wire_ids": dict(wire_ids or {}),
        "custom_execute": bool(custom_execute),
    })
    reverse.update(res["reverse"])
    return res["items"]


def _messages_to_input(messages: list, reverse: dict, *,
                       wire_ids: dict | None = None,
                       replay_response_items: bool = False,
                       allow_compaction: bool = False,
                       programmatic_tool_names: set[str] | None = None,
                       custom_execute: bool = False,
                       default_image_detail: str = '', lineage=None) -> list:
    items: list = []
    ptc_names = programmatic_tool_names or set()

    call_name_by_result_object: dict[int, str] = {}
    call_caller_by_result_object: dict[int, dict] = {}
    custom_call_objects = set()
    for message in messages:
        if not isinstance(message, dict) or message.get('role') != 'assistant':
            continue
        try:
            indices = custom_call_indices(message)
        except ReplayOrderError as error:
            raise ProtocolConversionError(error.code) from None
        if custom_execute:
            custom_call_objects.update(id(call) for index, call in enumerate(message.get('tool_calls') or ())
                                       if index in indices)
    custom_results = set()
    for tool_call, result in adjacent_tool_call_result_pairs(messages):
        if id(tool_call) in custom_call_objects:
            custom_results.add(id(result))
        function = tool_call.get('function') or {}
        name = (str(function.get('name') or '')
                if isinstance(function, dict) else '')
        if name:
            call_name_by_result_object[id(result)] = name
        caller = tool_call.get('caller')
        if isinstance(caller, dict):
            call_caller_by_result_object[id(result)] = dict(caller)

    program_output_bytes: dict[str, int] = {}

    compact_at = None
    if replay_response_items and allow_compaction:
        for index, msg in enumerate(messages):
            if any(item.get('type') == 'compaction'
                   for item in _response_items(msg, allow_compaction=True)):
                compact_at = index

    for index, msg in enumerate(messages):
        role = msg.get('role', '')
        content = msg.get('_anthropic_content_blocks') or msg.get('content')

        if (compact_at is not None and index < compact_at
                and role not in ('system', 'developer')):
            continue

        function_calls = (_function_call_items(msg, reverse, wire_ids, custom_execute=custom_execute)
                          if role == 'assistant' else [])
        if role == 'assistant' and (replay_response_items or custom_call_indices(msg)):
            try:
                native_order = ordered_replay(
                    msg, function_calls,
                    allowed_types=(_REPLAY_RESPONSE_ITEM_TYPES | (
                        {'compaction'} if allow_compaction else set())
                        if replay_response_items else set()),
                    omit_unencrypted_reasoning=not replay_response_items)
            except ReplayOrderError as error:
                raise ProtocolConversionError(error.code) from None
            if native_order is not None:
                items.extend(native_order)
                continue
            if replay_response_items:
                items.extend(_response_items(
                    msg, allow_compaction=allow_compaction))

        if role == 'tool':
            has_images = isinstance(content, list) and any(
                block.get('type') == 'image_url' for block in content)
            if has_images:
                output = [
                    _input_image_part(block, default_image_detail)
                    if block['type'] == 'image_url'
                    else {'type': 'input_text', 'text': block['text']}
                    for block in content
                ]
            else:
                output = (content if isinstance(content, str)
                          else json.dumps(content if content is not None else '',
                                          ensure_ascii=False))
            caller_present = 'caller' in msg
            caller = msg.get('caller')
            if not caller_present or caller is None:
                caller = call_caller_by_result_object.get(id(msg), caller)
            call_id = str(msg.get('tool_call_id') or '')
            call_id = (wire_ids or {}).get(call_id, call_id)
            tool_name = call_name_by_result_object.get(id(msg), '')
            is_program = (isinstance(caller, dict)
                          and caller.get('type') == 'program')
            if is_program and has_images:
                raise ProtocolConversionError('programmatic_image_output_unrepresentable')
            if not has_images and (is_program or tool_name in ptc_names):
                from lib.tools.programmatic import (
                    PROGRAMMATIC_MAX_OUTPUT_BYTES,
                    encode_programmatic_output,
                )
                max_bytes = None
                caller_id = ''
                if is_program:
                    caller_id = str(caller.get('caller_id') or '')
                    used = program_output_bytes.get(caller_id, 0)
                    max_bytes = max(0, PROGRAMMATIC_MAX_OUTPUT_BYTES - used)
                output, consumed, _truncated = encode_programmatic_output(
                    output, max_bytes=max_bytes)
                if is_program:
                    program_output_bytes[caller_id] = (
                        program_output_bytes.get(caller_id, 0) + consumed)
            tool_output = {
                'type': ('custom_tool_call_output' if id(msg) in custom_results
                         else 'function_call_output'),
                'call_id': call_id,
                'output': output,
            }
            if (isinstance(caller, dict)
                    and caller.get('type') != 'multi_agent'):
                tool_output['caller'] = dict(caller)
            elif (caller_present and caller is not None
                  and not isinstance(caller, dict)):
                tool_output['caller'] = caller
            items.append(tool_output)
            continue

        api_role = 'developer' if role == 'system' else role
        content_parts: list = []
        if isinstance(content, str) and content:
            part_type = 'output_text' if role == 'assistant' else 'input_text'
            content_parts.append({'type': part_type, 'text': content})
        elif isinstance(content, list):
            for block in content:
                if not isinstance(block, dict):
                    continue
                btype = block.get('type')
                if btype == 'text':
                    part_type = ('output_text' if role == 'assistant'
                                 else 'input_text')
                    content_parts.append(
                        {'type': part_type, 'text': block.get('text', '')})
                elif btype == 'image_url' and role == 'user':
                    content_parts.append(_input_image_part(block, default_image_detail))

        phase_messages = replay_phase_messages(msg)
        if phase_messages:
            items.extend(phase_messages)
        elif role != 'assistant' or content_parts:
            items.append({'type': 'message', 'role': api_role,
                          'content': content_parts})
            if lineage is not None:
                lineage.emit(index, msg.get('content'), content_parts,
                             message=len(items) - 1, region='input')

        items.extend(function_calls)
    return items


_RESPONSES_TOOL_KEY = ('responses-outbound', 'function-tool')


def _custom_execute_tools(source, converted):
    return _rust_call("responses_out_custom_execute_tools", {
        "source": list(source), "converted": list(converted),
    })


def _convert_tools(tools: list, reverse: dict) -> list:
    converted: list = []
    for tool in tools:
        if not isinstance(tool, dict):
            continue
        if tool.get('type') != 'function':
            converted.append(tool)
            continue
        func = tool.get('function') or {}
        name = _truncate_name(func.get('name', ''), reverse)
        settled = is_settled(tool)
        cached = memo_get(tool, _RESPONSES_TOOL_KEY) if settled else None
        if cached is not None and cached[0] == name:
            converted.append(cached[1])
            continue
        t: dict = {'type': 'function', 'name': name}
        if func.get('description'):
            t['description'] = func['description']
        if 'parameters' in func:
            t['parameters'] = func['parameters']
        t['strict'] = func.get('strict', False)
        if settled:
            t = settle(t)
            memo_put(tool, _RESPONSES_TOOL_KEY, (name, t))
        converted.append(t)
    return converted


def _convert_tool_choice(choice, reverse: dict, *, custom_execute=False):
    res = _call_responses_out("responses_out_convert_tool_choice", {
        "choice": choice, "reverse": dict(reverse),
        "custom_execute": bool(custom_execute),
    })
    reverse.update(res["reverse"])
    return res["choice"]
