"""Canonical query contract: executable single source for limits and validation (pure-Rust backed)."""

from lib.tool_results import _rust_bridge as _bridge
from lib.tool_results.tool_result_query_generated import CONTRACT

LIMITS = CONTRACT['limits']
MEDIA_TYPE = CONTRACT['manifestMediaType']
SIGNED_CURSOR_PREFIXES = tuple(
    CONTRACT['cursor'][name] + '.' for name in ('currentPrefix', 'previousPrefix', 'legacyPrefix'))


def retention_limits():
    """Launch-time staging budget may tighten, never raise contract ceilings."""
    from runtime_guards import resolve_resource_budget
    mib = resolve_resource_budget('TOFU_BROWSER_STAGING_MAX_MIB', minimum=1,
                                  maximum=LIMITS['globalBytes'] // (1024 * 1024))
    global_bytes = min(LIMITS['globalBytes'], mib * 1024 * 1024)
    return min(LIMITS['ownerBytes'], global_bytes), global_bytes


def _tool_result_digest(artifact_ref: str) -> str:
    return str(_bridge.call('tr_validate_digest_ref', {'artifact_ref': str(artifact_ref or '')}))


def validate_manifest(text):
    from lib.storage.errors import StorageError
    if not isinstance(text, str):
        raise StorageError('database_protocol_error', 'Invalid result manifest')
    return _bridge.call('tr_validate_manifest', {'text': text, 'contract': CONTRACT})
