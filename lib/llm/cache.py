# HOT_PATH
"""Anthropic prompt caching — cache breakpoint annotation (Rust-backed)."""

import os

from lib.llm._rust_bridge import call as _rust_call
from lib.log import get_logger
from lib.model_info import is_claude

logger = get_logger(__name__)

# In-memory cache-fix generation stamp (deploy self-report).
CACHE_FIX_GEN = 10

_CACHE_MARKERS_HELP = ('glm-5', 'qwen', 'deepseek')
_MAX_CACHE_BP = 4
_TAIL_RESERVED_BP = 1
_TOOL_RESERVED_BP = 1
_MID_RESERVED_BP = 1
_MID_LOOKBACK = 20
_MID_STEP = 8
_MID_TRAIL = 4
_MID_MODE_VALID = ('current', 'drop', 'smooth', 'cascade')
_MID_MODE_IMPLEMENTED = ('current', 'drop')


def _mid_placement_mode() -> str:
    raw = (os.environ.get('TOFU_CACHE_MID_MODE', 'drop') or 'drop')
    return _rust_call("cache_mid_placement_mode", {"raw_env": raw})


def _is_prefill_converted(msg) -> bool:
    if not isinstance(msg, dict) or msg.get('role') != 'user':
        return False
    from lib.llm.body._model_tweaks import CLAUDE_PREFILL_SENTINEL
    return bool(_rust_call("cache_is_prefill_converted", {
        "msg": msg, "sentinel": CLAUDE_PREFILL_SENTINEL,
    }))


def _gateway_honors_cache_markers(model: str, *, inference_profile=None,
                                  protocol: str = 'openai') -> bool:
    return bool(_rust_call("cache_gateway_honors_markers", {
        "model": model or '',
        "model_is_claude": bool(is_claude(model)),
        "inference_profile": inference_profile if isinstance(inference_profile, dict) else None,
        "protocol": protocol,
        "nonclaude_env": os.environ.get('TOFU_CACHE_MARKERS_NONCLAUDE', '1'),
    }))


def _msg_meta(msg, prefill_sentinel: str) -> dict:
    role = msg.get('role') or ''
    has_content_key = 'content' in msg
    content = msg.get('content')
    content_is_none = content is None
    content_is_str = isinstance(content, str)
    str_non_empty = content_is_str and bool(content)
    str_non_ws = content_is_str and bool(content.strip())
    content_is_list = isinstance(content, list)
    list_non_empty = content_is_list and bool(content)
    list_has_cc = False
    list_text_indices = []
    list_last_is_dict = False
    if list_non_empty:
        list_last_is_dict = isinstance(content[-1], dict)
        for j, blk in enumerate(content):
            if isinstance(blk, dict):
                if 'cache_control' in blk:
                    list_has_cc = True
                if blk.get('type') == 'text':
                    list_text_indices.append(j)
    is_prefill = False
    if role == 'user':
        if content_is_str:
            is_prefill = content.startswith(prefill_sentinel)
        elif list_non_empty and isinstance(content[0], dict):
            is_prefill = (content[0].get('text', '') or '').startswith(prefill_sentinel)
    return {
        "role": role,
        "has_content_key": has_content_key,
        "content_is_none": content_is_none,
        "content_is_str": content_is_str,
        "str_non_empty": str_non_empty,
        "str_non_ws": str_non_ws,
        "content_is_list": content_is_list,
        "list_non_empty": list_non_empty,
        "list_has_cc": list_has_cc,
        "list_text_indices": list_text_indices,
        "list_last_is_dict": list_last_is_dict,
        "has_tool_calls": bool(msg.get('tool_calls')),
        "is_prefill": is_prefill,
    }


def _tool_meta(tool) -> dict:
    if not isinstance(tool, dict):
        return {"is_dict": False, "has_fn_dict": False, "fn_truthy": False, "fn_has_cc": False}
    fn = tool.get('function')
    has_fn_dict = isinstance(fn, dict)
    return {
        "is_dict": True,
        "has_fn_dict": has_fn_dict,
        "fn_truthy": bool(fn),
        "fn_has_cc": has_fn_dict and ('cache_control' in fn),
    }


