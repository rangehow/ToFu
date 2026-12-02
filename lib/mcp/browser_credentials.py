"""lib/mcp/browser_credentials.py — MCP credentials that copy the owner's browser session.

Pure credential analysis, binding normalization, RFC 2104 HMAC-SHA-256 cookie
matching, and failure-notice formatting delegate single-path to the pure-Rust
``tofu-mcp-and-tooling-cli`` engine via ``lib.tool_results._rust_bridge``.
Browser-relay I/O, vault lookups, and locked row transactions remain thin
Python orchestration.
"""

from __future__ import annotations

import base64
import os
from dataclasses import dataclass
from typing import Any

from lib.log import audit_log, get_logger
from lib.tool_results._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['RefreshOutcome', 'credential_bindings', 'failure_notice',
           'learn_bindings', 'refresh_from_browser']

_COOKIE_COMMAND_TIMEOUT_S = 10
_MAX_COOKIE_BYTES = 4096
_MIN_SESSION_ENTROPY_BITS = 64


@dataclass(frozen=True)
class RefreshOutcome:
    """Result of one ``refresh_from_browser`` call."""
    row: dict[str, Any] | None
    changed: tuple[str, ...]
    reason: str


def _env(row) -> dict[str, Any]:
    env = row.get('env') if isinstance(row, dict) else None
    return env if isinstance(env, dict) else {}


def _credential_values(row) -> dict[str, Any]:
    """``_env(row)`` with each ``vault:<entry>`` reference replaced by its value."""
    from lib.mcp.stdio_environment import vault_reference_entry
    values = {}
    for key, value in _env(row).items():
        entry = vault_reference_entry(value)
        if entry is None:
            values[key] = value
        else:
            from lib.credentials_vault import get_entry
            values[key] = get_entry(entry)
    return values


def _stored_entries(row) -> dict[str, dict]:
    stored = row.get('browser_credentials') if isinstance(row, dict) else None
    if not isinstance(stored, dict):
        return {}
    return {key: entry for key, entry in stored.items() if isinstance(entry, dict)}


def _fingerprint(value: str) -> str:
    return str(_rust_call('mcp_browser_fingerprint', {'value': value}))


def _session_like(value) -> bool:
    if not isinstance(value, str):
        return False
    return bool(_rust_call('mcp_browser_session_like', {'value': value}))


def _header_pairs(value) -> list[tuple[str, str]]:
    if not isinstance(value, str):
        return []
    pairs = _rust_call('mcp_browser_header_pairs', {'value': value})
    return [(k, v) for k, v in pairs]


def _usable(value) -> bool:
    return bool(_rust_call('mcp_browser_usable', {'value': value}))


def _host(url: str) -> str:
    return str(_rust_call('mcp_browser_host', {'url': url}))


def _same_site(left: str, right: str) -> bool:
    return bool(_rust_call('mcp_browser_same_site', {'left': left, 'right': right}))


def _normalized(entry: dict) -> dict | None:
    return _rust_call('mcp_browser_normalized', {'entry': entry})


def credential_bindings(name: str, row) -> dict[str, dict]:
    """Env key -> binding for every value of ``row`` that copies browser cookies."""
    from lib.mcp.registry import get_catalog_entry
    return _rust_call('mcp_browser_bindings_for', {
        'entry': get_catalog_entry(name),
        'row': row if isinstance(row, dict) else {},
        'values': _credential_values(row),
    })


def _devices(owner: str) -> list[dict]:
    from lib.browser.bridge_relay import RelayUnavailable
    from lib.browser.queue import get_connected_clients
    try:
        return list(get_connected_clients(owner_user_id=owner))
    except RelayUnavailable as exc:
        logger.info('[MCP] Browser bridge unreachable for credentials: %s', exc)
        return []


