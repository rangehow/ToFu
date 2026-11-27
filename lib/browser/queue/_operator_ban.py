"""Fail closed before dispatch when browser request policy cannot be enforced.

The authenticated bridge owner reads the one persisted operator ban. The
current extension cannot associate service-worker network requests with a
particular command; an empty caller-supplied list or claimed capability is not
proof of enforcement. No browser request is issued by this module.
"""
from __future__ import annotations

from lib.config_dir import config_path
from lib.json_store import read_json
from lib.search.saved_domain_lists import saved_skip_domains

# Explicitly safe commands do not initiate navigation, execute arbitrary page
# code, trigger page interaction or start downloads. Unknown commands fail
# closed. Cleanup remains available even if the settings store is unreadable.
_PASSIVE_COMMANDS = frozenset({
    'list_tabs', 'read_tab', 'get_cookies', 'match_cookies',
    'get_history', 'get_bookmarks', 'close_tab', 'get_interactive_elements',
    'wait_for_element', 'summarize_page', 'page_state', 'page_snapshot',
    'network_capture_start', 'network_capture_stop', 'wait_download', 'notify',
})

_REFUSAL = (
    'browser_policy_unenforceable: Browser command unavailable while '
    'search.skip_domains is configured or cannot be read: this browser bridge '
    'cannot guarantee blocking redirects and subresources before requests. '
    'Direct HTTP fetching remains subject to its own operator-ban enforcement; '
    'do not bypass the operator ban using another transport.'
)


def _effective_operator_bans():
    """Read saved policy at the queue owner, including explicit runtime overrides.

    Settings may be written in the execution host while the queue lives in the
    API process, so the process-local last-reload snapshot alone can be stale.
    If code explicitly overrides the current in-memory policy, retain that
    additional restriction; a stale, unchanged mirror must not resurrect a
    removed on-disk ban indefinitely.
    """
    import lib
    saved = read_json(config_path('server_config.json'), default={}, strict=True)
    if not isinstance(saved, dict):
        raise ValueError('settings store must be an object')
    search = saved.get('search')
    if search is not None and not isinstance(search, dict):
        raise ValueError('search settings must be an object')
    persisted = saved_skip_domains(search)
    prior = getattr(lib, '_SAVED_CONFIG', {})
    if not isinstance(prior, dict):
        raise ValueError('previous settings snapshot must be an object')
    prior_bans = saved_skip_domains(prior.get('search'))
    current = set(getattr(lib, 'SKIP_DOMAINS', ()) or ())
    return persisted | (current if current != prior_bans else set())


def browser_command_policy_refusal(command_type):
    """Return an explicit unavailable reason, never a guessed HTTP status."""
    if not isinstance(command_type, str):
        return _REFUSAL
    if command_type in _PASSIVE_COMMANDS:
        return None
    try:
        return _REFUSAL if _effective_operator_bans() else None
    except Exception:
        # Unreadable/malformed policy is not evidence that no bans exist.
        return _REFUSAL
