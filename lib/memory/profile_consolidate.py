"""lib/memory/profile_consolidate.py — layer-3 My Context consolidation (Rust-backed)."""

from __future__ import annotations

import json

from lib.log import audit_log, get_logger
from lib.memory import _rust_bridge as _rb

logger = get_logger(__name__)

__all__ = ['run_profile_consolidation', 'CONSOLIDATE_ENABLED']

_MIN_SURFACE_CHARS = 4
_LONG_SURFACE_REVIEW_CHARS = 200
_MAX_SURFACE_CHARS = 6000
_MAX_429_ATTEMPTS = 3
_MAX_ACTIONS_PER_PASS = 2
_MAX_CONTEXT_FIELD_CHARS = 200
_MAX_EVIDENCE_CHARS = 400

try:
    from lib import _resolve_feature_flag  # type: ignore
    CONSOLIDATE_ENABLED = _resolve_feature_flag(
        'PROFILE_CONSOLIDATE', 'profile_consolidate', True)
except Exception as _e:  # pragma: no cover — defensive
    logger.warning('[ProfileConsolidate] feature-flag resolve failed: %s', _e)
    CONSOLIDATE_ENABLED = True

_SYSTEM_PROMPT: str = _rb.call('consolidate', {'action': 'system_prompt'})


def _safe_messages(messages: list) -> list[dict]:
    return [
        {k: m[k] for k in ('role', '_isMeta', '_authoredUserText', 'content') if k in m}
        for m in messages if isinstance(m, dict)
    ]


def _recent_user_texts(messages: list, cap: int = _MAX_SURFACE_CHARS, *,
                       user_message_limit: int = 4) -> list[str]:
    return _rb.call('consolidate', {
        'action': 'recent_user_texts',
        'messages': _safe_messages(messages),
        'cap': int(cap),
        'user_message_limit': int(user_message_limit),
    })


def _recent_surface(messages: list, cap: int = _MAX_SURFACE_CHARS, *,
                    user_message_limit: int = 4) -> str:
    return _rb.call('consolidate', {
        'action': 'recent_surface',
        'messages': _safe_messages(messages),
        'cap': int(cap),
        'user_message_limit': int(user_message_limit),
    })


def _parse_actions(content: str) -> list[dict]:
    return _rb.call('consolidate', {'action': 'parse_actions', 'content': str(content or '')})


def _comparison_text(value: object) -> str:
    return _rb.call('consolidate', {'action': 'comparison_text', 'value': str(value or '')})


def _surface_is_worth_reviewing(surface: str) -> bool:
    return bool(_rb.call('consolidate', {'action': 'surface_is_worth_reviewing', 'surface': surface}))


def _clean_context_field(value: object) -> str:
    return _rb.call('consolidate', {'action': 'clean_context_field', 'value': value})


def _grounded_evidence(action: dict, surface: str) -> str:
    return _rb.call('consolidate', {
        'action': 'grounded_evidence', 'action_obj': action, 'surface': surface,
    })


def _evidence_has_durable_signal(evidence: str, user_texts: list[str]) -> bool:
    return bool(_rb.call('consolidate', {
        'action': 'evidence_has_durable_signal', 'evidence': evidence, 'user_texts': user_texts,
    }))


def _item_signature(item: dict) -> tuple[str, ...]:
    return tuple(_rb.call('consolidate', {'action': 'item_signature', 'item': item}))


def _field_is_supported(field: str, evidence: str) -> bool:
    return bool(_rb.call('consolidate', {
        'action': 'field_is_supported', 'field': field, 'evidence': evidence,
    }))


def _validated_actions(actions: list[dict], surface: str,
                       existing: list[dict],
                       user_texts: list[str]) -> list[dict]:
    res = _rb.call('consolidate', {
        'action': 'validated_actions',
        'actions': actions,
        'surface': surface,
        'existing': existing,
        'user_texts': user_texts,
    })
    if res.get('rejected'):
        logger.debug('[ProfileConsolidate] rejected proposed actions: %s', res['rejected'])
    return res['accepted']