def _command(cmd_type: str, params: dict, *, owner: str, client_id: str):
    from lib.browser.queue import send_browser_command
    result, error = send_browser_command(
        cmd_type, params, timeout=_COOKIE_COMMAND_TIMEOUT_S,
        client_id=client_id, owner_user_id=owner)
    if error:
        logger.info('[MCP] Browser %s on %s failed: %s', cmd_type,
                    client_id[:12], str(error)[:160])
        return None
    return result


def _learning_candidates(name: str, row, skip: frozenset[str]) -> dict[str, str]:
    from lib.mcp.registry import get_catalog_entry
    pairs = _rust_call('mcp_browser_learning_candidates', {
        'bound': credential_bindings(name, row),
        'entry': get_catalog_entry(name),
        'values': _credential_values(row),
        'skip': list(skip),
    })
    return {k: v for k, v in pairs}


def _match_request(candidates: dict[str, str]) -> tuple[dict, dict]:
    """The ``match_cookies`` params and candidate id -> (env key, pair index)."""
    key_b64 = base64.b64encode(os.urandom(32)).decode('ascii')
    resp = _rust_call('mcp_browser_match_request', {
        'candidates': [[k, v] for k, v in candidates.items()],
        'key_b64': key_b64,
    })
    layout = {cid: (ek, idx) for cid, ek, idx in resp['layout']}
    return resp['params'], layout


def _bindings_from_matches(candidates, layout, matches, anchors) -> dict[str, dict]:
    """Bindings the browser's ``matches`` prove for ``candidates``."""
    return _rust_call('mcp_browser_bindings_from_matches', {
        'candidates': [[k, v] for k, v in candidates.items()],
        'layout': [[cid, key, idx] for cid, (key, idx) in layout.items()],
        'matches': matches if isinstance(matches, list) else [],
        'anchors': list(anchors),
    })


def learn_bindings(name: str, *, owner_user_id,
                   skip: frozenset[str] = frozenset()) -> frozenset[str]:
    """Learn and persist which stored values of ``name`` copy browser cookies."""
    from lib.browser.dispatch import select_owner_client
    from lib.browser.protocol import BrowserCapability
    from lib.mcp.config import load_mcp_config, update_server
    row = load_mcp_config(user_id=owner_user_id).get(name)
    if not isinstance(row, dict) or not row.get('enabled', True):
        return frozenset()
    candidates = _learning_candidates(name, row, skip)
    if not candidates:
        return frozenset()
    owner = str(owner_user_id)
    connected = _devices(owner)
    capable = [str(device.get('client_id') or '') for device in connected
               if BrowserCapability.COOKIE_MATCH.value in (device.get('capabilities') or ())]
    if not capable:
        return frozenset()
    first = select_owner_client(owner, connected)
    devices = sorted(capable, key=lambda client_id: client_id != first)
    anchors = [_host(binding['url']) for binding in credential_bindings(name, row).values()]
    request, layout = _match_request(candidates)
    learned, answered = {}, False
    for client_id in devices:
        result = _command('match_cookies', request, owner=owner, client_id=client_id)
        if not isinstance(result, dict):
            continue
        answered = True
        for env_key, binding in _bindings_from_matches(
                candidates, layout, result.get('matches'), anchors).items():
            learned.setdefault(env_key, {
                **binding, 'client_id': client_id,
                'fingerprint': _fingerprint(candidates[env_key])})
        if len(learned) == len(candidates):
            break
    if learned:
        def _bind(current):
            env, stored = _credential_values(current), _stored_entries(current)
            fresh = {key: entry for key, entry in learned.items()
                     if isinstance(env.get(key), str)
                     and _fingerprint(env[key]) == entry['fingerprint']}
            if not fresh:
                return None
            current['browser_credentials'] = {**stored, **fresh}
            return current

        update_server(name, _bind, user_id=owner_user_id)
        logger.info('[MCP] %s: %s copy browser cookies (%s)', name,
                    ', '.join(sorted(learned)),
                    ', '.join(sorted({_host(b['url']) for b in learned.values()})))
    if not answered:
        return frozenset()
    return frozenset(_fingerprint(value) for value in candidates.values())


