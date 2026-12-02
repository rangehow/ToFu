# HOT_PATH — called before every LLM API call.
"""Per-Turn Attachments — dynamic context injection on every turn."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)


def _get_todo_attachment(messages: list, task: dict) -> str | None:
    """Delegate legacy attachment callers to the required context owner."""
    from lib.tasks_pkg.context_composer.checklist import build_checklist_context_block
    block = build_checklist_context_block(messages, task)
    return block.content if block is not None else None


def compute_turn_attachments(
    messages: list,
    task: dict,
    round_num: int,
    conv_id: str,
    project_path: str = '',
    project_enabled: bool = False,
) -> list[str]:
    """Compute all per-turn attachments to inject before the LLM call."""
    attachments = []
    todo_reminder = _get_todo_attachment(messages, task)
    if todo_reminder:
        attachments.append(todo_reminder)
    if attachments:
        logger.debug('[Context] conv=%s round=%d inject block=per_turn count=%d chars=%d',
                     conv_id if conv_id else '?', round_num,
                     len(attachments), sum(len(a) for a in attachments))
    return attachments


def inject_attachments(messages: list, attachments: list[str],
                       conv_id: str | None = None, *, task: dict | None = None,
                       round_num: int = 0, model: str = ''):
    """Inject computed attachments as a trailing message (never mutating cache prefix)."""
    if not attachments:
        return
    from lib.tasks_pkg.context_composer import ComposeRequest, append_context_blocks, context_block
    from lib.tasks_pkg.context_composer.checklist import CHECKLIST_HEADING, checklist_context_block
    part = _bridge.call('lifecycle_and_delivery.attachments_partition', {
        'attachments': list(attachments),
        'checklist_heading': CHECKLIST_HEADING,
    })
    blocks = [checklist_context_block(a) for a in part['checklist']]
    if part['optional_joined'] is not None:
        blocks.append(context_block(
            'modified_files', part['optional_joined'],
            provenance={'round': round_num, 'count': part['optional_count']},
        ))
    append_context_blocks(messages, blocks, ComposeRequest(
        conv_id=conv_id or '', model=model, task=task,
    ))
