"""lib/mcp/registry.py — Curated catalog of popular MCP servers."""

from __future__ import annotations

import importlib.util
import json
import os
import threading
from typing import TypedDict

from lib.log import get_logger
from lib.tool_results import _rust_bridge

logger = get_logger(__name__)

_PROJECT_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
_GITHUB_BATCH_PATH = os.path.join(_PROJECT_ROOT, 'tools', 'github-batch-mcp')
_COMPANION_SKILLS_ROOT = os.path.join(
    os.path.dirname(os.path.abspath(__file__)), 'companion_skills')


class EnvSpec(TypedDict, total=False):
    key: str
    label: str
    hint: str
    required: bool
    secret: bool
    type: str
    options: list
    obtain_url: str
    obtain_steps: list
    browser_cookie: dict


class CatalogEntry(TypedDict, total=False):
    id: str
    name: str
    description: str
    icon: str
    category: str
    command: str
    args: list[str]
    transport: str
    endpoint: str
    headers: dict[str, str]
    env_specs: list[EnvSpec]
    url: str
    tags: list[str]
    featured: bool
    internal_only: bool
    health_probe: dict
    aliases: list[str]
    document_url_prefixes: list[str]
    companion_skill: str
    document_reader: dict
    read_only_tools: tuple[str, ...]


CAT_DEV = 'Development'
CAT_DATA = 'Data & DB'
CAT_COMMS = 'Communication'
CAT_SEARCH = 'Search & Web'
CAT_PROD = 'Productivity'
CAT_DEVOPS = 'DevOps'
CAT_FINANCE = 'Finance'
CAT_DESIGN = 'Design'
CAT_RESEARCH = 'Science & Research'
CAT_LOCAL_CN = 'Local Life & Travel (China)'
CAT_OTHER = 'Other'
CAT_CUSTOM = 'Custom'

CATEGORIES = [
    CAT_DEV, CAT_DATA, CAT_COMMS, CAT_SEARCH,
    CAT_PROD, CAT_DEVOPS, CAT_FINANCE, CAT_DESIGN, CAT_RESEARCH,
    CAT_LOCAL_CN, CAT_OTHER, CAT_CUSTOM,
]

_OPENSOURCE_BUILD = os.environ.get('TOFU_OPENSOURCE_BUILD', '1').strip().lower() in {
    '1', 'true', 'yes', 'on',
}


def is_opensource_build() -> bool:
    """True when running an opensource build (internal_only entries hidden)."""
    return _OPENSOURCE_BUILD


def _load_builtin_catalog() -> list[CatalogEntry]:
    rows = _rust_bridge.call('mcp_builtin_catalog', {'github_batch_path': _GITHUB_BATCH_PATH})
    for row in rows:
        if isinstance(row.get('read_only_tools'), list):
            row['read_only_tools'] = tuple(row['read_only_tools'])
    return rows


CATALOG: list[CatalogEntry] = _load_builtin_catalog()
MCP_CATALOG_CONTRACT = 'tofu.mcp-catalog/v1'


def _bundle_catalog_entries(core_ids: set[str]) -> list[CatalogEntry]:
    """Entries installed bundles declare in ``mcp_catalog/*.json``."""
    from tofu_extensions import bundle_directories
    documents = []
    for directory in bundle_directories('mcp_catalog'):
        for path in sorted(directory.glob('*.json')):
            try:
                document = json.loads(path.read_text(encoding='utf-8'))
            except (OSError, ValueError) as exc:
                logger.warning('[MCP:Registry] skipping catalog file %s: %s', path, exc)
                continue
            documents.append({'path': str(path), 'document': document})
    if not documents:
        return []
    res = _rust_bridge.call('mcp_parse_bundle_catalog', {
        'documents': documents,
        'core_ids': sorted(core_ids),
    }, strict=False)
    for warning in res.get('warnings') or ():
        logger.warning('[MCP:Registry] %s', warning)
    return list(res.get('entries') or ())


CATALOG.extend(_bundle_catalog_entries({entry['id'] for entry in CATALOG}))

_CATALOG_INDEX: dict[str, CatalogEntry] = {e['id']: e for e in CATALOG}
_catalog_mtime: float = 0.0
_catalog_reload_lock = threading.Lock()


