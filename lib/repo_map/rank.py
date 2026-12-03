"""lib/repo_map/rank.py — Rust-backed PageRank importance ranking over references."""
from __future__ import annotations

from lib.log import get_logger
from .outline import RepoMap, _call, _from_wire, _to_wire

logger = get_logger(__name__)


def sumbd(repo: RepoMap, chat_rel_paths: set[str] | None = None) -> dict[str, float]:
    from . import _native_rank, _python_rank
    return _native_rank.score_with_kernel(repo, chat_rel_paths, _native_rank.available_kernel() or _python_rank)


def ensure_scores(repo: RepoMap, scores: dict[str, float]) -> dict[str, float]:
    return {_from_wire(k): v for k, v in _call('rm_ensure_scores', {'tagged_files': [_to_wire(p) for p, t in repo.tags.items() if t], 'scores': {_to_wire(k): v for k, v in scores.items()}}).items()}


def _fallback_scores(repo: RepoMap, defined_idents: set[str], references: dict[str, set[str]], defines: dict[str, set[str]]) -> dict[str, float]:
    return {_from_wire(k): v for k, v in _call('rm_fallback_scores', {'defined_idents': list(defined_idents), 'references': {k: [_to_wire(p) for p in v] for k, v in references.items()}, 'defines': {k: [_to_wire(p) for p in v] for k, v in defines.items()}}).items()}
