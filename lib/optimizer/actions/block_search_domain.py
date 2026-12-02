"""Add/remove a domain in server_config.json::search.fetch_skip_domains."""

from __future__ import annotations

import lib as _lib
from lib.config_dir import config_path as _config_path
from lib.identity import require_user_id
from lib.json_store import update_json_atomic
from lib.log import audit_log, get_logger
from lib.search.search_settings import normalise_domain as _ss_normalise_domain

logger = get_logger(__name__)
_CONFIG_FILE = _config_path('server_config.json')


def _rcall(op: str, payload: dict):
    from lib.knowledge._rust_bridge import call
    return call(op, payload)


def _normalise_domain(domain: str) -> str:
    return _ss_normalise_domain(domain)


def _reload_or_raise(ctx: str) -> None:
    try:
        _lib.reload_config()
    except Exception as e:
        logger.error('[Optimizer.block_search_domain] %s failed: %s', ctx, e, exc_info=True)
        raise


def apply(args: dict, *, owner_user_id: int) -> dict:
    owner_id = require_user_id(owner_user_id, context='optimizer action owner')
    domain = _normalise_domain(str(args.get('domain') or ''))
    if not domain or '.' not in domain:
        raise ValueError(f'invalid domain: {args.get("domain")!r}')
    ttl_days = int(args.get('ttl_days') or 7)
    outcome = {'size': 0}

    def _mutate(data):
        res = _rcall('optimizer_block_domain_mutate_apply', {'data': data, 'domain': domain})
        if res['already_present']:
            logger.info('[Optimizer.block_search_domain] %s already present — no-op', domain)
        outcome['size'] = int(res['size'])
        return res['data']

    update_json_atomic(_CONFIG_FILE, _mutate, default={}, strict=True, indent=2)
    _reload_or_raise('reload_config')
    audit_log(
        'optimizer_action', user_id=owner_id, action='block_search_domain',
        domain=domain, ttl_days=ttl_days, fetch_skip_domains_size_after=outcome['size'],
    )
    logger.info('[Optimizer.block_search_domain] applied domain=%s ttl_days=%d fetch_skip_domains=%d',
                domain, ttl_days, outcome['size'])
    return {'domain': domain, 'ttl_days': ttl_days, 'fetch_skip_domains_size_after': outcome['size']}


def revert(args: dict, *, owner_user_id: int) -> dict:
    owner_id = require_user_id(owner_user_id, context='optimizer action owner')
    domain = _normalise_domain(str(args.get('domain') or ''))
    if not domain:
        raise ValueError(f'invalid domain for revert: {args.get("domain")!r}')
    outcome = {'reverted': False, 'size': 0}

    def _mutate(data):
        res = _rcall('optimizer_block_domain_mutate_revert', {'data': data, 'domain': domain})
        if not res['changed']:
            return None
        outcome['reverted'] = True
        outcome['size'] = int(res['size'])
        return res['data']

    update_json_atomic(_CONFIG_FILE, _mutate, default={}, strict=True, indent=2)
    if outcome['reverted']:
        _reload_or_raise('reload_config on revert')
        audit_log(
            'optimizer_revert', user_id=owner_id, action='block_search_domain',
            domain=domain, fetch_skip_domains_size_after=outcome['size'],
        )
        return {'domain': domain, 'reverted': True, 'fetch_skip_domains_size_after': outcome['size']}

    audit_log('optimizer_revert', user_id=owner_id, action='block_search_domain', domain=domain, noop=True)
    return {'domain': domain, 'reverted': False, 'reason': 'not_present'}


ACTION = {
    'name': 'block_search_domain', 'auto_apply': True,
    'description': (
        "Stop fetching a domain's pages (server_config.search.fetch_skip_domains) "
        'for ttl_days (default 7); auto-reverts on expiry. Search listings and '
        'other tools still reach it.'
    ),
    'apply': apply, 'revert': revert, 'deployment_modes': frozenset({'personal'}),
}
