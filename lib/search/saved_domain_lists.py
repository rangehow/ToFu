"""The two saved search URL lists: operator bans and fetch-quality skips.

Responsibility: read and write the lists persisted in the ``search`` section
of ``server_config.json``. They carry different intents and are enforced
differently:

* ``skip_domains`` — operator bans. No tool may reach a matching URL: search
  listings, fetches, browser navigation and ``run_command`` transfers are all
  refused (:mod:`lib.search.url_access`, tofu-search). Written by the Settings
  UI, the ``update_search_settings`` tool and evaluation configs.
* ``fetch_skip_domains`` — fetch-quality skips written by the Daily Optimizer
  for domains whose pages keep proving irrelevant. tofu-search spends no
  anonymous fetch on them, but they stay in search listings and every other
  tool may open them. tofu-search also skips built-in hosts whose pages yield
  no extractable text (``tofu_search.fetch.utils.NO_TEXT_DOMAINS``); those are
  never stored here.

A ``skip_domains`` list without ``skip_domains_schema`` (schema 1) predates
that split: it was the fetcher's skip list, and every writer seeded it with
the fetcher's nine built-in hosts, so those entries were defaults rather than
bans. Reading schema 1 drops exactly those nine; the next explicit write of
this list stores schema 2, after which every entry is honoured as written. A
save of an unrelated ``search`` member (for example ``gateway``) is not such a
write: it preserves the saved list and its schema, so an old list's seeded
defaults never become bans merely because another setting changed.

Entry points: :func:`saved_skip_domains`, :func:`strict_saved_skip_domains`,
:func:`store_skip_domains`, :func:`saved_fetch_skip_domains`.
Dependencies: standard library only — ``lib/__init__`` reads both lists at
import time.
"""

from __future__ import annotations

from lib.search import _rust_cli as _rc

SKIP_DOMAINS_SCHEMA_KEY = 'skip_domains_schema'
SKIP_DOMAINS_SCHEMA = 2


def saved_skip_domains(search_section) -> set:
    """Operator bans saved in a ``search`` section (Rust-backed)."""
    if not isinstance(search_section, dict) or not search_section.get('skip_domains'):
        return set()
    return set(_rc.call('host_search', {
        'action': 'saved_skip_domains',
        'search_section': search_section,
    }, sanitize=True, strict=False))


class SavedDomainListError(ValueError):
    """A saved search list cannot be interpreted under the current contract."""


def strict_saved_skip_domains(settings) -> set:
    """Read operator bans only when the saved shape is unambiguous (Rust-backed)."""
    if (isinstance(settings, dict)
            and isinstance(settings.get('search'), dict)
            and 'skip_domains' in settings['search']
            and not isinstance(settings['search']['skip_domains'], list)):
        raise SavedDomainListError('search.skip_domains must be a list of strings')
    res = _rc.call('host_search', {
        'action': 'strict_saved_skip_domains',
        'settings': settings,
    }, sanitize=True, strict=False)
    if not res.get('ok'):
        raise SavedDomainListError(res.get('error') or 'invalid saved skip_domains')
    return set(res['entries'])


def store_skip_domains(search_section: dict, entries) -> list:
    """Store operator bans in ``search_section`` under the current schema."""
    stored = sorted(set(entries))
    search_section['skip_domains'] = stored
    search_section[SKIP_DOMAINS_SCHEMA_KEY] = SKIP_DOMAINS_SCHEMA
    return stored


def saved_fetch_skip_domains(search_section) -> set:
    """Fetch-quality skips saved in a ``search`` section (Rust-backed)."""
    if not isinstance(search_section, dict) or not search_section.get('fetch_skip_domains'):
        return set()
    return set(_rc.call('host_search', {
        'action': 'saved_fetch_skip_domains',
        'search_section': search_section,
    }, sanitize=True, strict=False))


__all__ = [
    'SKIP_DOMAINS_SCHEMA', 'SKIP_DOMAINS_SCHEMA_KEY', 'SavedDomainListError',
    'saved_fetch_skip_domains', 'saved_skip_domains', 'store_skip_domains',
    'strict_saved_skip_domains',
]
