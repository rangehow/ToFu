"""Rust-backed same-route prompt-cache read-share split collector."""

from __future__ import annotations

from datetime import datetime

from lib.optimizer import analyzer as _facade


def _collect_cache_read_share_divergence(cutoff_local: datetime) -> list[dict]:
    """Every (dimension, model) whose request groups diverged after ``cutoff_local``."""
    from lib.knowledge._rust_bridge import call
    return call('optimizer_collect_cache_read_share_divergence', {
        'app_log': str(_facade.APP_LOG),
        'cutoff_ts': cutoff_local.timestamp(),
        'cutoff_str': cutoff_local.strftime('%Y-%m-%d %H:%M:%S'),
    })
