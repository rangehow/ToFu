"""Bounded literature discovery over injected search adapters (Rust-backed)."""
from __future__ import annotations

from itertools import islice

from lib.log import get_logger
from lib.research import _rust_bridge as _rb
from lib.research.contracts import (
    MAX_RESEARCH_DISCOVERY_QUERIES,
    MAX_RESEARCH_DISCOVERY_RESULTS_PER_QUERY,
    MAX_RESEARCH_SEED_PAPERS,
    RESEARCH_DISCOVERY_STALE_ROUNDS,
)

logger = get_logger(__name__)

MAX_CITATION_CALLS = 8
CITATION_CALLS_PER_TARGET = 0.13
MAX_CITATION_DEPTH = 2
MAX_CORE_PAPERS = 12


def query_families(direction: str) -> list[dict]:
    """Keep the exact query and add explicitly scoped competing perspectives."""
    return _rb.call('research_query_families', {'direction': direction})


def max_citation_calls(target: int) -> int:
    """Graph-call budget for a corpus target; floor stays the baseline budget."""
    return int(_rb.call('research_max_citation_calls', {'target': int(target)}))


def discover_corpus(query: str, *, target: int, search, abort_check=None,
                    citation_search=None, on_progress=None) -> dict:
    """Bound metadata and real graph expansion independently; never infer novelty."""
    target = max(0, min(MAX_RESEARCH_SEED_PAPERS, int(target)))
    citation_budget = max_citation_calls(target)
    owner = getattr(search, '__self__', None)
    if citation_search is None:
        citation_search = getattr(owner, 'citation_search', None)

    handle = int(_rb.call('research_discovery_create', {'query': query, 'target': target}))
    gen = _rb.daemon_generation()
    rounds: list[dict] = []
    stale, graph_calls = 0, 0
    stop_reason = 'query_budget'
    aborted = lambda: bool(abort_check and abort_check())

    def corpus_count() -> int:
        return int(_rb.call('research_discovery_count', {'handle': handle}))

    def report(round_receipt: dict) -> None:
        if on_progress and not aborted():
            try:
                on_progress({
                    'type': 'search_round',
                    'stage': 'harvest',
                    'round': dict(round_receipt),
                    'counts': {'discovered': corpus_count()},
                })
            except Exception as exc:
                logger.debug('[Discovery] progress observer dropped: %s', exc)

    try:
        families = query_families(query)
        if target <= MAX_RESEARCH_DISCOVERY_RESULTS_PER_QUERY:
            families = families[:1]
        seed_target = max(1, target // 2) if citation_search and target else target
        for planned in families:
            if aborted():
                stop_reason = 'aborted'
                break
            cur_count = corpus_count()
            limit = min(MAX_RESEARCH_DISCOVERY_RESULTS_PER_QUERY, seed_target - cur_count)
            if limit <= 0:
                stop_reason = 'corpus_budget' if cur_count >= target else 'seed_budget'
                break
            count = added = 0
            error = ''
            try:
                for hit in islice(iter(search(planned['query'], max_results=limit) or ()), limit):
                    if aborted():
                        stop_reason = 'aborted'
                        break
                    count += 1
                    _, new = _rb.call(
                        'research_discovery_accept',
                        {
                            'handle': handle,
                            'hit': hit,
                            'provenance': dict(planned, operation='search', depth=0),
                        },
                        sanitize=True,
                    )
                    added += int(bool(new))
            except InterruptedError:
                stop_reason = 'aborted'
            except Exception as exc:
                logger.debug('discovery round failed for %r: %s',
                             planned['query'], type(exc).__name__)
                error = type(exc).__name__
            rounds.append(dict(planned, retrieved=count, new_ids=added, error=error))
            report(rounds[-1])
            if stop_reason == 'aborted':
                break
            if corpus_count() >= target:
                stop_reason = 'corpus_budget'
                break
            stale = stale + 1 if added == 0 and not error else 0
            if stale >= RESEARCH_DISCOVERY_STALE_ROUNDS:
                stop_reason = 'diminishing_discovery'
                break

        if citation_search and stop_reason != 'aborted' and corpus_count() < target:
            stop_reason = 'graph_exhausted'
            while graph_calls < citation_budget and corpus_count() < target:
                if aborted():
                    stop_reason = 'aborted'
                    break
                core = _rb.call('research_discovery_next_graph_core', {'handle': handle})
                if core is None:
                    break
                for direction in ('references', 'citations'):
                    if aborted():
                        stop_reason = 'aborted'
                        break
                    cur_count = corpus_count()
                    if graph_calls >= citation_budget or cur_count >= target:
                        break
                    graph_calls += 1
                    count = added = 0
                    error = ''
                    limit = min(MAX_RESEARCH_DISCOVERY_RESULTS_PER_QUERY, target - cur_count)
                    try:
                        hits = citation_search(dict(core), direction=direction, max_results=limit)
                        for hit in islice(iter(hits or ()), limit):
                            if aborted():
                                stop_reason = 'aborted'
                                break
                            count += 1
                            key, new = _rb.call(
                                'research_discovery_accept',
                                {
                                    'handle': handle,
                                    'hit': hit,
                                    'provenance': {
                                        'operation': direction,
                                        'parent_id': core['paper_id'],
                                        'depth': core['depth'] + 1,
                                    },
                                },
                                sanitize=True,
                            )
                            added += int(bool(new))
                            if key:
                                _rb.call(
                                    'research_discovery_add_citation_edge',
                                    {
                                        'handle': handle,
                                        'parent_raw': core['paper_id'],
                                        'key': key,
                                        'direction': direction,
                                    },
                                )
                    except InterruptedError:
                        stop_reason = 'aborted'
                    except Exception as exc:
                        logger.debug('citation %s round failed for %s: %s',
                                     direction, core['paper_id'], type(exc).__name__)
                        error = type(exc).__name__
                    rounds.append({
                        'family': direction,
                        'parent_id': core['paper_id'],
                        'retrieved': count,
                        'new_ids': added,
                        'error': error,
                    })
                    report(rounds[-1])
                    if stop_reason == 'aborted':
                        break
                if stop_reason == 'aborted':
                    break
            if stop_reason != 'aborted':
                stop_reason = (
                    'corpus_budget' if corpus_count() >= target else
                    'graph_budget' if graph_calls >= citation_budget else 'graph_exhausted'
                )

        try:
            statuses = (
                list(islice(owner.status_snapshot(), 64))
                if callable(getattr(owner, 'status_snapshot', None)) else []
            )
        except Exception as exc:
            logger.debug('source status snapshot unavailable: %s', type(exc).__name__)
            statuses = [{
                'source': 'discovery',
                'operation': 'status_snapshot',
                'status': 'unavailable',
                'error': type(exc).__name__,
            }]

        return _rb.call(
            'research_discovery_finalize',
            {
                'handle': handle,
                'rounds': rounds,
                'statuses': statuses,
                'graph_calls': graph_calls,
                'graph_enabled': bool(citation_search),
                'stop_reason': stop_reason,
            },
            sanitize=True,
        )
    finally:
        _rb.queue_drop('research_discovery_drop', {'handle': handle}, gen)
