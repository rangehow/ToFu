"""Rust-backed prompt builder + validator for single-shot LLM proposals."""

from __future__ import annotations

import re

from lib.llm.llm_json import extract_json
from lib.log import get_logger

from .actions import ACTION_REGISTRY
from .analyzer import EvidenceBundle

logger = get_logger(__name__)

_SYSTEM = (
    'You are the Tofu Daily Optimizer. You analyse evidence from the '
    'last 24 hours of server activity and propose small, low-risk '
    'improvements. You return STRICT JSON only, no prose, no markdown '
    'fences. Every action_type MUST come from the whitelist provided.'
)

_ALLOWED_ACTION_TYPES = [
    'block_search_domain', 'suggest_model_fallback', 'extend_cache_ttl',
    'disable_failing_scheduled_task', 'relax_proactive_poll_schedule',
    'tighten_compaction_threshold', 'promote_memory_note',
    'raise_rate_limit_cooldown', 'flag_expensive_model_pair', 'other',
]

_API_KEY_RE = re.compile(r'(sk-[A-Za-z0-9_-]{10,}|[A-Za-z0-9_-]{32,})')


def _rcall(op: str, payload: dict):
    from lib.knowledge._rust_bridge import call
    return call(op, payload)


def _redact(text: str, limit: int = 500) -> str:
    return str(_rcall('optimizer_redact', {'text': text, 'limit': int(limit)}))


def _serialise_prior_actions(prior: list[dict]) -> str:
    return str(_rcall('optimizer_serialise_prior_actions', {'prior': prior}))


def _build_user_prompt(evidence: EvidenceBundle) -> str:
    meta = {
        name: {'auto_apply': bool(e and e.get('auto_apply')), 'description': (e or {}).get('description')}
        for name, e in ACTION_REGISTRY.items()
    }
    return str(_rcall('optimizer_build_user_prompt', {
        'evidence': evidence.as_dict(), 'allowed_action_types': _ALLOWED_ACTION_TYPES, 'registry_meta': meta,
    }))


def _validate_proposal(raw: dict) -> dict | None:
    res = _rcall('optimizer_validate_proposal', {'raw': raw, 'allowed_action_types': _ALLOWED_ACTION_TYPES})
    if res.get('coerced_from'):
        logger.warning('[Optimizer.proposer] non-whitelist action_type=%s — coercing to "other"', res['coerced_from'])
    return res['proposal']


def propose(evidence: EvidenceBundle, *, llm_override=None) -> list[dict]:
    """Ask the cheap LLM for a list of validated proposals."""
    messages = [
        {'role': 'system', 'content': _SYSTEM},
        {'role': 'user', 'content': _build_user_prompt(evidence)},
    ]
    try:
        if llm_override is not None:
            content, usage = llm_override(messages)
        else:
            from lib.key_stats import strict_billing_stop_admission
            from lib.llm_dispatch import smart_chat
            from lib.production.llm_policy import optional_llm_max_429_attempts
            with strict_billing_stop_admission():
                content, usage = smart_chat(
                    messages=messages, max_tokens=2048, temperature=0, capability='cheap',
                    log_prefix='[Optimizer]', max_429_attempts=optional_llm_max_429_attempts(),
                )
    except Exception as e:
        logger.error('[Optimizer.proposer] LLM call failed: %s', e, exc_info=True)
        return []

    logger.info('[Optimizer.proposer] LLM returned %d chars, usage=%s', len(content or ''), str(usage)[:200])
    data = extract_json(content or '', repair=True)
    raw_list = data.get('proposals') if isinstance(data, dict) else None
    if not isinstance(raw_list, list):
        logger.warning('[Optimizer.proposer] invalid/missing proposals JSON; preview=%.200s', content or '')
        return []

    res = _rcall('optimizer_validate_proposals_batch', {
        'raw_list': raw_list, 'allowed_action_types': _ALLOWED_ACTION_TYPES,
    })
    for bad_type in res['coerced']:
        logger.warning('[Optimizer.proposer] non-whitelist action_type=%s — coercing to "other"', bad_type)
    for preview in res['rejected_previews']:
        logger.warning('[Optimizer.proposer] rejected malformed proposal: %.200s', preview)
    logger.info('[Optimizer.proposer] produced %d valid proposals', len(res['proposals']))
    return res['proposals']