def add_cache_breakpoints(body, log_prefix='', *, api_protocol='anthropic'):
    """Add Anthropic-style ephemeral cache breakpoints with mixed TTL."""
    model = body.get('model', '')
    from lib.llm.route_features import body_route_profile
    if not _gateway_honors_cache_markers(
            model, inference_profile=body_route_profile(body),
            protocol=api_protocol):
        return

    _task_id = body.get('_task_id', '')
    if _task_id:
        from lib.tasks_pkg.cache_tracking._ttl import latch_extended_ttl
        use_extended_ttl = latch_extended_ttl(_task_id)
    else:
        import lib as _lib
        use_extended_ttl = getattr(_lib, 'CACHE_EXTENDED_TTL', False)

    if not is_claude(model):
        use_extended_ttl = False

    if use_extended_ttl:
        _cc_stable = {'type': 'ephemeral', 'ttl': '1h'}
        _cc_tail = {'type': 'ephemeral'}
    else:
        _cc_stable = {'type': 'ephemeral'}
        _cc_tail = {'type': 'ephemeral'}

    messages = list(body.get('messages', []))
    tools = body.get('tools')
    if isinstance(tools, list):
        tools = list(tools)

    from lib.llm.body._model_tweaks import CLAUDE_PREFILL_SENTINEL
    plan = _rust_call("cache_plan_breakpoints", {
        "msgs": [_msg_meta(m, CLAUDE_PREFILL_SENTINEL) for m in messages],
        "tools": [_tool_meta(t) for t in tools] if tools else [],
        "api_protocol": api_protocol,
        "mid_mode_raw": os.environ.get('TOFU_CACHE_MID_MODE', 'drop') or 'drop',
    })

    for i in plan["strip_msg_indices"]:
        msg = messages[i]
        content = msg.get('content')
        messages[i] = _rewritten(msg, ('strip-markers',), lambda msg=msg, content=content: {
            **msg, 'content': [
                {k: v for k, v in block.items() if k != 'cache_control'}
                if isinstance(block, dict) and 'cache_control' in block
                else block
                for block in content]})

    if tools:
        for t_idx in plan["strip_tool_indices"]:
            tool = tools[t_idx]
            fn = tool.get('function')
            tools[t_idx] = {**tool,
                            'function': {k: v for k, v in fn.items() if k != 'cache_control'}}

    for i in plan["omit_content_indices"]:
        msg = messages[i]
        messages[i] = _rewritten(msg, ('omit-content',), lambda msg=msg: {
            k: v for k, v in msg.items() if k != 'content'})

    for i in plan["wrap_indices"]:
        msg = messages[i]
        messages[i] = _rewritten(msg, ('wrap',), _wrapped, msg)

    for op in plan["mark_ops"]:
        idx = op["index"]
        msg = messages[idx]
        marker = _cc_stable if op["stable"] else _cc_tail
        kind = op["kind"]
        if kind == "mark-text":
            messages[idx] = _rewritten(
                msg, ('mark-text', _marker_key(marker)), _marked_text, msg, marker)
        elif kind == "mark-blocks":
            chosen = op["chosen"]
            messages[idx] = _rewritten(
                msg, ('mark-blocks', tuple(chosen), _marker_key(marker)),
                _marked_blocks, msg, chosen, marker)
        elif kind == "mark-last":
            messages[idx] = _rewritten(
                msg, ('mark-last', _marker_key(marker)), _marked_last, msg, marker)

    if plan["mark_last_tool"] and tools:
        fn = tools[-1].get('function')
        if fn:
            tools[-1] = _cache_marked_tool(tools[-1], fn, _cc_stable)

    if plan["mid_not_placed_idx"] is not None and log_prefix:
        logger.debug('%s Cache: mid-history anchor not placed '
                     '(no markable msg near trail index %d)',
                     log_prefix, plan["mid_not_placed_idx"])
    if plan["bp4_not_placed"] and log_prefix:
        logger.debug('%s Cache: BP4 tail breakpoint could not be placed '
                     '(no message with content near tail)', log_prefix)

    if 'messages' in body:
        body['messages'] = messages
    if isinstance(tools, list):
        body['tools'] = tools

    bp = plan["bp"]
    if bp > 0 and log_prefix:
        _ttl_info = ' (mixed TTL: BP1-3=1h, BP4=5m)' if use_extended_ttl else ''
        logger.debug('%s Cache: %d breakpoint(s)%s', log_prefix, bp, _ttl_info)


def _rewritten(msg, key, build, *args):
    from lib.conversation_sync.settled_rows import is_settled, memo_get, memo_put, settle
    if not is_settled(msg):
        return build(*args)
    key = ('cache-breakpoints',) + key
    held = memo_get(msg, key)
    if held is None:
        held = memo_put(msg, key, settle(build(*args)))
    return held


def _marker_key(marker):
    return tuple(sorted(marker.items()))


def _wrapped(msg):
    return {**msg, 'content': [{'type': 'text', 'text': msg['content']}]}


def _marked_text(msg, marker):
    return {**msg, 'content': [
        {'type': 'text', 'text': msg['content'], 'cache_control': dict(marker)}]}


def _marked_last(msg, marker):
    content = msg['content']
    return {**msg, 'content': [
        *content[:-1], {**content[-1], 'cache_control': dict(marker)}]}


def _marked_blocks(msg, chosen, marker):
    content = list(msg['content'])
    for index in chosen:
        content[index] = {**content[index], 'cache_control': dict(marker)}
    return {**msg, 'content': content}


def _cache_marked_tool(tool, function, marker):
    from lib.conversation_sync.settled_rows import is_settled, memo_get, memo_put, settle
    marked = {**tool, 'function': {**function, 'cache_control': dict(marker)}}
    if not is_settled(tool):
        return marked
    key = ('cache-marked-tool', tuple(sorted(marker.items())))
    held = memo_get(tool, key)
    if held is None:
        held = memo_put(tool, key, settle(marked))
    return held
