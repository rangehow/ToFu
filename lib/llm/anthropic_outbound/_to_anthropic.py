# HOT_PATH
"""Outbound direction: OpenAI Chat Completions body → Anthropic Messages body (Rust-backed)."""

from itertools import islice
from typing import NamedTuple

from lib.conversation_sync.settled_rows import (
    is_settled, settled_prefix, settled_run_length, store_settled_prefix,
)
from lib.llm._rust_bridge import RustRpcError, call as _rust_call
from lib.llm.conversion import (
    ProtocolConversionError, REPORT_COUNT_LIMIT, checked_conversion,
    message_losses, object_arguments, reasoning_omitted, stop_sequences,
    validate_request,
)
from lib.llm.route_features import body_route_profile
from lib.llm.tool_call_ids import rejects_an_id, tool_call_id_contract, wire_tool_call_ids
from lib.log import get_logger
from lib.model_info import model_requires_reasoning_content_replay

logger = get_logger(__name__)


def _log_mime_warnings(warnings):
    for old_mime, new_mime in warnings or ():
        logger.warning(
            '[AnthropicOut] Reconciled image media type %r → %r at the '
            'Anthropic boundary (bytes sniffed as %s)',
            old_mime, new_mime, new_mime)


def _call_anthropic_out(op, payload):
    try:
        return _rust_call(op, payload)
    except RustRpcError as exc:
        if exc.error_type == 'ProtocolConversionError':
            raise ProtocolConversionError(exc.code or exc.message) from None
        raise


def _media_type_and_data(url: str):
    if not isinstance(url, str):
        return None
    res = _rust_call("anthropic_out_media_type_and_data", {"url": url})
    if res is None:
        return None
    if res.get("reconciled_from"):
        _log_mime_warnings([(res["reconciled_from"], res["media_type"])])
    return res["media_type"], res["data"]


def _image_block(image_url: dict) -> dict:
    res = _rust_call("anthropic_out_image_block", {"image_url": image_url or {}})
    _log_mime_warnings(res.get("warnings"))
    return res["block"]


def _block_cache_control(content):
    if not isinstance(content, list):
        return None
    return _rust_call("anthropic_out_block_cache_control", {"content": content})


def _strip_cc(blocks) -> list:
    if not blocks:
        return []
    return _rust_call("anthropic_out_strip_cc", {"blocks": list(blocks)})


def _convert_content_blocks(content) -> list:
    res = _rust_call("anthropic_out_convert_content_blocks", {"content": content})
    _log_mime_warnings(res.get("warnings"))
    return res["blocks"]


def _convert_tools(tools) -> list:
    from lib.conversation_sync.settled_rows import is_settled, memo_get, memo_put
    out = []
    for tool in tools or []:
        if is_settled(tool):
            converted = memo_get(tool, _ANTHROPIC_TOOL_KEY)
            if converted is None:
                converted = memo_put(tool, _ANTHROPIC_TOOL_KEY, _converted_tool(tool))
            if converted is not _NOT_A_FUNCTION:
                out.append(converted)
            continue
        converted = _converted_tool(tool)
        if converted is not _NOT_A_FUNCTION:
            out.append(converted)
    return out


_ANTHROPIC_TOOL_KEY = ('anthropic-outbound', 'tool')
_NOT_A_FUNCTION = ('not-a-function-tool',)


def _converted_tool(tool):
    from lib.conversation_sync.settled_rows import is_settled, settle
    res = _rust_call("anthropic_out_converted_tool", {"tool": tool})
    if not res["ok"]:
        return _NOT_A_FUNCTION
    at = res["tool"]
    return settle(at) if is_settled(tool) else at


def _key_sorted_copy(value):
    return _rust_call("anthropic_out_key_sorted_copy", {"value": value})


