"""lib/feishu/pipeline.py — Unified LLM task pipeline for Feishu (Rust-backed planning)."""

import time

from lib.error_envelope import _rust_bridge as _bridge
from lib.feishu.authority import authorized_project
from lib.feishu.conversation import (
    append_message, get_conv_id, get_history, get_mode, get_model, persist_exchange,
)
from lib.feishu.user_state import MAX_FEISHU_HISTORY_MESSAGE_CHARS
from lib.log import get_logger

logger = get_logger(__name__)
__all__ = ['exec_project_tool', 'run_task_pipeline']


def exec_project_tool(sender, fn_name: str, fn_args: dict) -> str:
    """Run a read-only project tool inside the sender's authorized project."""
    base_path = authorized_project(sender)
    scope = _bridge.call('fs_pipeline_tool_scope', {'open_id': sender.open_id, 'base_path': base_path})
    if not scope['ok']:
        return str(scope['no_project_reply'])
    from lib.project_mod.abs_path_guard import reset_restricted, set_restricted
    from lib.project_mod.config import build_root_policy, execution_root_scope
    from lib.project_mod.tools import execute_tool
    token = set_restricted(True)
    try:
        with execution_root_scope(scope['scope_key'], build_root_policy(base_path)):
            result = execute_tool(fn_name, fn_args, base_path, conv_id=scope['scope_key'])
        if isinstance(result, tuple):
            result = result[0] if result else ''
        return str(result) if result else str(scope['empty_result'])
    except Exception as exc:
        logger.warning('[FeishuBot] project tool %s execution failed: %s', fn_name, exc, exc_info=True)
        return str(scope['error_reply'])
    finally:
        reset_restricted(token)


def run_task_pipeline(sender, text: str, send_progress_fn=None, *, source_message_id: str = '') -> str:
    """Run the full LLM task pipeline for a Feishu message."""
    check = _bridge.call('fs_pipeline_validate_input', {'text': text, 'max_chars': MAX_FEISHU_HISTORY_MESSAGE_CHARS}, sanitize=True)
    if not check['ok']:
        return str(check['reply'])

    uid = sender.open_id
    append_message(uid, 'user', text)
    history, model, mode, conv_id = get_history(uid), get_model(uid), get_mode(uid), get_conv_id(uid)
    project_path = authorized_project(sender) if mode == 'tool' else None
    prep = _bridge.call('fs_pipeline_prepare_run', {
        'text': text, 'history': history, 'model': model, 'conv_id': conv_id,
        'source_message_id': source_message_id, 'project_path': project_path,
        'now_ms': int(time.time() * 1000),
    }, sanitize=True)

    from lib.tasks_pkg.sync_run import run_task_sync
    raw = run_task_sync(
        prep['config'], user_id=sender.owner_user_id,
        progress_fn=send_progress_fn, execution_profile=sender.execution_profile,
    )
    raw_str = '' if not raw else (raw if isinstance(raw, str) else str(raw))
    fin = _bridge.call('fs_pipeline_finalize_run', {
        'raw_result': raw_str, 'model': model, 'open_id': uid, 'now_ms': int(time.time() * 1000),
    })
    response_text = str(fin['response_text'])
    append_message(uid, 'assistant', response_text)
    try:
        persist_exchange(sender, prep['user_web_msg'], fin['assistant_web_msg'])
    except Exception:
        logger.warning('[FeishuBot] Canonical exchange persistence failed for %s', fin['open_id_short12'], exc_info=True)
    return response_text
