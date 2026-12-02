"""Page-layout report from one verified build's artifacts — Rust-backed single path."""
from __future__ import annotations

import hashlib
from pathlib import Path

from lib.paper._rust_bridge import call as _rust_call
from lib.paper.latex_layout import _parse_mediabox_height

from .contract import validate
from .errors import BuildError
from .synctex import _decoded_lines


def layout_report(build, *, source_root: Path | None = None) -> dict:
    """Return the PaperBuildLayoutV1 report for one opened, verified build."""
    receipt = build.receipt
    result = {'build_id': receipt['build_id'], 'pages': 0, 'sections': [], 'end': None}
    declared = {row['name'] for row in receipt['artifacts']}
    if receipt['status'] != 'success' or 'document.synctex.gz' not in declared:
        return validate(result, 'PaperBuildLayoutV1')
    with build.open_artifact('document.synctex.gz') as (stream, _):
        synctex_raw = ''.join(_decoded_lines(stream))

    sources: dict[str, str] = {}
    if source_root is not None and 'sources.json' in declared:
        import json
        from .sources import read_source
        with build.open_artifact('sources.json') as (stream, _):
            manifest = {row['path']: row['sha256'] for row in json.load(stream)}
        for path, sha in manifest.items():
            if not path.lower().endswith(('.tex', '.ltx')) or len(sources) >= 64:
                continue
            try:
                data = read_source(source_root, source_root / path)
            except (BuildError, OSError):
                continue
            if hashlib.sha256(data).hexdigest() != sha:
                continue
            sources[path] = data.decode('utf-8', errors='replace')

    page_height = None
    if 'document.pdf' in declared:
        with build.open_artifact('document.pdf') as (stream, _):
            chunk = stream.read(4 * 1024 * 1024)
        page_height = _parse_mediabox_height(chunk)

    log_text = None
    if 'build.log' in declared:
        with build.open_artifact('build.log') as (stream, _):
            log_text = stream.read(1024 * 1024).decode('utf-8', errors='replace')

    computed = _rust_call(
        'build_layout_compute',
        {
            'synctex_raw': synctex_raw,
            'sources': sources,
            'page_height': page_height,
            'log_text': log_text,
        },
    )
    result['pages'] = int(computed.get('pages') or 0)
    result['sections'] = computed.get('sections') or []
    result['end'] = computed.get('end')
    return validate(result, 'PaperBuildLayoutV1')


def document_layout(document: dict, build_id: str, *, owner_user_id: int,
                    scheduler=None) -> dict:
    """Open one owned build and its (optional) live source root for layout."""
    from .runtime import get_scheduler
    scheduler = scheduler or get_scheduler()
    source_root = _live_source_root(document)
    from .artifact_repository import PaperBuildArtifactRepository
    with PaperBuildArtifactRepository(owner_user_id).open_build(
            scheduler.cache, document['document_id'], build_id) as build:
        return layout_report(build, source_root=source_root)


def _live_source_root(document: dict) -> Path | None:
    source = (document or {}).get('source') or {}
    if source.get('source') != 'local':
        return None
    try:
        from .documents import _root, _safe
        root = _root(source['project_root'])
        main = _safe(root, source.get('main_file') or source['path'])
        return main.parent
    except (BuildError, OSError):
        return None