def _assistant_blocks(msg: dict, *, replay_unsigned_reasoning=False,
                      wire_ids=None, tool_input=object_arguments) -> list:
    wire_ids = wire_ids or {}
    tool_calls = msg.get('tool_calls') or []
    parsed_inputs = None
    if tool_calls:
        _opaque = msg.get('_anthropic_content_blocks')
        if isinstance(_opaque, list) and _opaque:
            canonical_call_ids = {
                tc.get('id') for tc in tool_calls if isinstance(tc, dict)}
            replayed_call_ids = {
                b.get('id') for b in _opaque
                if isinstance(b, dict)
                and (b.get('type') == 'server_tool_use'
                     or (b.get('type') == 'tool_use'
                         and b.get('id') in canonical_call_ids))}
            parsed_inputs = [
                None if (not isinstance(tc, dict) or tc.get('id') in replayed_call_ids)
                else tool_input((tc.get('function') or {}).get('arguments', '{}'))
                for tc in tool_calls
            ]
        else:
            parsed_inputs = [
                tool_input((tc.get('function') or {}).get('arguments', '{}'))
                if isinstance(tc, dict) else None
                for tc in tool_calls
            ]
    res = _call_anthropic_out("anthropic_out_assistant_blocks", {
        "msg": msg,
        "replay_unsigned_reasoning": bool(replay_unsigned_reasoning),
        "wire_ids": dict(wire_ids),
        "parsed_inputs": parsed_inputs,
    })
    if res.get("omitted_native_count"):
        logger.warning(
            '[anthropic_outbound] Omitted %d native tool_use block(s) '
            'with no paired canonical call', res["omitted_native_count"])
    _log_mime_warnings(res.get("warnings"))
    blocks = res["blocks"]
    if parsed_inputs:
        new_inputs = [inp for inp in parsed_inputs if inp is not None]
        if new_inputs and len(blocks) >= len(new_inputs):
            for block, orig_input in zip(blocks[-len(new_inputs):], new_inputs):
                if isinstance(block, dict) and block.get('type') == 'tool_use':
                    block['input'] = orig_input
    return blocks


class _ToolBatch(list):
    """Consecutive tool_result blocks that become one Anthropic user turn."""


_SYSTEM_BLOCKS_KEY = ('anthropic-outbound', 'system-blocks')
_TOOL_RESULT_KEY = ('anthropic-outbound', 'tool-result')
_ASSISTANT_KEY = ('anthropic-outbound', 'assistant')
_USER_KEY = ('anthropic-outbound', 'user')
_TOOL_BATCH_KEY = ('anthropic-outbound', 'tool-batch')
_CALL_IDS_KEY = ('anthropic-outbound', 'call-ids')


def _memoized(row, key, convert, *args):
    from lib.conversation_sync.settled_rows import memo_get, memo_put, settle
    held = memo_get(row, key)
    if held is None:
        held = memo_put(row, key, settle(convert(row, *args)))
    return held


def _row_call_ids(msg):
    from lib.llm.tool_call_ids import correlation_ids
    from lib.conversation_sync.settled_rows import is_settled, memo_get, memo_put
    if not is_settled(msg):
        return tuple(correlation_ids(msg))
    held = memo_get(msg, _CALL_IDS_KEY)
    if held is None:
        held = memo_put(msg, _CALL_IDS_KEY, tuple(correlation_ids(msg)))
    return held


def _content_blocks(msg):
    return _convert_content_blocks(msg.get('content') or '')


def _tool_result_block(msg, wire_id):
    res = _rust_call("anthropic_out_tool_result_block", {
        "msg": msg, "wire_id": wire_id,
    })
    _log_mime_warnings(res.get("warnings"))
    return res["block"]


def _tool_batch_message(blocks):
    from lib.conversation_sync.settled_rows import is_settled, rows_memo, settle
    if all(map(is_settled, blocks)):
        return rows_memo(blocks, _TOOL_BATCH_KEY,
                         lambda: settle({'role': 'user', 'content': list(blocks)}))
    return {'role': 'user', 'content': list(blocks)}


def _assistant_message(msg, replay_unsigned_reasoning, wire_ids, tool_input):
    blocks = _assistant_blocks(
        msg, replay_unsigned_reasoning=replay_unsigned_reasoning,
        wire_ids=wire_ids, tool_input=tool_input)
    if not blocks:
        logger.warning('[AnthropicOut] Ghost assistant reached the '
                       'boundary with no blocks — emitting placeholder '
                       '(upstream healer bypassed)')
        blocks = [{'type': 'text', 'text': '[empty response]'}]
    return {'role': 'assistant', 'content': blocks}


