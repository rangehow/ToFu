"""Repository scan/rank/render composition for CLI and server-owned callers."""
from __future__ import annotations

import os
from typing import Protocol

from . import outline, rank, render


class RepositoryScanner(Protocol):
    def __call__(self, root: str, *, path: str, focus: str, include_refs: bool, include_tests: bool) -> outline.RepoMap: ...


def generate_repo_map(root: str, path: str = '', focus: str = '', chat_rel_paths: set[str] | None = None, with_rank: bool = True, include_tests: bool = False, *, scanner: RepositoryScanner | None = None) -> tuple[str, dict]:
    root = os.path.abspath(root)
    if not os.path.isdir(root):
        raise NotADirectoryError(root)
    repo = (outline.scan if scanner is None else scanner)(root, path=path, focus=focus, include_refs=with_rank, include_tests=include_tests)
    scores = rank.sumbd(repo, chat_rel_paths=chat_rel_paths) if with_rank else {p: float(len(repo.tags.get(p, ()))) for p in repo.files if repo.tags.get(p)}
    return render.render_map(repo, rank.ensure_scores(repo, scores), chat_rel_paths=chat_rel_paths)
