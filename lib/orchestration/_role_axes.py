"""Pure role execution-axis vocabulary and fallback resolution (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call

_TABLES = _rust_call('specs.bootstrap', {})

KNOWN_ROLES = frozenset(_TABLES['known_roles'])
EXECUTION_OPTION_ORDER = {
    k: tuple(v) for k, v in _TABLES['execution_option_order'].items()
}
VALID_EMITS = frozenset(EXECUTION_OPTION_ORDER['emits'])
VALID_TIERS = frozenset(EXECUTION_OPTION_ORDER['tiers'])
VALID_ISOLATION = frozenset(EXECUTION_OPTION_ORDER['isolation'])
VALID_SCOPES = frozenset(EXECUTION_OPTION_ORDER['scopes'])

DEFAULT_ROLE_TIER = 'standard'
DEFAULT_ROLE_ISOLATION = 'fresh-context'
VERIFIER_ROLES = frozenset(_TABLES['verifier_roles'])


def resolve_emits(node: dict) -> str:
    """Resolve a node's message side, falling back to its role semantics."""
    return _rust_call('specs.resolve_emits', {'node': node})


def resolve_tier(node: dict) -> str:
    """Resolve a role's model tier through the shared execution policy."""
    return _rust_call('specs.resolve_tier', {'node': node})


def resolve_isolation(node: dict) -> str:
    """Resolve a role's context isolation through the shared policy."""
    return _rust_call('specs.resolve_isolation', {'node': node})


def resolve_scope(node: dict) -> str:
    """Resolve subflow scope; missing/invalid legacy values remain inline."""
    return _rust_call('specs.resolve_scope', {'node': node})