def run_profile_consolidation(messages: list, task: dict | None = None) -> list[dict]:
    """Run one consolidation pass. Returns a list of `learned` summaries."""
    if not CONSOLIDATE_ENABLED:
        return []
    import lib.memory.user_profile as up
    from lib.tasks_pkg.manager._registry import task_user_id

    latest_surface = _recent_surface(messages, user_message_limit=1)
    if not _surface_is_worth_reviewing(latest_surface):
        return []
    user_texts = _recent_user_texts(messages)
    surface = '\n\n'.join(f'[user] {text}' for text in user_texts)

    scope = (task or {}).get('_profileScope', '') or ''
    context = up.context_status(scope)
    user_block = (
        f'## Current context ({context["chars"]} chars)\n\n'
        f'{json.dumps(context["items"], ensure_ascii=False)}\n\n'
        f'## Recent conversation\n\n{surface}'
    )

    try:
        from lib.key_stats import strict_billing_stop_admission
        from lib.llm_dispatch import DispatchSharedContentionDeferred, dispatch_chat
    except Exception as e:
        logger.warning('[ProfileConsolidate] LLM dispatch load failed: %s', e)
        return []

    try:
        with strict_billing_stop_admission():
            content, _usage = dispatch_chat(
                [{'role': 'system', 'content': _SYSTEM_PROMPT},
                 {'role': 'user', 'content': user_block}],
                max_tokens=2048, temperature=0, capability='cheap',
                log_prefix='[ProfileConsolidate]',
                max_429_attempts=_MAX_429_ATTEMPTS,
                **({'owner_user_id': task_user_id(task)} if task is not None else {}),
            )
    except DispatchSharedContentionDeferred as e:
        logger.info('[ProfileConsolidate] deferred by shared contention for %.1fs', e.retry_after_s)
        return []
    except Exception as e:
        logger.warning('[ProfileConsolidate] cheap-LLM call failed: %s', e)
        return []

    actions = _validated_actions(
        _parse_actions(content or ''), surface, context['items'], user_texts)
    if not actions:
        return []

    learned: list[dict] = []
    for act in actions:
        if not isinstance(act, dict):
            continue
        kind = (act.get('kind') or '').strip()
        try:
            with up.context_transaction(scope):
                if kind == 'update':
                    item_id = (act.get('item_id') or '').strip()
                    if not item_id:
                        continue
                    expected = next((i for i in context['items'] if i.get('id') == item_id), None)
                    current = next((i for i in up.load_context(scope)['items'] if i.get('id') == item_id), None)
                    if current != expected:
                        continue
                    updates = {k: act[k] for k in ('type', 'text', 'condition', 'action') if k in act}
                    res = up.update_context_item(
                        item_id, updates, scope, source='assistant', record_change=True)
                    if res and res.get('saved'):
                        item = res['item']
                        summary = (item.get('text') or f'When {item.get("condition")} → {item.get("action")}')
                        learned.append({
                            'kind': 'reinforced', 'summary': summary, 'pending': False,
                            'id': res['change_id'], 'change_id': res['change_id'],
                            'item_id': item['id'], 'type': item['type'],
                        })
                        audit_log('user_context_learned', kind='updated')
                elif kind == 'new':
                    item_type = (act.get('type') or '').strip()
                    if not item_type:
                        header = (act.get('header') or '').strip().casefold()
                        item_type = 'identity' if header == 'about the user' else 'response_preference'
                    raw = {'type': item_type, **{k: act[k] for k in ('text', 'condition', 'action') if k in act}}
                    existing = up.load_context(scope)['items']
                    if any(all(i.get(k) == raw.get(k) for k in raw) for i in existing):
                        continue
                    if any(all(i.get(k) == raw.get(k) for k in raw) for i in up.deleted_context_items(scope)):
                        continue
                    res = up.create_context_item(raw, scope, source='assistant', record_change=True)
                    if res.get('saved'):
                        item = res['item']
                        summary = (item.get('text') or f'When {item.get("condition")} → {item.get("action")}')
                        learned.append({
                            'kind': 'added', 'summary': summary, 'pending': False,
                            'id': res['change_id'], 'change_id': res['change_id'],
                            'item_id': item['id'], 'type': item['type'],
                        })
                        audit_log('user_context_learned', kind='added')
        except Exception as e:
            logger.warning('[ProfileConsolidate] action %r failed: %s', kind, e)
            continue

    if learned:
        logger.info('[ProfileConsolidate] %d preference update(s): %s',
                    len(learned), [entry['kind'] for entry in learned])
    return learned
