"""lib/mcp/transport.py — Transport classification + header templating."""

from __future__ import annotations

import os

from lib.log import get_logger
from lib.tool_results import _rust_bridge

logger = get_logger(__name__)

STDIO = 'stdio'
SSE = 'sse'
STREAMABLE_HTTP = 'streamable-http'
REMOTE_TRANSPORTS = frozenset({SSE, STREAMABLE_HTTP})
VALID_TRANSPORTS = frozenset({STDIO}) | REMOTE_TRANSPORTS

PUBLIC_CONFIG_FIELDS = frozenset({
    'command', 'args', 'transport', 'enabled', 'description', 'timeout',
})
TRANSFORMED_CONFIG_FIELDS = frozenset({'url', 'headers'})
SECRET_CONFIG_FIELDS = frozenset({'env'})
CLASSIFIED_CONFIG_FIELDS = (
    PUBLIC_CONFIG_FIELDS | TRANSFORMED_CONFIG_FIELDS | SECRET_CONFIG_FIELDS
)


def normalize_transport(cfg: dict) -> str:
    """Return the canonical transport name for ``cfg`` (default ``stdio``)."""
    return str(_rust_bridge.call('mcp_normalize_transport', {'cfg': cfg or {}}, strict=False))


def is_stdio(cfg: dict) -> bool:
    """True when this server is launched as a local subprocess."""
    return bool(_rust_bridge.call('mcp_is_stdio', {'cfg': cfg or {}}, strict=False))


def is_remote(cfg: dict) -> bool:
    """True when this server is reached over HTTP (sse / streamable-http)."""
    return not is_stdio(cfg)


def stdio_command(cfg: dict) -> str:
    """The launcher command, or ``''`` for remote servers."""
    return str(_rust_bridge.call('mcp_stdio_command', {'cfg': cfg or {}}, strict=False))


def _resolved_env_for_keys(cfg: dict, keys: list[str]) -> dict[str, str]:
    from lib.mcp.stdio_environment import (
        resolve_vault_env_references, vault_reference_entry,
    )
    env = (cfg or {}).get('env') or {}
    out: dict[str, str] = {}
    for var in keys:
        val = env.get(var) or os.environ.get(var) or ''
        if not str(val).strip():
            continue
        if vault_reference_entry(val) is not None:
            val = resolve_vault_env_references({var: val})[var]
        out[var] = str(val)
    return out


def resolve_url(cfg: dict, *, server_name: str = '') -> str:
    """Expand ``${VAR}`` placeholders in the endpoint URL."""
    raw = (cfg or {}).get('url') or ''
    if not raw:
        return ''
    keys = header_env_keys({'url': raw})
    return str(_rust_bridge.call('mcp_resolve_template_string', {
        'raw': str(raw),
        'env': _resolved_env_for_keys(cfg, keys),
        'server_name': server_name,
        'what': 'endpoint URL',
    }))


def resolve_headers(cfg: dict, *, server_name: str = '') -> dict[str, str]:
    """Expand ``${VAR}`` placeholders in the header template."""
    template = (cfg or {}).get('headers') or {}
    if not isinstance(template, dict):
        raise ValueError(
            f'MCP server {server_name!r}: "headers" must be an object, '
            f'got {type(template).__name__}'
        )
    if not template:
        return {}
    keys = header_env_keys({'headers': template})
    resolved_env = _resolved_env_for_keys(cfg, keys)
    resolved: dict[str, str] = {}
    for key, raw in template.items():
        resolved[str(key)] = str(_rust_bridge.call('mcp_resolve_template_string', {
            'raw': str(raw),
            'env': resolved_env,
            'server_name': server_name,
            'what': 'header',
        }))
    if resolved:
        logger.debug('[MCP:Transport] %s resolved %d auth header(s): %s',
                     server_name or '?', len(resolved), sorted(resolved))
    return resolved


def redact_config(cfg: dict) -> dict:
    """Project a stored server config down to what an API caller may see."""
    res = _rust_bridge.call('mcp_redact_config', {'cfg': cfg or {}}, strict=False)
    unknown = res.get('unknown') or []
    if unknown:
        logger.warning(
            '[MCP:Transport] withheld unclassified config field(s) %s from an '
            'API response — classify them in lib/mcp/transport.py '
            '(PUBLIC_CONFIG_FIELDS / TRANSFORMED_CONFIG_FIELDS / '
            'SECRET_CONFIG_FIELDS)', unknown,
        )
    return dict(res.get('config') or {})


def redact_url(url: str) -> str:
    """Mask query-parameter VALUES in an endpoint URL, keeping its shape."""
    return str(_rust_bridge.call('mcp_redact_url', {'url': str(url)}))


def scrub_text(text: str) -> str:
    """Mask credentials in ANY free text before it reaches a log sink."""
    if not text:
        return text
    return str(_rust_bridge.call('mcp_scrub_text', {'text': str(text)}))


def header_env_keys(cfg: dict) -> list[str]:
    """Env var names referenced by the header template OR the endpoint URL."""
    return list(_rust_bridge.call('mcp_header_env_keys', {'cfg': cfg or {}}, strict=False))


__all__ = [
    'STDIO', 'SSE', 'STREAMABLE_HTTP', 'REMOTE_TRANSPORTS', 'VALID_TRANSPORTS',
    'PUBLIC_CONFIG_FIELDS', 'TRANSFORMED_CONFIG_FIELDS',
    'SECRET_CONFIG_FIELDS', 'CLASSIFIED_CONFIG_FIELDS',
    'normalize_transport', 'is_stdio', 'is_remote', 'stdio_command',
    'resolve_headers', 'resolve_url', 'redact_config', 'redact_url',
    'scrub_text', 'header_env_keys',
]
