"""Unified runtime injection writer and bounded Request Inspector receipts (Rust-backed)."""
from __future__ import annotations

import uuid
from typing import Any

from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call
from .registry import injection_spec

MANIFEST_LIMIT = 128
MANIFEST_BYTES_LIMIT = 128 * 1024

_INBOX_DISPLAY_OWNERS = frozenset({'inbox-lanes', 'peer-lane'})
_ALLOWED_FLAGS = frozenset({
    '_isUrlPrefetch', '_isLifecycleCaution', '_isBranchContext',
    '_isPaperToolGuidance', '_isVuDirective', '_vuPromptVersion',
})


def record_manifest_rows(task: dict | None, rows: list[dict], *, replace: bool = False) -> None:
    """Keep bounded content-free decisions, including suppression, in one lane."""
    if task is None:
        return
    res = _rust_call('context.merge_manifest_rows', {
        'existing': [] if replace else list(task.get('_contextManifest') or []),
        'rows': rows,
        'replace': bool(replace),
    })
    dropped = int(res.get('dropped') or 0)
    if dropped:
        task['_contextManifestDropped'] = int(task.get('_contextManifestDropped') or 0) + dropped
    task['_contextManifest'] = res['manifest']


def can_append_injection(messages: list[dict]) -> bool:
    """Do not insert guidance into an outstanding tool-call/result batch."""
    return bool(_rust_call('context.can_append_injection', {'messages': messages}))


def append_injection(messages: list[dict], injection_id: str, text: str, *,
                     task: dict | None = None, round_num: int | None = None,
                     reason: str = '', contains_human_steer: bool = False,
                     flags: dict | None = None, action: str = 'prompt',
                     record_note: bool = True, display_owner: str = '',
                     media: list[dict] | None = None) -> dict | None:
    """Append one registered chronological carrier and record its exact cost."""
    from . import disabled_context_blocks
    from ._render import _count_tokens
    from lib.tasks_pkg.segments import INJECTED_NOTES_FIELD, record_injected_note

    spec = injection_spec(injection_id)
    disabled = sorted(disabled_context_blocks((task or {}).get('config')))
    tokens = (
        _count_tokens(text, str((task or {}).get('model') or ''))
        if isinstance(text, str) and text.strip() else 0
    )
    plan = _rust_call('context.plan_append_injection', {
        'injection_id': injection_id,
        'spec_override': {
            'lane': spec.lane,
            'source': spec.source,
            'authority': spec.authority,
            'stability': spec.stability,
            'lifecycle': spec.lifecycle,
            'trigger': spec.trigger,
            'note_kind': spec.note_kind,
            'required': bool(spec.required),
        },
        'text': text if isinstance(text, str) else None,
        'messages': messages,
        'has_task': task is not None,
        'disabled_blocks': disabled,
        'round_num': round_num,
        'reason': reason,
        'contains_human_steer': bool(contains_human_steer),
        'flags': flags,
        'record_note': bool(record_note),
        'display_owner': display_owner,
        'media': media,
        'tokens': tokens,
        'event_id': uuid.uuid4().hex,
    })
    if plan['action'] == 'skip':
        record_manifest_rows(task, [plan['manifest_row']])
        return None

    message = plan['message']
    row = plan['manifest_row']
    missing = object()
    previous = {key: task.get(key, missing) for key in (
        INJECTED_NOTES_FIELD, '_contextManifest', '_contextManifestDropped',
    )} if task is not None else {}
    notes_before = previous.get(INJECTED_NOTES_FIELD)
    note_count = len(notes_before) if isinstance(notes_before, list) else 0
    messages.append(message)
    try:
        if plan['display_surface'] == 'system_note':
            note = record_injected_note(
                task, llm_round=round_num, kind=plan['note_kind'],
                text=text, action=action, reason=reason or injection_id)
            if note is None:
                raise ValueError(f'{injection_id} could not record its system_note')
            row['blockId'] = note['blockId']
        message['_contextInjection'] = dict(row)
        record_manifest_rows(task, [row])
    except BaseException:
        if messages and messages[-1] is message:
            messages.pop()
        if task is not None:
            if isinstance(notes_before, list):
                del notes_before[note_count:]
            for key, value in previous.items():
                if value is missing:
                    task.pop(key, None)
                else:
                    task[key] = value
        raise
    return message


def record_injection_diagnostic(task: dict | None, injection_id: str, *,
                                reason: str, metrics: dict) -> None:
    """Telemetry-only decisions are visible to debugging, never to the model."""
    # Filter non-JSON/non-finite values in Python only where needed to cross JSON IPC cleanly.
    row = _rust_call('context.filter_diagnostic_row', {
        'injection_id': injection_id,
        'reason': reason,
        'metrics': dict(metrics or {}),
    })
    record_manifest_rows(task, [row])
