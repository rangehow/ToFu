"""Bound optional mailbox input before existing complete-prompt admission."""
from lib.tasks_pkg import _core_rust_bridge as _bridge


def select_whole_messages(task, messages, rows, render, *, max_tokens=4096, max_bytes=24576,
                          max_messages=None):
    """Scan bounded mailbox order until enough whole originals fit the budget."""
    if max_messages is not None and max_messages <= 0:
        return [], []
    from lib.tasks_pkg.context_composer._render import _count_tokens
    from lib.tasks_pkg.compaction._tokens import _get_context_limit, _estimate_total_tokens
    model = str(task.get('model') or '')
    budget = int(_bridge.call('lifecycle_and_delivery.message_input_select_whole', {
        'context_limit': _get_context_limit(task),
        'estimated_total_tokens': _estimate_total_tokens(messages),
        'max_tokens': max_tokens,
        'max_bytes': max_bytes,
        'max_messages': max_messages,
        'items': [],
    })['budget'])
    selected, blocks = [], []
    token_sum = byte_sum = 0
    for row in rows:
        text = render(row)
        text_bytes = len(text.encode('utf-8'))
        if byte_sum + text_bytes > max_bytes:
            continue
        tokens = _count_tokens(text, model)
        if token_sum + tokens > budget:
            continue
        selected.append(row)
        blocks.append(text)
        byte_sum += text_bytes
        token_sum += tokens
        if max_messages is not None and len(selected) >= max_messages:
            break
    return selected, blocks
