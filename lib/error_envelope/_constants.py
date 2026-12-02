"""Constants for the typed error envelope.

The closed ``KINDS`` enum and ``_WARNING_KINDS`` / ``_RETRYABLE_KINDS`` sets
remain top-level literals for ``tofu-xtask`` contract generation; bilingual
title and hint tables live in Rust ``tofu-core-utils`` and hydrate lazily via
PEP 562 ``__getattr__``.
"""

from __future__ import annotations

from lib.log import get_logger

logger = get_logger(__name__)

# Top-level literal anchors parsed by packages/tofu-xtask/src/execution_and_tokens.rs.
KINDS = frozenset({
    'quota', 'ratelimit', 'permission', 'no_slot', 'dispatch_exhausted',
    'timeout', 'network', 'endpoint_unreachable', 'content_filter', 'invalid_image',
    'prompt_too_long', 'stream_only', 'model_limit',
    'tool_rounds_exhausted', 'tool_timeout', 'tool_loop',
    'premature_close', 'abnormal_stop', 'aborted', 'server_offline',
    'server_busy', 'task_start_failed', 'event_delivery_failed',
    'context_compaction',
    'internal', 'generic',
    'bad_request', 'not_found', 'upstream_error', 'worker_lost', 'budget_exceeded',
    'content_refused',
    'tool_not_available', 'tool_call_rejected',
    'storage_fence', 'storage_unavailable',
    'dispatch_grant_revoked', 'dispatch_authority_lost',
    'oauth_reauth',
    'execution_token_usage_unknown',
})

_WARNING_KINDS = frozenset({
    'ratelimit', 'no_slot', 'timeout', 'network', 'endpoint_unreachable',
    'tool_rounds_exhausted', 'tool_timeout', 'tool_loop',
    'premature_close', 'abnormal_stop',
    'aborted', 'server_offline', 'server_busy', 'task_start_failed', 'event_delivery_failed',
    'context_compaction',
    'upstream_error', 'worker_lost', 'budget_exceeded', 'content_refused',
    'tool_not_available', 'tool_call_rejected',
    'storage_fence', 'storage_unavailable',
    'dispatch_grant_revoked',
    'oauth_reauth',
    'execution_token_usage_unknown',
})

_RETRYABLE_KINDS = frozenset({
    'ratelimit', 'no_slot', 'timeout', 'network', 'endpoint_unreachable',
    'premature_close', 'abnormal_stop', 'server_offline', 'server_busy',
    'task_start_failed', 'event_delivery_failed',
    'context_compaction',
    'tool_timeout', 'tool_loop', 'upstream_error', 'worker_lost',
    'content_refused',
    'storage_fence', 'storage_unavailable',
})

_LAZY_HINT_NAMES = frozenset({
    '_SETTINGS_HINT_CN', '_SETTINGS_HINT_EN',
    '_QUOTA_HINT_CN', '_QUOTA_HINT_EN',
    '_PERMISSION_HINT_CN', '_PERMISSION_HINT_EN',
    '_TIMEOUT_HINT_CN', '_TIMEOUT_HINT_EN',
    '_NETWORK_HINT_CN', '_NETWORK_HINT_EN',
    '_UNREACHABLE_HINT_CN', '_UNREACHABLE_HINT_EN',
    '_GENERIC_HINT_CN', '_GENERIC_HINT_EN',
    '_OAUTH_REAUTH_HINT_CN', '_OAUTH_REAUTH_HINT_EN',
})


def _hydrate_constants() -> None:
    from lib.error_envelope._rust_bridge import call as _rust_call
    data = _rust_call('ee_constants', {})
    ns = globals()
    ns['_TITLES'] = {k: tuple(v) for k, v in data['titles'].items()}
    ns.update(data['hints'])


def __getattr__(name: str):
    if name == '_TITLES' or name in _LAZY_HINT_NAMES:
        _hydrate_constants()
        return globals()[name]
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')
