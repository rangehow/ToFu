"""lib/mcp/health_probe.py — the standard MCP credential health-probe interface."""

from __future__ import annotations

from lib.log import get_logger
from lib.tool_results import _rust_bridge

logger = get_logger(__name__)

__all__ = [
    'DEFAULT_CRED_FAIL_PATTERNS',
    'STRUCTURED_EXPIRED_MARKERS',
    'HEALTH_PROBE_SCHEMA',
    'validate_health_probe',
    'classify_probe_result',
]

_CONSTANTS = _rust_bridge.call('mcp_health_probe_constants')
DEFAULT_CRED_FAIL_PATTERNS: tuple[str, ...] = tuple(_CONSTANTS['default_fail_patterns'])
STRUCTURED_EXPIRED_MARKERS: tuple[str, ...] = tuple(_CONSTANTS['structured_markers'])
HEALTH_PROBE_SCHEMA: dict = dict(_CONSTANTS['schema'])


def validate_health_probe(spec: object, *, server: str = '') -> dict | None:
    """Validate + normalize a declared ``health_probe`` spec."""
    res = _rust_bridge.call('mcp_validate_health_probe', {
        'spec': spec,
        'server': server,
    }, strict=False)
    for msg in res.get('warnings') or ():
        logger.warning('%s', msg)
    return res.get('result')


def classify_probe_result(text: str, spec: dict) -> tuple[str, str]:
    """Classify a probe RESULT string into a credential-health verdict."""
    status, detail = _rust_bridge.call('mcp_classify_probe_result', {
        'text': str(text or ''),
        'spec': spec if isinstance(spec, dict) else {},
        'structured_markers': list(STRUCTURED_EXPIRED_MARKERS),
        'default_patterns': list(DEFAULT_CRED_FAIL_PATTERNS),
    }, strict=False)
    return str(status), str(detail)
