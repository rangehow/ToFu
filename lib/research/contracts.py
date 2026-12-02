"""Canonical input and resource budgets for automated research jobs (Rust-backed).

All request normalization, arXiv id extraction/normalization, and bounded integer
validation execute in the pure-Rust `tofu-research-cli` engine.
"""

from __future__ import annotations

from dataclasses import dataclass
from itertools import islice
from typing import Iterable

from lib.error_envelope import BadRequest
from lib.research import _rust_bridge as _rb

DEFAULT_RESEARCH_IDEAS = 6
MIN_RESEARCH_IDEAS = 3
MAX_RESEARCH_IDEAS = 12
DEFAULT_RESEARCH_HARVEST_PAPERS = 60
MIN_RESEARCH_HARVEST_PAPERS = 3
MAX_RESEARCH_SEED_PAPERS = 200
MAX_RESEARCH_DISCOVERY_QUERIES = 6
MAX_RESEARCH_DISCOVERY_RESULTS_PER_QUERY = 40
RESEARCH_DISCOVERY_STALE_ROUNDS = 2
MAX_RESEARCH_DIRECTION_CHARS = 2_000
MAX_RESEARCH_MODEL_CHARS = 256


@dataclass(frozen=True, slots=True)
class ResearchRequest:
    """Normalized semantic identity and bounded inputs for one research job."""

    direction: str
    lang: str
    n_ideas: int
    seed_arxiv_ids: tuple[str, ...]
    model: str

    def dedup_key(self, user_id: int) -> tuple:
        """Return the exact live-work identity, including explicit corpus."""
        return (user_id, self.direction, self.lang, self.n_ideas,
                self.seed_arxiv_ids, self.model)


def _materialize_iterable(values: Iterable | None, limit: int):
    if values is None or isinstance(values, (str, bytes, bytearray, dict)):
        return values
    try:
        return list(islice(iter(values), limit))
    except TypeError:
        return values


def _bounded_integer(value, *, default: int, minimum: int, maximum: int,
                     label: str) -> int:
    return int(_rb.call(
        'research_bounded_integer',
        {'value': value, 'default': default, 'minimum': minimum,
         'maximum': maximum, 'label': label},
        sanitize=True,
    ))


def normalize_research_idea_count(value) -> int:
    """Clamp requested model output to the public 3..12 idea budget."""
    return int(_rb.call('research_normalize_idea_count', {'value': value}, sanitize=True))


def normalize_research_harvest_count(value) -> int:
    """Bound corpus size independently from survey/model working-set budgets."""
    return int(_rb.call('research_normalize_harvest_count', {'value': value}, sanitize=True))


def normalize_research_seed_arxiv_ids(values) -> tuple[str, ...]:
    """Validate, version-normalize, and de-duplicate caller-supplied seeds."""
    raw = _materialize_iterable(values, MAX_RESEARCH_SEED_PAPERS + 1)
    return tuple(_rb.call('research_normalize_seed_arxiv_ids', {'value': raw}, sanitize=True))


def normalize_discovered_arxiv_ids(values) -> tuple[str, ...]:
    """Bound and sanitize untrusted search-adapter ids without failing a run."""
    raw = list(islice(iter(values), MAX_RESEARCH_SEED_PAPERS))
    return tuple(_rb.call('research_normalize_discovered_arxiv_ids', {'value': raw}, sanitize=True))


def normalize_research_request(direction, *, lang='en', n_ideas=None,
                               seed_arxiv_ids=None, model=None) -> ResearchRequest:
    """Return the one canonical request used for execution and deduplication."""
    raw_seeds = _materialize_iterable(seed_arxiv_ids, MAX_RESEARCH_SEED_PAPERS + 1)
    res = _rb.call(
        'research_normalize_request',
        {
            'direction': direction,
            'lang': lang,
            'n_ideas': n_ideas,
            'seed_arxiv_ids': raw_seeds,
            'model': model,
        },
        sanitize=True,
    )
    return ResearchRequest(
        direction=res['direction'],
        lang=res['lang'],
        n_ideas=int(res['n_ideas']),
        seed_arxiv_ids=tuple(res['seed_arxiv_ids']),
        model=res['model'],
    )


__all__ = [
    'BadRequest',
    'DEFAULT_RESEARCH_HARVEST_PAPERS', 'DEFAULT_RESEARCH_IDEAS',
    'MAX_RESEARCH_DIRECTION_CHARS', 'MAX_RESEARCH_IDEAS',
    'MAX_RESEARCH_MODEL_CHARS',
    'MAX_RESEARCH_DISCOVERY_QUERIES',
    'MAX_RESEARCH_DISCOVERY_RESULTS_PER_QUERY',
    'RESEARCH_DISCOVERY_STALE_ROUNDS',
    'MAX_RESEARCH_SEED_PAPERS', 'MIN_RESEARCH_HARVEST_PAPERS',
    'MIN_RESEARCH_IDEAS', 'ResearchRequest',
    'normalize_discovered_arxiv_ids', 'normalize_research_harvest_count',
    'normalize_research_idea_count', 'normalize_research_request',
    'normalize_research_seed_arxiv_ids',
]
