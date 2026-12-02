"""Accepted-checklist visibility and loss recovery, without changing todo state (Rust-backed)."""
from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.context_composer._models import ComposeRequest, ContextBlock
from lib.tasks_pkg.context_composer.registry import context_block
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call
from lib.tools.todo import render_todo_snapshot, todo_state_from_task

logger = get_logger(__name__)

CHECKLIST_HEADING = '## Active Task Checklist'
_TODO_TOOL_NAMES = frozenset(('todo_write', 'todo_list'))
_BOARD_TOOL_NAME = 'update_task_progress'
_GATEWAY_TOOL_NAMES = frozenset(('execute', 'execute_tools', 'multi_tool_use.parallel'))


def checklist_context_block(content: str) -> ContextBlock:
    return context_block('active_checklist', content)


def _message_text(message: dict) -> str:
    content = message.get('content')
    if isinstance(content, str):
        return content
    return '\n'.join(
        block['text'] for block in content or []
        if isinstance(block, dict) and isinstance(block.get('text'), str)
    ) if isinstance(content, list) else ''


def _snapshot_body(state: dict) -> str:
    rendered = render_todo_snapshot(
        state, explanation_label='Progress explanation from the accepted todo update')
    return str(_rust_call('context.checklist_snapshot_body', {'rendered_snapshot': rendered}))


def _is_checklist_carrier(message: dict) -> bool:
    return (message.get('role') == 'user'
            and message.get('_contextComposer') is True
            and any(isinstance(block, dict) and block.get('id') == 'active_checklist'
                    for block in message.get('_contextBlocks') or []))


def _accepted_result(text: str, state: dict) -> bool:
    if not isinstance(text, str):
        return False
    return bool(_rust_call('context.checklist_accepted_result', {
        'text': text,
        'rendered_snapshot': render_todo_snapshot(state),
    }))


def _board_result_visible(text: str, state: dict) -> bool:
    if not isinstance(text, str):
        return False
    return bool(_rust_call('context.checklist_board_result_visible', {
        'text': text,
        'rendered_snapshot': render_todo_snapshot(state),
    }))


def _gateway_result_visible(text: str, state: dict) -> bool | None:
    if not isinstance(text, str):
        return None
    return _rust_call('context.checklist_gateway_result_visible', {
        'text': text,
        'rendered_snapshot': render_todo_snapshot(state),
    })


def _complete_carrier(message: dict, state: dict) -> bool:
    return bool(_rust_call('context.checklist_complete_carrier', {
        'message': message,
        'snapshot_body': _snapshot_body(state),
    }))


def _evidence_memo_scope(messages: list[dict], state: dict, task: dict) -> tuple | None:
    try:
        from lib.tasks_pkg.context_composer import _round_num
        round_num = _round_num(task)
    except Exception as error:
        logger.debug('checklist evidence memo scope unavailable: %s', error)
        return None
    reference = state.get('boardRef')
    state_key = (
        (state['version'], state['update_count'], reference['bindingRevision'], reference['revision'])
        if reference else (
            state['version'], state['update_count'], state['explanation'],
            tuple((item['content'], item['status']) for item in state['todos']),
        )
    )
    return (round_num, id(messages), state_key)


def _receipt_visible(message: dict, state: dict, kind: str,
                     cached: dict, retained: dict | None) -> bool:
    text = message.get('content')
    if not isinstance(text, str):
        text = tuple(block['text'] for block in text
                     if isinstance(block, dict) and isinstance(block.get('text'), str)
                     ) if isinstance(text, list) else ()
    previous = cached.get(id(message))
    if previous is not None and previous[:2] == (kind, text):
        visible = previous[2]
    else:
        body = _message_text(message)
        visible = (_accepted_result(body, state) if kind == 'todo'
                   else _board_result_visible(body, state) if kind == 'board'
                   else bool(_gateway_result_visible(body, state)))
    if retained is not None:
        retained[id(message)] = (kind, text, visible)
    return visible


def _current_evidence(messages: list[dict], state: dict, *,
                      task: dict | None = None,
                      memoize: bool = True) -> dict | None:
    memo_key = _evidence_memo_scope(messages, state, task) if (
        memoize and isinstance(task, dict)) else None
    memo = task.get('_checklistEvidenceMemo') if memo_key is not None else None
    cached = memo.get('receipts') if (
        isinstance(memo, dict) and memo.get('key') == memo_key) else {}
    retained = {} if memo_key is not None else None
    open_calls: dict = {}
    newest = None
    for message in messages:
        role = message.get('role')
        if role == 'assistant':
            open_calls = {call.get('id'): (call.get('function') or {}).get('name', '')
                          for call in message.get('tool_calls') or []
                          if isinstance(call, dict) and call.get('id')}
        if _is_checklist_carrier(message):
            if _complete_carrier(message, state):
                newest = message
        elif role == 'tool':
            name = open_calls.pop(message.get('tool_call_id'), '')
            kind = ('todo' if name in _TODO_TOOL_NAMES else 'board' if name == _BOARD_TOOL_NAME
                    else 'gateway' if name in _GATEWAY_TOOL_NAMES else '')
            if kind and _receipt_visible(message, state, kind, cached, retained):
                newest = message
    if memo_key is not None:
        task['_checklistEvidenceMemo'] = {'key': memo_key, 'receipts': retained}
    return newest


def reconcile_checklist_context(messages: list[dict], task: dict | None,
                                *, protected_count: int = 0) -> None:
    if not task or not (isinstance(task.get('_todoState'), dict) or task.get('_todos')):
        return
    from lib.tasks_pkg.context_composer._sections import remove_managed_section
    evidence = _current_evidence(messages, todo_state_from_task(task),
                                 task=task, memoize=False)
    kept = messages[:protected_count]
    for message in messages[protected_count:]:
        if _is_checklist_carrier(message) and message is not evidence:
            message = remove_managed_section(message, 'active_checklist')
        if message is not None:
            kept.append(message)
    messages[:] = kept


def build_checklist_context_block(messages: list[dict], task: dict | None,
                                  *, memoize: bool = True
                                  ) -> ContextBlock | None:
    if not task or not (isinstance(task.get('_todoState'), dict) or task.get('_todos')):
        return None
    state = todo_state_from_task(task)
    if _current_evidence(messages, state, task=task, memoize=memoize) is not None:
        return None
    return checklist_context_block(_snapshot_body(state))


def restore_checklist_context(messages: list[dict], *, task: dict | None,
                              model: str = '') -> None:
    if task and task.get('aborted'):
        return
    block = build_checklist_context_block(messages, task)
    if block is None:
        return
    from lib.tasks_pkg.context_composer import append_context_blocks
    append_context_blocks(messages, [block], ComposeRequest(
        task=task, model=model, conv_id=str((task or {}).get('convId') or ''),
    ))


def carry_checklist_through_compaction(messages: list[dict], task: dict | None,
                                       model: str = '', *,
                                       protected_count: int = 0) -> None:
    reconcile_checklist_context(messages, task, protected_count=protected_count)
    block = build_checklist_context_block(messages, task, memoize=False)
    if block is not None:
        from lib.tasks_pkg.context_composer._render import render_context
        render_context(messages, [block], ComposeRequest(model=model), replace_managed=False)
