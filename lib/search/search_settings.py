"""lib/search/search_settings.py — Owner of the saved search setting: the operator URL blocklist.

Search and fetch limits (results per search, page sizes, timeouts, download
size) are fixed tofu-search defaults owned by ``tofu_search.config``; there is
no host tuning layer. The only saved, user-adjustable search behaviour is
``skip_domains``: operator bans, URLs no assistant tool may reach. Entries are
hosts (``example.com``, including subdomains) or host+path prefixes
(``example.com/private``); a ``*`` path segment matches one segment. Matching
is owned by :mod:`lib.search.url_blocklist`; the saved schema, and the
Daily Optimizer's separate fetch-quality skips, by
:mod:`lib.search.saved_domain_lists`. Operator rules retain the same spelling
and scope whether entered through the tool or Settings:

  * **The ``update_search_settings`` agent tool** blocks/unblocks a domain
    through :func:`apply_updates` — validated, persisted, hot-reloaded and
    audit-logged; called with no changes it is a pure read.
  * **The Daily Optimizer** (``block_search_domain`` action) reuses
    :func:`normalise_domain` for its fetch-quality skips.
  * **The Settings UI** saves the same ``search.skip_domains`` list through
    ``routes/config.py``.
"""

from __future__ import annotations

import threading

import lib as _lib
from lib.config_dir import config_path as _config_path
from lib.json_store import JsonStoreReadError, update_json_atomic
from lib.log import audit_log, get_logger
from lib.search import _rust_cli as _rc
from lib.search.saved_domain_lists import saved_skip_domains, store_skip_domains

logger = get_logger(__name__)

_CONFIG_FILE = _config_path('server_config.json')
_APPLY_LOCK = threading.Lock()

ADJUSTABLE_KEYS = ('block_domain', 'unblock_domain')


def normalise_domain(domain: str) -> str:
    """Legacy fetch-quality domain normaliser (scheme/www/port stripped, Rust-backed)."""
    return _rc.call('host_search', {
        'action': 'normalise_domain',
        'domain': str(domain or ''),
    })


def read_effective() -> dict:
    """The operator blocklist in force RIGHT NOW."""
    return {'skip_domains': sorted(getattr(_lib, 'SKIP_DOMAINS', set()))}


def apply_updates(changes: dict) -> dict:
    """Validate, persist, and hot-apply blocklist changes.

    Args:
        changes: ``block_domain`` / ``unblock_domain`` → one host or a list of
          entries, preserving the operator's spelling and scope. Any other key is
          rejected: search limits are fixed defaults, not settings.

    Returns:
        ``{'ok', 'applied', 'errors', 'effective'}`` where ``applied`` maps
        each alias to the stored domains and ``effective`` is the post-change
        :func:`read_effective` snapshot. With NO changes the function is a
        pure read (nothing written, no reload, no audit).
    """
    with _APPLY_LOCK:
        return _apply_updates_locked(changes)


def _apply_updates_locked(changes: dict) -> dict:
    """Persist and hot-apply one blocklist update in commit order (Rust-backed)."""
    changes = dict(changes or {})
    result = {'ok': True, 'applied': {}, 'errors': {},
              'effective': read_effective()}

    plan = _rc.call('host_search', {
        'action': 'plan_settings_updates',
        'changes': changes,
    }, sanitize=True, strict=False)
    domains_to_block: list[str] = list(plan.get('domains_to_block') or ())
    domains_to_unblock: list[str] = list(plan.get('domains_to_unblock') or ())
    result['errors'].update(plan.get('errors') or {})

    if not domains_to_block and not domains_to_unblock:
        if result['errors']:
            result['ok'] = False
            logger.warning('[SearchSettings] apply rejected: %s', result['errors'])
        return result   # pure read when called with no changes at all

    # ── Persist into server_config.json (locked field-level merge) ──
    def _mutate(data):
        if not isinstance(data, dict):
            raise JsonStoreReadError(
                'server_config.json is not a JSON object')
        search_cfg = data.get('search')
        if not isinstance(search_cfg, dict):
            search_cfg = {}
            data['search'] = search_cfg
        current = _rc.call('host_search', {
            'action': 'mutate_skip_domains',
            'current': sorted(saved_skip_domains(search_cfg)),
            'to_block': domains_to_block,
            'to_unblock': domains_to_unblock,
        })
        store_skip_domains(search_cfg, current)
        if domains_to_block:
            result['applied']['block_domain'] = sorted(set(domains_to_block))
        if domains_to_unblock:
            result['applied']['unblock_domain'] = sorted(set(domains_to_unblock))
        return data

    try:
        update_json_atomic(
            _CONFIG_FILE, _mutate, default={}, strict=True, indent=2)
    except Exception as e:
        logger.error('[SearchSettings] persist failed: %s', e, exc_info=True)
        result['ok'] = False
        result['errors']['persist'] = str(e)
        return result

    # ── Hot-apply (re-reads the file, updates lib.*, re-syncs tofu-search) ──
    try:
        _lib.reload_config()
    except Exception as e:
        logger.error('[SearchSettings] reload_config failed: %s', e, exc_info=True)
        result['ok'] = False
        result['errors']['reload'] = str(e)
        return result

    result['effective'] = read_effective()
    audit_log('search_settings_update',
              applied=result['applied'],
              rejected=result['errors'] or None,
              skip_domains_size=len(result['effective']['skip_domains']))
    logger.info('[SearchSettings] applied=%s errors=%s', result['applied'],
                result['errors'] or 'none')
    return result
