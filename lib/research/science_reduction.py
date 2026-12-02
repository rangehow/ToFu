"""Stream complete reported scientific receipts without retaining payload history (Rust-backed)."""
from __future__ import annotations

from collections.abc import Mapping
from copy import deepcopy
from functools import lru_cache
import json
from pathlib import Path

from jsonschema import Draft202012Validator

from lib.research import _rust_bridge as _rb
from .observation_audit import CHECKS, verify_observations

_DEFAULT_VERIFY_OBSERVATIONS = verify_observations


class ScientificReceiptReducer:
    def __init__(self, protocol=None, evidence_refs=(), *, receipt_refs=False, original_loader=None):
        self.protocol = deepcopy(protocol)
        self.refs = set(evidence_refs)
        self.receipt_refs = bool(receipt_refs)
        self.original_loader = original_loader
        self._handle = int(_rb.call(
            'research_science_reducer_create',
            {
                'protocol': protocol,
                'evidence_refs': [str(r) for r in evidence_refs if r is not None],
                'receipt_refs': bool(receipt_refs),
            },
            sanitize=True,
        ))
        self._gen = _rb.daemon_generation()
        self._sync_snapshot(_rb.call('research_science_reducer_state', {'handle': self._handle}))

    def __del__(self):
        handle = getattr(self, '_handle', None)
        if handle is not None:
            _rb.queue_drop(
                'research_science_reducer_drop',
                {'handle': handle},
                getattr(self, '_gen', None),
            )
            self._handle = None

    def _sync_snapshot(self, snap: dict) -> None:
        self.outcomes = set(snap.get('outcomes') or ())
        self.numeric_rule = bool(snap.get('numeric_rule'))
        self.valid_outcomes = bool(snap.get('valid_outcomes'))
        self.valid_numeric = bool(snap.get('valid_numeric'))
        self.measured = bool(snap.get('measured'))
        self.verified_audit = bool(snap.get('verified_audit'))
        self.observed_receipts = int(snap.get('observed_receipts') or 0)
        self._outcome_valid = bool(snap.get('outcome_valid'))
        self._reported_outcome = str(snap.get('reported_outcome') or 'inconclusive')

    def observe(self, receipt):
        loaded = None
        if isinstance(receipt, Mapping) and receipt.get('observation_incomplete'):
            if self.original_loader is not None:
                loaded = self.original_loader(receipt)
        snap = _rb.call(
            'research_science_reducer_observe',
            {'handle': self._handle, 'receipt': receipt, 'loaded_original': loaded},
            sanitize=True,
        )
        self._sync_snapshot(snap)

    @property
    def outcome_valid(self):
        return self._outcome_valid

    @property
    def reported_outcome(self):
        return self._reported_outcome

    def consistent_with(self, expected):
        return bool(_rb.call(
            'research_science_reducer_consistent_with',
            {'handle': self._handle, 'expected': expected if isinstance(expected, str) else ''},
        ))

    def summary(self, expected):
        return _rb.call(
            'research_science_reducer_summary',
            {'handle': self._handle, 'expected': expected if isinstance(expected, str) else ''},
        )


def reduce_scientific_receipts(receipts, *, expected_outcome, protocol=None, evidence_refs=(), original_loader=None):
    if original_loader is not None:
        reducer = ScientificReceiptReducer(protocol, evidence_refs, original_loader=original_loader)
        for receipt in receipts:
            reducer.observe(receipt)
        return reducer.summary(expected_outcome)
    return _rb.call(
        'research_reduce_scientific_receipts',
        {
            'receipts': list(receipts),
            'expected_outcome': expected_outcome if isinstance(expected_outcome, str) else '',
            'protocol': protocol,
            'evidence_refs': [str(r) for r in evidence_refs if r is not None],
        },
        sanitize=True,
    )


@lru_cache(maxsize=1)
def evidence_validator():
    schema = json.loads((Path(__file__).resolve().parents[2] / 'contracts' /
                         'research_program_v1.schema.json').read_text())
    return Draft202012Validator({'$defs': schema['$defs'], '$ref': '#/$defs/receiptEvidence'})


def normalize_receipt_evidence(value):
    return _rb.call('research_normalize_receipt_evidence', {'value': value}, sanitize=True)


def receipt_evidence_digest(run):
    return _rb.call('research_receipt_evidence_digest', {'run': run}, sanitize=True)


def bound_receipt_evidence(run, protocol=None):
    """Verify server-owned full-stream projection against immutable run and protocol."""
    return _rb.call(
        'research_bound_receipt_evidence',
        {'run': run, 'protocol': protocol},
        sanitize=True,
    )


__all__ = [
    'CHECKS', 'ScientificReceiptReducer', 'bound_receipt_evidence',
    'evidence_validator', 'normalize_receipt_evidence',
    'receipt_evidence_digest', 'reduce_scientific_receipts',
]
