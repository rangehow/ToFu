"""lib/agent_core/personal_scope.py — personal-vs-headless capability seam (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass

from lib.agent_core import _rust_bridge
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = [
    'PersonalCapability',
    'PERSONAL_CAPABILITIES',
    'PERSONAL_CFG_KEYS',
    'apply_headless_personal_defaults',
    'resolve_preferences_enabled',
    'resolve_paper_insight_personal_context',
    'resolve_paper_termfill_enabled',
]


@dataclass(frozen=True)
class PersonalCapability:
    """One app-level personal capability gated at the headless boundary."""

    cfg_key: str
    headless_default: bool
    ui_default: bool
    summary: str
    prompt_block: str


PERSONAL_CAPABILITIES: dict[str, PersonalCapability] = {
    item['cfg_key']: PersonalCapability(
        cfg_key=item['cfg_key'],
        headless_default=bool(item['headless_default']),
        ui_default=bool(item['ui_default']),
        summary=str(item['summary']),
        prompt_block=str(item['prompt_block']),
    )
    for item in _rust_bridge.call('policy_personal_capabilities').values()
}

PERSONAL_CFG_KEYS: frozenset[str] = frozenset(PERSONAL_CAPABILITIES)


def apply_headless_personal_defaults(cfg: dict) -> dict:
    """Force the fail-closed headless default for every personal capability via Rust."""
    res = _rust_bridge.call(
        'policy_apply_headless_defaults',
        {'cfg': {k: cfg[k] for k in PERSONAL_CFG_KEYS if k in cfg}},
        sanitize=True,
    )
    filled = res['filled']
    for key in filled:
        cfg[key] = res['cfg'][key]
    if filled:
        logger.debug(
            '[PersonalScope] headless fail-closed defaults applied: %s',
            ', '.join(filled),
        )
    return cfg


def _resolve_flag(cfg: dict | None, key: str) -> bool:
    if not isinstance(cfg, dict):
        return bool(_rust_bridge.call('policy_resolve_personal_flag', {'cfg': None, 'key': key}))
    subset = {key: bool(cfg[key])} if key in cfg else {}
    return bool(_rust_bridge.call('policy_resolve_personal_flag', {'cfg': subset, 'key': key}))


def resolve_preferences_enabled(cfg: dict | None) -> bool:
    """Decide whether durable My Context may be injected."""
    return _resolve_flag(cfg, 'preferencesEnabled')


def resolve_paper_insight_personal_context(cfg: dict | None) -> bool:
    """May the paper-insight pass inject the operator's personal reader-context?"""
    return _resolve_flag(cfg, 'paperInsightPersonalContext')


def resolve_paper_termfill_enabled(cfg: dict | None) -> bool:
    """May the terminology definition-backfill pass run for this report?"""
    return _resolve_flag(cfg, 'paperTermfillEnabled')
