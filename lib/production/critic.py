"""Shared candidate critic: prompt contract, reply parsing and blind A/B (Rust-backed)."""
from __future__ import annotations

from typing import Callable

from lib.runtime._rust_bridge import call as _rust_call

__all__ = ['critic_prompt', 'parse_critic_choice', 'blind_pairwise', 'CRITIC_SCORE_RANGE']

CRITIC_SCORE_RANGE = (0, 10)
_DIGEST_CHARS = 28000


def critic_prompt(instruction: str, score_keys: tuple[str, ...], digests: list, *,
                  digest_chars: int | None = _DIGEST_CHARS) -> str:
    return _rust_call('production.critic.prompt', {
        'instruction': instruction, 'score_keys': list(score_keys),
        'digests': digests, 'digest_chars': digest_chars,
    })


def parse_critic_choice(content: str, count: int, *, label: str,
                        default_reason: str) -> tuple[int, str, list]:
    res = _rust_call('production.critic.parse_choice', {
        'content': content or '', 'count': count,
        'label': label, 'default_reason': default_reason,
    })
    return res['winner'], res['reason'], res['scores']


def _blind_label_order(seed: str) -> bool:
    return bool(_rust_call('production.critic.blind_label_order', {'seed': seed}))


def blind_pairwise(judge: Callable[[list], tuple[int, str, list]],
                   candidate: dict, baseline: dict, *, seed: str) -> dict:
    first_candidate = _blind_label_order(seed)
    round_results = []
    for candidate_first in (first_candidate, not first_candidate):
        pair = [candidate, baseline] if candidate_first else [baseline, candidate]
        winner, reason, scores = judge(pair)
        round_results.append({
            'candidate_first': candidate_first, 'winner': winner,
            'reason': reason, 'scores': scores,
        })
    return _rust_call('production.critic.aggregate_blind_pairwise',
                      {'round_results': round_results}, sanitize=True)