def _registry_path() -> str:
    return os.path.abspath(__file__)


def _reload_catalog_if_changed() -> None:
    """Rebuild ``CATALOG``/``_CATALOG_INDEX`` in place if this file changed."""
    global _catalog_mtime
    path = _registry_path()
    try:
        mtime = os.path.getmtime(path)
    except OSError as e:
        logger.debug('[MCP:Registry] catalog stat failed (%s) — keeping last-good', e)
        return
    if mtime <= _catalog_mtime:
        return
    with _catalog_reload_lock:
        try:
            mtime = os.path.getmtime(path)
        except OSError as e:
            logger.debug('[MCP:Registry] catalog re-stat under lock failed (%s)', e)
            return
        if mtime <= _catalog_mtime:
            return
        try:
            spec = importlib.util.spec_from_file_location(f'{__name__}__hotreload', path)
            fresh_mod = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(fresh_mod)
            fresh_catalog = list(getattr(fresh_mod, 'CATALOG', []) or [])
            if not fresh_catalog:
                raise ValueError('reloaded CATALOG is empty')
        except Exception as e:
            logger.warning('[MCP:Registry] catalog reload failed (keeping last-good): %s', e)
            _catalog_mtime = mtime
            return
        before = {e['id'] for e in CATALOG}
        CATALOG[:] = fresh_catalog
        _CATALOG_INDEX.clear()
        _CATALOG_INDEX.update({e['id']: e for e in CATALOG})
        _catalog_mtime = mtime
        added = sorted({e['id'] for e in CATALOG} - before)
        if added:
            logger.info('[MCP:Registry] catalog hot-reloaded: +%d new card(s) %s',
                        len(added), ', '.join(added))


try:
    _catalog_mtime = os.path.getmtime(_registry_path())
except OSError as e:
    logger.debug('[MCP:Registry] catalog baseline stat failed (%s)', e)
    _catalog_mtime = 0.0


def get_catalog() -> list[CatalogEntry]:
    """Return the curated catalog."""
    _reload_catalog_if_changed()
    if _OPENSOURCE_BUILD:
        return [e for e in CATALOG if not e.get('internal_only')]
    return CATALOG


def get_catalog_entry(server_id: str) -> CatalogEntry | None:
    """Look up a single catalog entry by ID."""
    _reload_catalog_if_changed()
    entry = _CATALOG_INDEX.get(server_id)
    if entry is not None and _OPENSOURCE_BUILD and entry.get('internal_only'):
        return None
    return entry


def obtain_credential_spec(entry: CatalogEntry | None) -> EnvSpec | None:
    """Return the entry's first required credential that has a token page."""
    if not entry:
        return None
    return _rust_bridge.call('mcp_obtain_credential_spec', {'entry': entry}, strict=False)


def companion_skill_dir(entry: CatalogEntry | None) -> str | None:
    """Return the in-tree companion skill package of a catalog entry, if any."""
    name = str((entry or {}).get('companion_skill') or '')
    if not name or os.path.basename(name) != name or name.startswith('.'):
        return None
    package = os.path.join(_COMPANION_SKILLS_ROOT, name)
    return package if os.path.isfile(os.path.join(package, 'SKILL.md')) else None


def reviewed_read_only_tools(server_id: str, server_config) -> frozenset[str]:
    """Return the catalog's reviewed pure-read tool names for one server."""
    entry = get_catalog_entry(server_id)
    if not entry or not isinstance(server_config, dict):
        return frozenset()
    names = _rust_bridge.call('mcp_reviewed_read_only_tools', {
        'entry': entry,
        'server_config': server_config,
    }, strict=False)
    return frozenset(names or ())


def build_server_config(server_id: str, env_values: dict[str, str] | None = None) -> dict | None:
    """Build an MCPServerConfig from a catalog entry + user-provided env values."""
    entry = get_catalog_entry(server_id)
    if entry is None:
        logger.warning('[MCP:Registry] Unknown server_id: %s', server_id)
        return None
    res = _rust_bridge.call('mcp_build_server_config', {
        'entry': entry,
        'env_values': env_values or {},
    }, strict=False)
    for key in res.get('missing_required') or ():
        logger.warning('[MCP:Registry] Missing required env var %s for server %s', key, server_id)
    return dict(res['config'])
