"""Fail closed before dispatch when browser request policy cannot be enforced (Rust-backed)."""
from __future__ import annotations

from lib.browser import _rust_bridge
from lib.config_dir import config_path
from lib.json_store import read_json
from lib.search.saved_domain_lists import strict_saved_skip_domains

_REFUSAL = (
    'browser_policy_unenforceable: Browser command unavailable while '
    'search.skip_domains is configured or cannot be read: this browser bridge '
    'cannot guarantee blocking redirects and subresources before requests. '
    'Direct HTTP fetching remains subject to its own operator-ban enforcement; '
    'do not bypass the operator ban using another transport.'
)


def _effective_operator_bans():
    """Read saved policy at the queue owner, including explicit runtime overrides."""
    import lib
    saved = read_json(config_path('server_config.json'), default={}, strict=True)
    persisted = strict_saved_skip_domains(saved)
    prior = getattr(lib, '_SAVED_CONFIG', {})
    prior_bans = strict_saved_skip_domains(prior)
    current_raw = getattr(lib, 'SKIP_DOMAINS', ())
    if (not isinstance(current_raw, (set, frozenset, list, tuple))
            or any(not isinstance(entry, str) for entry in current_raw)):
        raise ValueError('in-memory search.skip_domains is invalid')
    current = set(current_raw)
    return persisted | (current if current != prior_bans else set())


def browser_command_policy_refusal(command_type):
    """Return an explicit unavailable reason, never a guessed HTTP status."""
    if not isinstance(command_type, str):
        return _REFUSAL
    passive = _rust_bridge.call('queue_is_passive_command', {'command_type': command_type})
    if passive is True:
        return None
    if passive is None:
        return _REFUSAL
    try:
        return _REFUSAL if _effective_operator_bans() else None
    except Exception:
        return _REFUSAL
