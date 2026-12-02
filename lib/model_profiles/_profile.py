"""Pure model-profile inference with explicit evidence provenance (pure-Rust backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def infer_model_family(model_id: str) -> str:
    return str(_tail_call('model_profiles.infer_family', {'model_id': model_id or ''}, sanitize=True, strict=False))


def build_model_profile(model_id: str, *, provider_id: str = '', model_entry: dict | None = None) -> dict:
    res = _tail_call('model_profiles.build_profile', {
        'model_id': model_id or '', 'provider_id': provider_id or '', 'model_entry': model_entry,
    }, sanitize=True, strict=False)
    if res.get('invalid_quality'):
        logger.warning('[ModelProfile] invalid explicit quality=%r for %s', res['invalid_quality'], (model_entry or {}).get('model_id', ''))
    return dict(res['profile'])


__all__ = ['build_model_profile', 'infer_model_family']
