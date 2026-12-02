"""lib/model_info/token_units.py — measured token units per model family.

Thin single-path delegation to the pure-Rust ``tofu-mcp-and-tooling-cli``
engine via :mod:`lib.tool_results._rust_bridge`.
"""

from __future__ import annotations

import json
from dataclasses import dataclass
from functools import lru_cache
from pathlib import Path
from typing import Any

from lib.tool_results import _rust_bridge

CATALOG_CONTRACT = 'tofu.token-unit-facts/v1'
CATALOG_PATH = Path(__file__).with_name('token_unit_facts.json')
LOCAL_ENCODINGS = frozenset({'cl100k_base', 'o200k_base'})


class TokenUnitFactError(ValueError):
    """The maintained catalog violates its contract; ``field`` names where."""

    def __init__(self, message: str, *, field: str):
        super().__init__(message)
        self.field = field


@dataclass(frozen=True, slots=True)
class TokenUnitFact:
    """Observed ``provider / local`` range for one family's measured requests."""

    family: str
    local_encoding: str
    minimum: float
    maximum: float
    samples: int
    members: tuple[tuple[str, int], ...]
    conversations: int
    measured_from: str
    measured_to: str


def token_unit_family(model: str) -> str | None:
    """Return the token-unit family of a model id, or ``None`` when unknown."""
    return _rust_bridge.call('mi_token_unit_family', {'model': model or ''})


def validate_token_unit_catalog(document: Any) -> dict[str, TokenUnitFact]:
    """Validate a catalog document and return its facts by family."""
    raw = _rust_bridge.call(
        'mi_validate_token_unit_catalog', {'document': document}, sanitize=True
    )
    return {
        family: TokenUnitFact(
            family=str(entry['family']),
            local_encoding=str(entry['local_encoding']),
            minimum=float(entry['minimum']),
            maximum=float(entry['maximum']),
            samples=int(entry['samples']),
            members=tuple((str(m), int(c)) for m, c in entry['members']),
            conversations=int(entry['conversations']),
            measured_from=str(entry['measured_from']),
            measured_to=str(entry['measured_to']),
        )
        for family, entry in raw.items()
    }


@lru_cache(maxsize=1)
def token_unit_facts() -> dict[str, TokenUnitFact]:
    """The maintained facts, validated once per process."""
    return validate_token_unit_catalog(
        json.loads(CATALOG_PATH.read_text(encoding='utf-8')))


def token_unit_fact(model: str) -> TokenUnitFact | None:
    """The measured fact for ``model``'s family, or ``None`` when unmeasured."""
    family = token_unit_family(model)
    return token_unit_facts().get(family) if family is not None else None


__all__ = [
    'CATALOG_CONTRACT',
    'CATALOG_PATH',
    'LOCAL_ENCODINGS',
    'TokenUnitFact',
    'TokenUnitFactError',
    'token_unit_fact',
    'token_unit_facts',
    'token_unit_family',
    'validate_token_unit_catalog',
]
