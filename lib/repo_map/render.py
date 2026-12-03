"""Render every accepted definition in a ranked repository map (Rust-backed)."""
from __future__ import annotations

from .outline import RepoMap, _call, _to_wire

_CHARS_PER_TOKEN = 3


def render_map(repo: RepoMap, file_scores: dict[str, float], chat_rel_paths: set[str] | None = None) -> tuple[str, dict]:
    res = _call('rm_render_map', {'file_scores': {_to_wire(k): v for k, v in file_scores.items()}, 'tags_by_file': {_to_wire(p): [{'name': t.name, 'line': t.line, 'signature': t.signature, 'indent': t.indent} for t in tags] for p, tags in repo.tags.items() if tags}, 'chat_rel_paths': [_to_wire(p) for p in (chat_rel_paths or ())]})
    return res['text'], res['stats']
