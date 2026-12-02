"""lib/mcp/vendored.py — registry of vendored internal MCP servers."""
from __future__ import annotations

import os
from typing import NotRequired, TypedDict

from lib.tool_results import _rust_bridge


def repo_root() -> str:
    return os.path.abspath(os.path.join(os.path.dirname(__file__), '..', '..'))


class SourceLauncher(TypedDict):
    sources: list[str]
    first_party: NotRequired[bool]
    extra_sources: NotRequired[list[str]]


VENDORED_LAUNCHERS: dict[str, SourceLauncher] = {
    'tofu-overleaf-mcp': {
        'sources': ['packages/tofu-overleaf-mcp'],
        'first_party': True,
    },
    'github-batch-mcp': {
        'sources': ['tools/github-batch-mcp', 'vendor/github-batch-mcp'],
    },
}

MCP_LAUNCHERS_CONTRACT = 'tofu.mcp-launchers/v1'


def _bundle_launchers() -> dict[str, SourceLauncher]:
    """Rows installed bundles declare in ``mcp_launchers/*.json``."""
    import json
    import logging
    from tofu_extensions import bundle_directories

    documents = []
    for directory in bundle_directories('mcp_launchers'):
        for path in sorted(directory.glob('*.json')):
            try:
                documents.append({'path': str(path), 'document': json.loads(path.read_text(encoding='utf-8'))})
            except (OSError, ValueError) as exc:
                logging.getLogger(__name__).warning(
                    '[MCP:Vendored] skipping launcher file %s: %s', path, exc)
    if not documents:
        return {}
    res = _rust_bridge.call('mcp_parse_bundle_launchers', {'documents': documents}, strict=False)
    for warning in res.get('warnings') or ():
        logging.getLogger(__name__).warning('[MCP:Vendored] %s', warning)
    return dict(res.get('rows') or {})


VENDORED_LAUNCHERS.update({name: row for name, row in _bundle_launchers().items()
                           if name not in VENDORED_LAUNCHERS})
