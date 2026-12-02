"""Measure one model request in the serving model's own token units (pure Rust)."""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Optional

from lib.log import get_logger
from lib.model_info.token_units import token_unit_fact
from lib.tool_results import _rust_bridge

from .tiktoken_counter import RequestLedger

logger = get_logger(__name__)

SOURCE_PROVIDER_COUNT = 'provider_count'
SOURCE_MEASURED_BOUND = 'measured_bound'
SOURCE_LOCAL_UNBOUNDED = 'local_unbounded'


@dataclass(frozen=True, slots=True)
class ServingMeasurement:
    """A request size in ``model``'s units and how it was obtained."""

    tokens: int
    model: str
    source: str
    local_tokens: int
    cold_bound_tokens: int
    family: Optional[str]
    bounded: bool
    provider_tokens: Optional[int] = None
    opaque_tokens: int = 0
    ledger: Optional[RequestLedger] = field(default=None, repr=False, compare=False)

    def evidence(self) -> dict[str, Any]:
        evidence = {
            'model': self.model,
            'source': self.source,
            'localTokens': self.local_tokens,
            'coldBoundTokens': self.cold_bound_tokens,
            'family': self.family,
            'bounded': self.bounded,
        }
        if self.provider_tokens is not None:
            evidence['providerTokens'] = self.provider_tokens
        if self.opaque_tokens:
            evidence['opaqueReplayTokens'] = self.opaque_tokens
        return evidence


def _fact_payload(model: str) -> dict | None:
    fact = token_unit_fact(model)
    if fact is None:
        return None
    return {
        'local_encoding': fact.local_encoding,
        'minimum': fact.minimum,
        'maximum': fact.maximum,
    }


def _to_measurement(res: dict, ledger: Optional[RequestLedger] = None) -> ServingMeasurement:
    return ServingMeasurement(
        tokens=int(res['tokens']),
        model=str(res['model']),
        source=str(res['source']),
        local_tokens=int(res['local_tokens']),
        cold_bound_tokens=int(res['cold_bound_tokens']),
        family=res.get('family'),
        bounded=bool(res['bounded']),
        provider_tokens=res.get('provider_tokens'),
        opaque_tokens=int(res.get('opaque_tokens') or 0),
        ledger=ledger,
    )


def measure_request(*, model: str, local_tokens: int,
                    ledger: Optional[RequestLedger] = None,
                    owner_key: str = '',
                    local_encoding: Optional[str] = None) -> ServingMeasurement:
    """Measure a working request for admission and compaction decisions."""
    ledger_payload = None
    if ledger is not None:
        ledger_payload = {
            'encoding': ledger.encoding,
            'entries': [[identity.hex(), int(tokens)] for identity, tokens in ledger.entries],
            'opaque': [identity.hex() for identity in ledger.opaque],
        }
    res = _rust_bridge.call(
        'tc_measure_request',
        {
            'model': model,
            'local_tokens': int(local_tokens),
            'ledger': ledger_payload,
            'owner_key': owner_key or '',
            'local_encoding': local_encoding,
            'fact': _fact_payload(model),
        },
    )
    if res.get('exceeds'):
        logger.warning(
            '[TokenUnits] %s counted %d tokens for %d local tokens, above '
            'the measured %s maximum; regenerate lib/model_info/'
            'token_unit_facts.json (scripts/measure_token_units.py)',
            model, res['anchor_provider_tokens'], res['anchor_local_tokens'], res.get('family'))
    return _to_measurement(res, ledger=ledger)


def measure_body(*, model: str, local_tokens: int,
                 admitted: Any = None) -> ServingMeasurement:
    """Measure a final adapted body for the selected slot's hard window."""
    admitted_payload = None
    if isinstance(admitted, ServingMeasurement):
        admitted_payload = {
            'model': admitted.model,
            'tokens': admitted.tokens,
            'local_tokens': admitted.local_tokens,
            'opaque_tokens': admitted.opaque_tokens,
            'source': admitted.source,
            'provider_tokens': admitted.provider_tokens,
        }
    res = _rust_bridge.call(
        'tc_measure_body',
        {
            'model': model,
            'local_tokens': int(local_tokens),
            'admitted': admitted_payload,
            'fact': _fact_payload(model),
        },
    )
    return _to_measurement(res)


__all__ = [
    'SOURCE_LOCAL_UNBOUNDED',
    'SOURCE_MEASURED_BOUND',
    'SOURCE_PROVIDER_COUNT',
    'ServingMeasurement',
    'measure_body',
    'measure_request',
]
