"""Panel preferences and last-backup summary persistence."""

from __future__ import annotations

import time
from typing import Any

from lib.config_dir import config_path
from lib.error_envelope._rust_bridge import call as _rust_call
from lib.json_store import read_json, update_json_atomic

_PANEL_CONFIG_NAME = 'database_panel.json'
_DEFAULTS: dict[str, Any] = {'backup': {'enabled': False, 'directory': ''}, 'lastBackup': None}


def _call(op: str, **kw: Any) -> Any:
    return _rust_call(op, kw, sanitize=True)


def _path() -> str:
    return config_path(_PANEL_CONFIG_NAME)


def load_preferences() -> dict[str, Any]:
    return _call('dbp_config_merge_preferences', raw=read_json(_path(), default={}))


def save_preferences(*, backup_enabled: bool | None = None, backup_directory: str | None = None) -> dict[str, Any]:
    update_json_atomic(_path(), lambda cur: _call('dbp_config_patch_preferences', current=cur, backup_enabled=backup_enabled, backup_directory=backup_directory), default={}, mode=0o600)
    return load_preferences()


def record_last_backup(summary: dict[str, Any]) -> None:
    now = time.time()
    update_json_atomic(_path(), lambda cur: _call('dbp_config_record_last_backup', current=cur, summary=summary, now=now), default={}, mode=0o600)