def _user_message(msg):
    blocks = _convert_content_blocks(msg.get('content') or '')
    if not blocks:
        logger.warning('[AnthropicOut] User message reached the '
                       'boundary with no content — emitting placeholder '
                       '(upstream healer bypassed)')
        blocks = [{'type': 'text', 'text': '[empty message]'}]
    return {'role': 'user', 'content': blocks}


_ANTHROPIC_PREFIX_KEY = ('anthropic-outbound', 'prefix')


class _PrefixState(NamedTuple):
    system_length: int
    message_length: int
    open_batch: tuple | None
    emitted: tuple | None
    omitted: int
    losses: tuple
    rejects: bool


def _emit_held_row(lineage, index, msg, state, system_blocks, messages):
    emitted = state.emitted
    if emitted is None:
        return
    if emitted[0] == 'system':
        _kind, offset, length = emitted
        lineage.emit(index, msg.get('content'), system_blocks[offset:offset + length],
                     region='system', part_offset=offset)
    else:
        lineage.emit(index, msg.get('content'), messages[emitted[1]]['content'],
                     message=emitted[1])


def _resumed_report(source_messages, start, resumed, replay_unsigned_reasoning):
    omitted = resumed.omitted if resumed else 0
    losses = dict(resumed.losses) if resumed else {}
    omitted_by_row = []
    for msg in islice(source_messages, start, None):
        if reasoning_omitted(msg, 'anthropic',
                             replay_unsigned_reasoning=replay_unsigned_reasoning):
            omitted = min(omitted + 1, REPORT_COUNT_LIMIT)
        omitted_by_row.append(omitted)
    losses_by_row = []
    held_losses = tuple(losses.items())
    for msg in islice(source_messages, start, None):
        codes = message_losses(msg, 'anthropic')
        for code in codes:
            losses[code] = min(losses.get(code, 0) + 1, REPORT_COUNT_LIMIT)
        if codes:
            held_losses = tuple(losses.items())
        losses_by_row.append(held_losses)
    report = {'optional_reasoning_omitted': omitted} if omitted else {}
    report.update(losses)
    return report, omitted_by_row, losses_by_row


def openai_body_to_anthropic_checked(body: dict):
    return checked_conversion(_convert_body_to_anthropic, body)


def openai_body_to_anthropic(body: dict) -> dict:
    return openai_body_to_anthropic_checked(body).require_payload()


_ENVELOPE_KEYS = (
    'model', 'max_tokens', 'stream', 'temperature', 'top_p', 'top_k',
    'stop_sequences', 'thinking', 'tool_choice', 'parallel_tool_calls',
    'output_config', 'response_format', 'effort', 'reasoning_effort',
)


