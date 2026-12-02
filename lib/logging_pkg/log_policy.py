"""Declarative storage policy for every durable Tofu log stream.

Thin Python facade over the pure-Rust ``logging_pkg.policy_*`` engine in
``tofu-server-platform``. Module import performs zero I/O and spawns no daemon.
"""

from __future__ import annotations

from dataclasses import dataclass
import os

from lib.runtime._rust_bridge import call as _rust_call
from runtime_guards import deployment_resource_default

MIB = 1024 * 1024
GIB = 1024 * MIB
LOG_FILE_MODE = 0o600
LOG_DIRECTORY_MODE = 0o700


@dataclass(frozen=True)
class LogStreamPolicy:
    """One stream's on-disk contract."""

    name: str
    filename: str
    max_bytes: int
    backup_count: int
    family_budget_bytes: int
    retention_days: int
    priority: int


_POLICIES = (
    LogStreamPolicy('app', 'app.log', 32 * MIB, 14, 256 * MIB, 14, 90),
    LogStreamPolicy('access', 'access.log', 16 * MIB, 7, 96 * MIB, 7, 35),
    LogStreamPolicy('error', 'error.log', 8 * MIB, 8, 72 * MIB, 30, 100),
    LogStreamPolicy('vendor', 'vendor.log', 8 * MIB, 3, 32 * MIB, 14, 25),
    LogStreamPolicy('frontend', 'frontend.log', 16 * MIB, 4, 64 * MIB, 7, 55),
    LogStreamPolicy('desktop_client_diag', 'desktop_client_diag.log', 8 * MIB, 3, 32 * MIB, 30, 80),
    LogStreamPolicy('incident', 'incident.jsonl', 8 * MIB, 4, 40 * MIB, 30, 100),
    LogStreamPolicy('audit', 'audit.log', 16 * MIB, 6, 112 * MIB, 30, 100),
    LogStreamPolicy('server_console', 'server-console.log', 32 * MIB, 3, 128 * MIB, 14, 70),
    LogStreamPolicy('server_manager', 'server-manager.log', 8 * MIB, 3, 32 * MIB, 30, 85),
    LogStreamPolicy('supervisor_tofu', 'supervisor_tofu.log', 16 * MIB, 3, 64 * MIB, 14, 70),
    LogStreamPolicy('supervisor_watchdog', 'supervisor-watchdog.log', 4 * MIB, 2, 12 * MIB, 30, 85),
    LogStreamPolicy('watchdog', 'watchdog.log', 4 * MIB, 2, 12 * MIB, 30, 95),
    LogStreamPolicy('storage_postgres', 'storage-postgresql.log', 8 * MIB, 3, 32 * MIB, 14, 80),
    LogStreamPolicy('raw_sse_anomaly', 'raw_sse_anomaly.log', 16 * MIB, 2, 48 * MIB, 14, 75),
    LogStreamPolicy('raw_sse', 'raw_sse.log', 16 * MIB, 1, 32 * MIB, 3, 20),
    LogStreamPolicy('cgroup_pressure', 'cgroup_pressure.log', 4 * MIB, 1, 8 * MIB, 14, 90),
    LogStreamPolicy('faulthandler_legacy', 'faulthandler.log', 8 * MIB, 2, 24 * MIB, 30, 100),
    LogStreamPolicy('faulthandler_process', 'tofu_faulthandler_*.log', 16 * MIB, 8, 64 * MIB, 30, 100),
    LogStreamPolicy('desktop_console', 'desktop.log', 8 * MIB, 3, 32 * MIB, 14, 75),
    LogStreamPolicy('desktop_agent_console', 'desktop-agent.log', 8 * MIB, 3, 32 * MIB, 14, 75),
    LogStreamPolicy('desktop_adapter_console', 'adapter.log', 8 * MIB, 3, 32 * MIB, 14, 65),
    LogStreamPolicy('supervisor_server_console', 'supervisor-server.log', 16 * MIB, 3, 64 * MIB, 14, 70),
)
STREAM_POLICIES = {policy.name: policy for policy in _POLICIES}
POLICY_BY_FILENAME = {policy.filename: policy for policy in _POLICIES}


def _tofu_env() -> dict[str, str]:
    return {k: v for k, v in os.environ.items() if k.startswith('TOFU_')}


def stream_max_bytes(name: str) -> int:
    return int(_rust_call('logging_pkg.policy_stream_max_bytes', {'name': name, 'env': _tofu_env()}))


def stream_backup_count(name: str) -> int:
    return int(_rust_call('logging_pkg.policy_stream_backup_count', {'name': name, 'env': _tofu_env()}))


def stream_family_budget_bytes(name: str) -> int:
    return int(_rust_call('logging_pkg.policy_stream_family_budget_bytes', {'name': name, 'env': _tofu_env()}))


def total_log_budget_bytes() -> int:
    default_mb = deployment_resource_default('TOFU_LOG_TOTAL_BUDGET_MB', os.environ)
    raw_bytes = os.environ.get('TOFU_LOG_TOTAL_BUDGET_BYTES')
    raw_mb = os.environ.get('TOFU_LOG_TOTAL_BUDGET_MB')
    return int(_rust_call('logging_pkg.policy_total_budget_bytes', {
        'default_mb': default_mb, 'raw_bytes': raw_bytes, 'raw_mb': raw_mb,
    }))


def maintenance_interval_seconds() -> float:
    raw = os.environ.get('TOFU_LOG_MAINTENANCE_SEC', '')
    return float(_rust_call('logging_pkg.policy_maintenance_interval', {'raw': raw}))


def policy_manifest() -> list[dict]:
    return _rust_call('logging_pkg.policy_manifest', {'env': _tofu_env()})


__all__ = [
    'GIB', 'LOG_DIRECTORY_MODE', 'LOG_FILE_MODE', 'MIB', 'LogStreamPolicy',
    'POLICY_BY_FILENAME', 'STREAM_POLICIES', 'maintenance_interval_seconds',
    'policy_manifest', 'stream_backup_count', 'stream_family_budget_bytes',
    'stream_max_bytes', 'total_log_budget_bytes',
]
