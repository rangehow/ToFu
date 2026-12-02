"""Quote identity is deterministic (Rust-backed); semantic verdicts are model assessments."""
from __future__ import annotations

from lib.research import _rust_bridge as _rb

STATUSES = ('supported', 'contradicted', 'insufficient', 'model_assessed')


def verify_quote(card: dict, sources: dict) -> bool:
    """Offsets are Unicode character offsets in the exact stored parsed snapshot."""
    return bool(_rb.call('research_verify_quote', {'card': card, 'sources': sources}, sanitize=True))


def assess_gaps(gaps, cards, sources, call, *, batch_size=24):
    """Independently compare every retained claim with every valid evidence batch."""
    if isinstance(batch_size, bool) or not isinstance(batch_size, int) or not 1 <= batch_size <= 24:
        raise ValueError('entailment batch_size must be between 1 and 24')
    valid = [c for c in cards if verify_quote(c, sources)]
    dropped = len(valid) != len(cards)
    for gap in gaps:
        assessments, failed = [], 0
        for start in range(0, len(valid), batch_size):
            batch = valid[start:start + batch_size]
            try:
                result = call('entailment', {
                    'claim': gap.get('scoped_claim') or gap.get('gap', ''),
                    'cards': batch,
                    'instruction': 'Independently assess the scoped open-gap claim against original quotes. '
                    'Return assessments: [{card_id, status, rationale}]. Status supported means the '
                    'quote supports the gap; contradicted means supported competing evidence solves '
                    'the scoped gap; insufficient means neither. Do not infer absence from silence.'})
                rows = result.get('assessments', [])
                allowed = {c['card_id'] for c in batch}
                retained = [dict(r, assessment='model_assessed') for r in rows
                            if isinstance(r, dict) and r.get('card_id') in allowed
                            and r.get('status') in STATUSES]
                assessments.extend(retained)
                if not allowed <= {r['card_id'] for r in retained}:
                    failed += 1
            except Exception as error:
                from lib.llm.llm_errors import AbortedError
                if isinstance(error, AbortedError):
                    raise
                failed += 1
        updated = _rb.call(
            'research_entailment_reduce_gap',
            {
                'gap': gap,
                'assessments': assessments,
                'failed_batches': failed,
                'dropped_invalid_cards': dropped,
            },
            sanitize=True,
        )
        gap.clear()
        gap.update(updated)
    return gaps
