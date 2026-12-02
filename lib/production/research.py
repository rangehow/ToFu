"""Time-aware, URL-grounded research shared by production capabilities (Rust-backed)."""

from __future__ import annotations

from datetime import datetime
from itertools import islice

from lib.log import get_logger
from lib.production.concurrency import production_executor
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = [
    'RESEARCH_RESUME_TTL_S', 'current_fact_errors',
    'evidence_checkpoint_version',
    'format_research_cards', 'gate_research_bundle',
    'research_topic', 'summarise_current_signals',
]

RESEARCH_RESUME_TTL_S = 6 * 60 * 60
_MAX_RESULTS_PER_LANE = 12


def evidence_checkpoint_version(*, freshness: str) -> str:
    return _rust_call('production.research.checkpoint_version', {'freshness': freshness})


def _query_specs(topic: str, *, current_freshness: str) -> list[dict]:
    return _rust_call('production.research.plan',
                      {'topic': topic, 'current_freshness': current_freshness})['specs']


def _search_lane(search_fn, topic: str, spec: dict) -> tuple[list, str]:
    try:
        results = search_fn(
            spec['query'], max_results=_MAX_RESULTS_PER_LANE,
            user_question=topic,
            freshness=spec['freshness'], deepen=spec.get('deepen', False))
        return list(islice(results or (), _MAX_RESULTS_PER_LANE)), ''
    except Exception as exc:
        logger.warning('[Production:research] lane=%s query=%r failed: %s',
                       spec['lane'], spec['query'], exc)
        return [], f'{type(exc).__name__}: {exc}'


def summarise_current_signals(cards: list[dict]) -> dict:
    return _rust_call('production.research.summarise_current_signals',
                      {'cards': cards or []}, sanitize=True)


def research_topic(topic: str, *, max_cards: int = 12,
                   current_freshness: str = 'month',
                   fallback_unfiltered_current: bool = False,
                   search_fn=None) -> dict:
    as_of = datetime.now().astimezone().isoformat(timespec='seconds')
    plan = _rust_call('production.research.plan',
                      {'topic': topic, 'current_freshness': current_freshness})
    subject, specs = plan['subject'], plan['specs']
    try:
        if search_fn is None:
            from lib.search.search_runtime import ensure_search_runtime
            search_fn = ensure_search_runtime().perform_web_search
        with production_executor(name='production-research') as pool:
            futures = {spec['lane']: pool.submit(_search_lane, search_fn, topic, spec)
                       for spec in specs}
            lane_results = {
                spec['lane']: {'raw': res[0], 'error': res[1]}
                for spec in specs
                for res in (futures[spec['lane']].result(),)
            }
    except Exception as exc:
        logger.warning('[Production:research] fan-out failed for %r: %s', topic, exc)
        return _rust_call('production.research.degraded_bundle', {
            'topic': topic, 'subject': subject, 'as_of': as_of,
            'specs': specs, 'current_freshness': current_freshness, 'reason': str(exc),
        })

    payload = {
        'topic': topic, 'subject': subject, 'as_of': as_of,
        'max_cards': max_cards, 'current_freshness': current_freshness,
        'fallback_unfiltered_current': bool(fallback_unfiltered_current),
        'specs': specs, 'lane_results': lane_results,
    }
    res = _rust_call('production.research.assemble', payload, sanitize=True)
    if res['needs_fallback']:
        logger.info('[Production:research] %s-fresh current lane gave %d '
                    'card(s); retrying without freshness',
                    res['freshness'], res['fresh_count'])
        fb_raw, fb_err = _search_lane(search_fn, topic, res['fallback_spec'])
        res = _rust_call('production.research.assemble', {
            **payload, 'current_fallback': {'raw': fb_raw, 'error': fb_err},
        }, sanitize=True)

    bundle = res['bundle']
    logger.info('[Production:research] %r → %d card(s), current=%d, freshness=%s, lanes=%s',
                topic, len(bundle['cards']), len(bundle['current_signals']['status_source_ids']),
                bundle['freshness_used'], res['lane_summary'])
    return bundle


def gate_research_bundle(artifact: dict) -> list[str]:
    return _rust_call('production.research.gate_bundle',
                      {'artifact': artifact}, sanitize=True)


def format_research_cards(research: dict) -> str:
    return _rust_call('production.research.format_cards',
                      {'research': research}, sanitize=True)


def current_fact_errors(research: dict, text: str, *, cited_ids=None) -> list[str]:
    return _rust_call('production.research.current_fact_errors', {
        'research': research, 'text': text or '',
        'cited_ids': list(cited_ids) if cited_ids is not None else None,
    }, sanitize=True)
