"""Dispatch-stats aggregation engines (pure-Rust backed)."""

import time

from lib._core_lib_rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)


def aggregate_quota_by_model(slots: list) -> dict:
    """Fold per-slot 5-hour request stats into per-model totals."""
    return dict(
        _rust_call(
            'dispatch_stats.aggregate_quota_by_model',
            {'slots': list(slots)},
            sanitize=True,
            strict=False,
        )
    )


def aggregate_endpoint_metrics(slots: list) -> dict:
    """Bucket per-slot metrics by base_url into per-endpoint live performance."""
    return dict(
        _rust_call(
            'dispatch_stats.aggregate_endpoint_metrics',
            {'slots': list(slots), 'now': time.time()},
            sanitize=True,
            strict=False,
        )
    )


def aggregate_model_health(slots: list) -> dict:
    """Fold per-slot runtime state into per-(provider, wire-model) health rows."""
    return dict(
        _rust_call(
            'dispatch_stats.aggregate_model_health',
            {'slots': list(slots), 'now': time.time()},
            sanitize=True,
            strict=False,
        )
    )


def group_key_stats_by_provider(snapshot: dict) -> dict:
    """Regroup a flat ``key_stats`` snapshot into ``{provider_id: {key: row}}``."""
    return dict(
        _rust_call(
            'dispatch_stats.group_key_stats_by_provider',
            {'snapshot': dict(snapshot) if isinstance(snapshot, dict) else {}},
            sanitize=True,
            strict=False,
        )
    )


__all__ = [
    'aggregate_quota_by_model',
    'aggregate_endpoint_metrics',
    'aggregate_model_health',
    'group_key_stats_by_provider',
]
