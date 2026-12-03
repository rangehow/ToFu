"""Lazy optional `tofu_repo_kernel` selection with Rust CSR graph assembly."""
from functools import lru_cache

from .outline import _call, _from_wire, _to_wire

_reference_count_fallback_logged = False


@lru_cache(maxsize=1)
def available_kernel():
    try:
        from tofu_repo_kernel import ABI_VERSION, load_kernel
        return load_kernel() if ABI_VERSION == 1 else None
    except (ImportError, OSError, ValueError, KeyError, AttributeError, TypeError):
        return None


def score_with_kernel(repo, chat_rel_paths, kernel):
    from . import _python_rank
    payload = {'definitions': {k: [_to_wire(p) for p in v] for k, v in repo.definitions.items()}, 'references': {k: [_to_wire(p) for p in v] for k, v in repo.references.items()}, 'chat_rel_paths': [_to_wire(p) for p in (chat_rel_paths or ())]}
    try:
        if kernel is _python_rank:
            return {_from_wire(k): v for k, v in _call('rm_sumbd_score', payload).items()}
        if (graph := _call('rm_build_rank_graph', payload)).get('empty'):
            return {}
        values = kernel.solve(graph['offsets'], graph['targets'], graph['weights'], graph['personal'])
    except (RuntimeError, ValueError) as exc:
        return _reference_count_fallback(repo, exc)
    return {_from_wire(p): values[i] * (0.2 if t else 1.0) for p, i, t in graph['file_nodes']}


def _reference_count_fallback(repo, exc):
    global _reference_count_fallback_logged
    from .rank import _fallback_scores, logger
    if _reference_count_fallback_logged:
        logger.debug('[repo_map] PageRank failed again (%s: %s); using reference counts', type(exc).__name__, exc)
    else:
        _reference_count_fallback_logged = True
        logger.warning('[repo_map] PageRank failed (%s: %s); repository ranking degrades to reference counts. Later failures in this process log at debug.', type(exc).__name__, exc)
    return _fallback_scores(repo, set(repo.definitions), repo.references, repo.definitions)