def _browser_value(binding: dict, cookies: list) -> str | None:
    return _rust_call('mcp_browser_value', {
        'binding': binding,
        'cookies': cookies,
    })


def refresh_from_browser(name: str, *, owner_user_id) -> RefreshOutcome:
    """Copy the owner's current browser session into ``name``'s stored row."""
    from lib.browser.access import is_read_allowed
    from lib.browser.dispatch import select_owner_client
    from lib.mcp.config import load_mcp_config, update_server
    row = load_mcp_config(user_id=owner_user_id).get(name)
    if not isinstance(row, dict):
        return RefreshOutcome(None, (), 'unbound')
    bindings = credential_bindings(name, row)
    if not bindings:
        return RefreshOutcome(row, (), 'unbound')
    owner = str(owner_user_id)
    devices = _devices(owner)
    if not devices:
        return RefreshOutcome(row, (), 'no_browser')
    fresh, read_from = {}, {}
    for key, binding in bindings.items():
        if not is_read_allowed(owner, binding['url']):
            continue
        client_id = select_owner_client(owner, devices,
                                        preferred=binding.get('client_id', ''))
        params = {'url': binding['url']}
        if binding['kind'] == 'cookie':
            params['name'] = binding['name']
        cookies = _command('get_cookies', params, owner=owner, client_id=client_id)
        value = (_browser_value(binding, [c for c in cookies if isinstance(c, dict)])
                 if isinstance(cookies, list) else None)
        if value is not None:
            fresh[key], read_from[key] = value, client_id
    from lib.mcp.stdio_environment import vault_reference_entry
    raw, values = _env(row), _credential_values(row)
    stored_before = _stored_entries(row)
    changed = sorted(key for key, value in fresh.items() if values.get(key) != value)
    if not changed:
        return RefreshOutcome(row, (), 'current' if fresh else 'no_session')
    learned = {key for key in changed
               if 'fingerprint' in stored_before.get(key, {})}
    expected = {key: (raw.get(key), values.get(key)) for key in changed}
    applied: list[str] = []

    def _renew(current):
        current_env, stored = _env(current), _stored_entries(current)
        current_values = _credential_values(current)
        keys = [key for key in changed
                if (current_env.get(key), current_values.get(key)) == expected[key]]
        if not keys:
            return None
        plain = {}
        for key in keys:
            entry = vault_reference_entry(current_env.get(key))
            if entry is None:
                plain[key] = fresh[key]
            else:
                from lib.credentials_vault import set_entry
                set_entry(entry, fresh[key])
        current['env'] = {**current_env, **plain}
        for key in keys:
            entry = {**stored.get(key, {}), 'client_id': read_from[key]}
            if key in learned:
                entry['fingerprint'] = _fingerprint(fresh[key])
            stored[key] = entry
        current['browser_credentials'] = stored
        applied[:] = keys
        return current

    row = update_server(name, _renew, user_id=owner_user_id)
    if row is None:
        return RefreshOutcome(None, (), 'unbound')
    if not applied:
        return RefreshOutcome(row, (), 'current')
    audit_log('mcp_credential_refreshed', server=name, env_keys=applied,
              source='browser_cookie')
    logger.info('[MCP] Saved %s for %s from the owner\'s browser',
                ', '.join(applied), name)
    return RefreshOutcome(row, tuple(applied), 'renewed')


def failure_notice(name: str, row, *, renewed: bool, reason: str) -> str:
    """Model-facing guidance after ``name`` failed on a browser-held credential."""
    return str(_rust_call('mcp_browser_failure_notice', {
        'name': name,
        'bindings': credential_bindings(name, row),
        'renewed': bool(renewed),
        'reason': reason,
    }))
