"""lib/search/search_gateway.py — Search-gateway settings: catalog, persistence, key.

A search gateway is one keyed endpoint fronting several commercial search APIs
(tofu-search ``search/engines/gateway.py`` speaks its wire protocol). This
module owns the host side of that capability:

* **Catalog** — gateway descriptions (endpoint, key label, selectable sources)
  merged by ``id`` from ``bundles/*/search_gateways/*.json`` and then
  ``<config_path>/search_gateways/*.json``. Company endpoints live only in
  release-tiered bundles, so the core tree ships no gateway at all.
* **Persisted shape** — ``server_config.json`` ``search.gateway`` holds
  ``{enabled, id, endpoint?, sources, full_content, free_engines,
  credential_vault}`` and never a plaintext key.
* **Key** — the credentials vault entry ``search_gateway_key``; the Settings UI
  sees only ``has_key`` and a hint.
* **Engine projection** — :func:`engine_settings` produces the tofu-search
  ``configure()`` fields; a disabled or keyless gateway yields an inactive one.

Alternatives rejected: reusing the gateway's model-provider key from
model-routing v2 (that aggregate releases plaintext only for one outbound
model-credential resolution, so search would cross its authority boundary),
and a plaintext key in ``server_config.json`` (exports and backups carry it).

TODO(enterprise): the gateway key and settings are deployment-wide, like the
rest of ``server_config.json`` ``search``; per-tenant billing needs an
owner-scoped credential passed per request instead.
"""

from __future__ import annotations

import json
from pathlib import Path

from lib.config_dir import config_path
from lib.error_envelope import BadRequest
from lib.log import get_logger
from lib.search import _rust_cli as _rc

logger = get_logger(__name__)

__all__ = [
    'FREE_ENGINE_POLICIES',
    'SEARCH_GATEWAY_VAULT_ENTRY',
    'catalog_payload',
    'engine_settings',
    'load_gateway_catalog',
    'prepare_gateway_update',
    'public_gateway_settings',
    'store_gateway_key',
]

SEARCH_GATEWAY_VAULT_ENTRY = 'search_gateway_key'
FREE_ENGINE_POLICIES = ('fallback', 'free_first', 'parallel', 'off')


def _valid_endpoint(value) -> str:
    return _rc.call('host_search', {
        'action': 'gateway_valid_endpoint',
        'value': str(value or ''),
    })


def _normalize_catalog_entry(raw) -> dict:
    return _rc.call('host_search', {
        'action': 'gateway_normalize_catalog_entry',
        'raw': raw,
    }, sanitize=True, strict=False)


def _catalog_directories() -> list[Path]:
    from tofu_extensions import bundle_directories
    directories = bundle_directories('search_gateways')
    directories.append(Path(config_path('search_gateways')))
    return directories


def load_gateway_catalog() -> dict[str, dict]:
    """Return gateway descriptions by id; later layers win, bad files are skipped."""
    catalog: dict[str, dict] = {}
    for directory in _catalog_directories():
        if not directory.is_dir():
            continue
        for path in sorted(directory.glob('*.json')):
            try:
                entry = _normalize_catalog_entry(json.loads(path.read_text(encoding='utf-8')))
            except (OSError, ValueError) as exc:
                logger.warning('[SearchGateway] skipping gateway description %s: %s',
                               path.name, exc)
                continue
            catalog[entry['id']] = entry
    return catalog


def catalog_payload() -> list[dict]:
    """Catalog entries for the Settings UI, ordered by id."""
    catalog = load_gateway_catalog()
    return [catalog[key] for key in sorted(catalog)]


def _saved_gateway(saved_search) -> dict:
    gateway = saved_search.get('gateway') if isinstance(saved_search, dict) else None
    return gateway if isinstance(gateway, dict) else {}


def _vault_key() -> str:
    from lib.credentials_vault import get_entry
    return get_entry(SEARCH_GATEWAY_VAULT_ENTRY) or ''


def _vault_hint() -> str:
    from lib.credentials_vault import list_entries
    for entry in list_entries():
        if entry.get('name') == SEARCH_GATEWAY_VAULT_ENTRY:
            return str(entry.get('hint') or '')
    return ''


def prepare_gateway_update(incoming) -> tuple[dict, str]:
    """Validate a Settings payload via Rust; return ``(persisted_shape, new_plaintext_key)``."""
    catalog_ids = list(load_gateway_catalog()) if isinstance(incoming, dict) else []
    res = _rc.call('host_search', {
        'action': 'gateway_prepare_update',
        'incoming': incoming,
        'catalog_ids': catalog_ids,
    }, sanitize=True, strict=False)
    if not res.get('ok'):
        field = res.get('field')
        if field is not None:
            raise BadRequest(res['error'], field=field)
        raise BadRequest(res['error'])
    return res['persisted'], res['api_key']


def store_gateway_key(key: str) -> None:
    """Encrypt the gateway key into the credentials vault.

    Raises:
        BadRequest: the vault rejects the value.
    """
    from lib.credentials_vault import set_entry
    set_entry(SEARCH_GATEWAY_VAULT_ENTRY, key, note='search gateway API key')


def public_gateway_settings(saved_search) -> dict:
    """The Settings UI projection: saved choices plus key presence, never the key."""
    return _rc.call('host_search', {
        'action': 'gateway_public_settings',
        'saved_search': saved_search,
        'hint': _vault_hint(),
    }, sanitize=True, strict=False)


def engine_settings(saved_search) -> dict:
    """tofu-search ``configure()`` fields for the saved gateway (Rust-backed)."""
    gateway = _saved_gateway(saved_search)
    catalog_endpoint = None
    vault_key = ''
    if gateway.get('enabled') and gateway.get('sources'):
        entry = load_gateway_catalog().get(str(gateway.get('id') or ''))
        if entry:
            catalog_endpoint = entry['endpoint']
        vault_key = _vault_key()
    res = _rc.call('host_search', {
        'action': 'gateway_engine_settings',
        'saved_search': saved_search,
        'catalog_endpoint': catalog_endpoint,
        'vault_key': vault_key,
    }, sanitize=True, strict=False)
    if res.get('inactive_reason'):
        logger.warning('[SearchGateway] enabled gateway %r is inactive: %s',
                       gateway.get('id') or 'custom', res['inactive_reason'])
    return res['settings']
