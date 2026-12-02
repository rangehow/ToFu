"""lib/model_info/media_facts.py — media Model facts: shape checks and maintained catalog.

Admission and media pricing unit checks delegate to the pure-Rust
``tofu-mcp-and-tooling-cli`` engine via :mod:`lib.tool_results._rust_bridge`.
"""

from __future__ import annotations

import copy
import json
import math
from functools import lru_cache
from pathlib import Path
from typing import Any, Iterable, Mapping

from lib.log import get_logger
from lib.tool_results import _rust_bridge

logger = get_logger(__name__)

CATALOG_CONTRACT = 'tofu.media-model-facts/v1'
_CATALOG = Path(__file__).with_name('media_model_facts.json')


class MediaFactError(ValueError):
    """A media fact object violates its contract; ``field`` names it."""

    def __init__(self, message: str, *, field: str):
        super().__init__(message)
        self.field = field


@lru_cache(maxsize=2)
def _validator(definition: str):
    from jsonschema import Draft202012Validator
    from lib.generated_api_v1_model_routing import EXTERNAL_DEFS
    return Draft202012Validator({'$ref': f'#/$defs/{definition}', '$defs': EXTERNAL_DEFS})


def _all_finite(node: Any) -> bool:
    if isinstance(node, float):
        return math.isfinite(node)
    if isinstance(node, Mapping):
        return all(_all_finite(child) for child in node.values())
    if isinstance(node, list):
        return all(_all_finite(child) for child in node)
    return True


def _validated(value: Any, definition: str, field: str) -> dict:
    if (not _all_finite(value)
            or next(_validator(definition).iter_errors(value), None) is not None):
        raise MediaFactError(f'{field}: invalid {definition}', field=field)
    return copy.deepcopy(value)


def validate_media_pricing(value: Any, *, field: str = 'media_pricing') -> dict:
    """Return a detached copy of a contract-valid ``mediaPricing`` object."""
    return _validated(value, 'mediaPricing', field)


def validate_media_profile(value: Any, *, field: str = 'media_profile') -> dict:
    """Return a detached copy of a contract-valid ``mediaProfile`` object."""
    return _validated(value, 'mediaProfile', field)


def media_pricing_unit_issues(pricing: Mapping | None,
                              capabilities: Iterable[str] | None) -> list[str]:
    """Units of *pricing* that no kind of a model with *capabilities* bills in."""
    if not pricing:
        return []
    return list(
        _rust_bridge.call(
            'mi_media_pricing_unit_issues',
            {
                'pricing': dict(pricing),
                'capabilities': list(capabilities) if capabilities else [],
            },
            sanitize=True,
        )
    )


def admit_media_fact_catalog(raw: Any) -> dict[tuple[str, str], dict]:
    """Validate a maintained catalog document; index facts by Model identity."""
    entries = _rust_bridge.call(
        'mi_admit_media_fact_catalog', {'raw': raw}, sanitize=True
    )
    rows = raw.get('models') if isinstance(raw, dict) else []
    catalog: dict[tuple[str, str], dict] = {}
    for index, (creator_id, model_id, entry) in enumerate(entries):
        field = f'models[{index}]'
        raw_row = rows[index] if index < len(rows) and isinstance(rows[index], dict) else {}
        if 'media_pricing' in entry:
            entry['media_pricing'] = validate_media_pricing(
                raw_row.get('media_pricing'), field=f'{field}.media_pricing')
        if 'media_profile' in entry:
            entry['media_profile'] = validate_media_profile(
                raw_row.get('media_profile'), field=f'{field}.media_profile')
        catalog[(str(creator_id), str(model_id))] = entry
    return catalog


@lru_cache(maxsize=1)
def _catalog() -> dict[tuple[str, str], dict]:
    try:
        return admit_media_fact_catalog(json.loads(_CATALOG.read_text(encoding='utf-8')))
    except (OSError, ValueError) as exc:
        logger.error('[MediaFacts] maintained catalog rejected: %s', exc)
        return {}


def effective_media_profile(model: Mapping) -> dict | None:
    profile = model.get('media_profile')
    if isinstance(profile, Mapping):
        return copy.deepcopy(dict(profile))
    facts = maintained_media_facts(str(model.get('creator_id') or ''),
                                   str(model.get('model_id') or ''))
    return facts.get('media_profile') if facts else None


def maintained_media_identities() -> list[tuple[str, str]]:
    return sorted(_catalog())


def maintained_media_facts(creator_id: str, model_id: str) -> dict | None:
    entry = _catalog().get((creator_id, model_id))
    return copy.deepcopy(entry) if entry is not None else None


__all__ = [
    'CATALOG_CONTRACT',
    'MediaFactError',
    'admit_media_fact_catalog',
    'effective_media_profile',
    'maintained_media_facts',
    'maintained_media_identities',
    'media_pricing_unit_issues',
    'validate_media_pricing',
    'validate_media_profile',
]
