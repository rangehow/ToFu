"""lib/llm/responses_outbound/_to_responses.py — Chat Completions → Responses API (Rust-backed)."""

from __future__ import annotations

from lib.conversation_sync.settled_rows import is_settled, memo_get, memo_put, settle
from lib.llm._rust_bridge import RustRpcError, call as _rust_call
from lib.llm.conversion import (
    ProtocolConversionError, checked_conversion, conversion_report,
    stop_sequences, tool_name_reverse, validate_request,
)
from lib.llm.tool_call_ids import tool_call_id_contract, wire_tool_call_ids
from lib.log import get_logger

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
    from lib.llm.route_features import body_route_profile
    selected = body_route_profile(body)
    # One pure-Rust decision owns every route/profile feature gate, matching
    # the per-feature legacy defaults this conversion used to enumerate.
    gates = _call_responses_out("responses_out_feature_gates", {
        "body": body,
        "profile": profile,
        "is_gpt_56": bool(is_gpt_56),
        "selected": selected if isinstance(selected, dict) else None,
    })
    replay_enabled = bool(gates["replay_enabled"])
    custom_execute = bool(gates["custom_execute"])
    summary_enabled = bool(gates["summary_enabled"])
    cache_enabled = bool(gates["cache_enabled"])
    compaction_enabled = bool(gates["compaction_enabled"])
    breakpoint_mode = str(gates["breakpoint_mode"] or 'implicit')
    programmatic_enabled = bool(gates["programmatic_enabled"])
    multi_agent_enabled = bool(gates["multi_agent_enabled"])
    default_image_detail = str(gates["default_image_detail"] or '')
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
        "supports_text_verbosity": bool(gates["supports_text_verbosity"]),
        "supports_reasoning_mode": bool(gates["supports_reasoning_mode"]),
        "supports_safety_identifier": bool(gates["supports_safety_identifier"]),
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
        default_image_detail=default_image_detail,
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

    if gates["supports_cache_breakpoints"]:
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


def _messages_to_input(messages: list, reverse: dict, *,
                       wire_ids: dict | None = None,
                       replay_response_items: bool = False,
                       allow_compaction: bool = False,
                       programmatic_tool_names: set[str] | None = None,
                       custom_execute: bool = False,
                       default_image_detail: str = '', lineage=None) -> list:
    """Project chat history onto Responses ``input`` items (pure Rust).

    Occurrence-safe tool pairing, replay ordering, programmatic output
    encoding, image/detail projection and compaction elision are owned by
    ``responses_out_messages_to_input``. Python replays only the bounded
    lineage emissions into the projection owner.
    """
    result = _call_responses_out("responses_out_messages_to_input", {
        "messages": messages,
        "reverse": dict(reverse),
        "wire_ids": dict(wire_ids or {}),
        "replay_response_items": bool(replay_response_items),
        "allow_compaction": bool(allow_compaction),
        "programmatic_tool_names": sorted(programmatic_tool_names or ()),
        "custom_execute": bool(custom_execute),
        "default_image_detail": default_image_detail,
    })
    reverse.update(result["reverse"])
    if lineage is not None:
        for emit in result.get("lineage_emits") or ():
            index = int(emit["source_index"])
            source = messages[index] if index < len(messages) else None
            lineage.emit(
                index,
                source.get('content') if isinstance(source, dict) else None,
                emit["content_parts"],
                message=int(emit["item_index"]),
                region='input',
            )
    return result["items"]


def _custom_execute_tools(source, converted):
    return _rust_call("responses_out_custom_execute_tools", {
        "source": list(source), "converted": list(converted),
    })


_RESPONSES_TOOL_KEY = ('responses-outbound', 'function-tool')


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