def _convert_body_to_anthropic(body: dict) -> dict:
    prefix, start = settled_prefix(body.get('messages'), _ANTHROPIC_PREFIX_KEY)
    validate_request(body, 'anthropic', validated_messages=start)
    replay_unsigned_reasoning = model_requires_reasoning_content_replay(
        body.get('_admission_logical_model') or body.get('model') or '',
        inference_profile=body_route_profile(body))

    stops = stop_sequences(body)
    envelope_input = {k: body[k] for k in _ENVELOPE_KEYS if k in body}
    out = _call_anthropic_out("anthropic_out_build_envelope", {
        "body": envelope_input, "stops": stops,
    })

    tools = _convert_tools(body.get('tools'))
    if tools:
        out['tools'] = tools

    contract = tool_call_id_contract(
        'anthropic', body.get('_admission_logical_model') or body.get('model') or '')
    source_messages = body.get('messages', [])
    settings = (replay_unsigned_reasoning, contract)
    if prefix is not None and (prefix.settings != settings
                               or prefix.states[start - 1].rejects):
        start = 0
    wire_ids = wire_tool_call_ids(source_messages, contract, accepted_prefix=start)
    from lib.llm.anthropic_outbound._tool_inputs import tool_inputs_for_body
    tool_inputs = tool_inputs_for_body(body)
    from lib.llm_sanitize.lineage import ProjectionLineage
    lineage = ProjectionLineage(body, 'anthropic_projection')
    if start:
        resumed = prefix.states[start - 1]
        held_system, held_messages = prefix.payload
        system_blocks = list(held_system[:resumed.system_length])
        messages = list(held_messages[:resumed.message_length])
        if resumed.open_batch is not None:
            messages.append(_ToolBatch(resumed.open_batch))
        for index in [index for index in lineage.by_message if index < start]:
            _emit_held_row(lineage, index, source_messages[index],
                           prefix.states[index], system_blocks, messages)
    else:
        system_blocks = []
        messages = []
    final_from = len(messages) - (start and prefix.states[start - 1].open_batch is not None)
    run = settled_run_length(source_messages, start)
    row_states = []
    for index in range(start, len(source_messages)):
        msg = source_messages[index]
        role = msg.get('role')
        settled = is_settled(msg)
        emitted = None
        if role in ('system', 'developer'):
            blocks = (_memoized(msg, (_SYSTEM_BLOCKS_KEY,), _content_blocks)
                      if settled else _content_blocks(msg))
            lineage.emit(index, msg.get('content'), blocks,
                         region='system', part_offset=len(system_blocks))
            emitted = ('system', len(system_blocks), len(blocks))
            system_blocks.extend(blocks)
        elif role == 'tool':
            wire_id = wire_ids.get(msg.get('tool_call_id', ''),
                                   msg.get('tool_call_id', ''))
            block = (_memoized(msg, (_TOOL_RESULT_KEY, wire_id),
                               _tool_result_block, wire_id)
                     if settled else _tool_result_block(msg, wire_id))
            if messages and type(messages[-1]) is _ToolBatch:
                messages[-1].append(block)
            else:
                messages.append(_ToolBatch((block,)))
        elif role == 'assistant':
            local_ids = (tuple((key, wire_ids[key]) for key in _row_call_ids(msg)
                               if key in wire_ids) if wire_ids else ())
            message = (_memoized(msg, (_ASSISTANT_KEY, replay_unsigned_reasoning, local_ids),
                                 _assistant_message, replay_unsigned_reasoning,
                                 wire_ids, object_arguments)
                       if settled else _assistant_message(
                           msg, replay_unsigned_reasoning, wire_ids,
                           tool_inputs or object_arguments))
            messages.append(message)
            lineage.emit(index, msg.get('content'), message['content'],
                         message=len(messages) - 1)
            emitted = ('message', len(messages) - 1)
        elif role == 'user':
            message = (_memoized(msg, (_USER_KEY,), _user_message)
                       if settled else _user_message(msg))
            messages.append(message)
            lineage.emit(index, msg.get('content'), message['content'],
                         message=len(messages) - 1)
            emitted = ('message', len(messages) - 1)
        if index < run:
            open_batch = (tuple(messages[-1]) if messages
                          and type(messages[-1]) is _ToolBatch else None)
            row_states.append((len(system_blocks),
                               len(messages) - (open_batch is not None),
                               open_batch, emitted))
    messages[final_from:] = [
        _tool_batch_message(entry) if type(entry) is _ToolBatch else entry
        for entry in messages[final_from:]]

    if system_blocks:
        if len(system_blocks) == 1 and not system_blocks[0].get('cache_control'):
            out['system'] = system_blocks[0].get('text', '')
        else:
            out['system'] = system_blocks
    resumed = prefix.states[start - 1] if start else None
    report, omitted_by_row, losses_by_row = _resumed_report(
        source_messages, start, resumed, replay_unsigned_reasoning)
    if report:
        out['_conversion_report'] = report
    if run > start:
        rejects = resumed.rejects if resumed else False
        states = list(prefix.states[:start]) if start else []
        for offset, (system_length, message_length, open_batch, emitted) in enumerate(row_states):
            index = start + offset
            rejects = rejects or rejects_an_id(source_messages[index], contract)
            states.append(_PrefixState(system_length, message_length, open_batch, emitted,
                                       omitted_by_row[offset], losses_by_row[offset], rejects))
        store_settled_prefix(source_messages, _ANTHROPIC_PREFIX_KEY, tuple(states),
                             settings=settings,
                             payload=(tuple(system_blocks), tuple(messages)))
    out['messages'] = messages
    lineage.finish(out)
    if tool_inputs is not None:
        tool_inputs.publish()
    return out
