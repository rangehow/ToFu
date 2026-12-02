"""Media-neutral content contracts for production recipes (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = [
    'CREATIVE_MODES', 'DEFAULT_CREATIVE_MODE', 'FINDING_SEVERITIES',
    'MEDIA_QUERY_KINDS', 'normalise_asset_briefs', 'normalise_creative_mode',
    'normalise_findings', 'normalise_media_queries',
    'normalise_narrative_core', 'normalise_source_ids',
]

FINDING_SEVERITIES = ('blocker', 'major', 'minor')
CREATIVE_MODES = ('standard', 'director')
DEFAULT_CREATIVE_MODE = 'director'
MEDIA_QUERY_KINDS = ('image', 'video', 'gif', 'webpage')


def normalise_creative_mode(value, *, default: str = DEFAULT_CREATIVE_MODE) -> str:
    return _rust_call('production.contracts.normalise_creative_mode',
                      {'value': value, 'default': default}, sanitize=True)


def normalise_source_ids(raw, *, valid_ids=(), limit: int = 6) -> list[str]:
    values = list(raw) if isinstance(raw, (list, tuple, set)) else []
    return _rust_call('production.contracts.normalise_source_ids', {
        'raw': values, 'valid_ids': [str(v) for v in (valid_ids or ())], 'limit': limit,
    }, sanitize=True)


def normalise_narrative_core(unit: dict, *, allowed_roles,
                             fallback_role: str, fallback_why: str) -> dict:
    res = _rust_call('production.contracts.normalise_narrative_core', {
        'narrative_role': unit.get('narrative_role'),
        'narrative_why': unit.get('narrative_why'),
        'allowed_roles': [str(r) for r in allowed_roles],
        'fallback_role': fallback_role, 'fallback_why': fallback_why,
    }, sanitize=True)
    unit.update(res)
    return unit


def normalise_asset_briefs(raw, *, allowed_roles, fallback_role: str = '',
                           max_items: int = 3, prompt_limit: int = 1200,
                           log_prefix: str = '[ProductionContract]') -> list[dict]:
    roles = tuple(str(r) for r in allowed_roles)
    res = _rust_call('production.contracts.normalise_asset_briefs', {
        'raw': raw if isinstance(raw, list) else None, 'allowed_roles': list(roles),
        'fallback_role': fallback_role, 'max_items': max_items, 'prompt_limit': prompt_limit,
    }, sanitize=True)
    for warn in res['warnings']:
        logger.info('%s asset role %r is not one of %s; using %r',
                    log_prefix, warn['role'], roles, warn['fallback'])
    return res['items']


def normalise_media_queries(raw, *, max_items: int = 4) -> list[dict]:
    return _rust_call('production.contracts.normalise_media_queries', {
        'raw': raw if isinstance(raw, list) else None, 'max_items': max_items,
    }, sanitize=True)


def normalise_findings(raw, *, valid_checks=()) -> list[dict]:
    return _rust_call('production.contracts.normalise_findings', {
        'raw': raw if isinstance(raw, list) else None,
        'valid_checks': [str(c) for c in (valid_checks or ())],
    }, sanitize=True)
