"""lib/mcp/config.py — Persistent configuration for MCP servers.

Reads/writes explicit-owner ``data/config/mcp_servers/<user_id>.json``.
Only bootstrap composition may claim the legacy shared configuration.

Config format::

    {
      "github": {
        "command": "npx",
        "args": ["-y", "@modelcontextprotocol/server-github"],
        "env": {"GITHUB_TOKEN": "YOUR_GITHUB_TOKEN"},
        "transport": "stdio",
        "enabled": true,
        "description": "GitHub PR/Issue management"
      },
      "tavily": {
        "command": "npx",
        "args": ["-y", "@anthropic/mcp-server-tavily"],
        "env": {"TAVILY_API_KEY": "tvly-xxx"},
        "enabled": true
      }
    }
"""

from __future__ import annotations

import copy
import os
from typing import Any

from lib.json_store import JsonStoreReadError, read_json, update_json_atomic
from lib.log import get_logger
from lib.identity import require_user_id
from lib.mcp.types import MCP_CONFIG_FILENAME, MCPServerConfig
from lib.tool_results import _rust_bridge

logger = get_logger(__name__)

# ── Locate config dir (writable data root — see lib/runtime_paths) ──
from lib.runtime.runtime_paths import data_root
_CONFIG_DIR = os.path.join(data_root(), 'config')


def _config_path(user_id) -> str:
    owner = require_user_id(user_id, context='MCP configuration owner')
    return os.path.join(_CONFIG_DIR, 'mcp_servers', f'{owner}.json')


def migrate_legacy_config(*, user_id) -> bool:
    """Bootstrap-only ownership claim; ordinary reads never claim old secrets.

    The claim commits before the copy. A failed copy can resume for that same
    owner, while another owner can never import the unchanged legacy file.
    Existing owner configuration (including an intentional empty map) wins.
    """
    owner_path = _config_path(user_id)
    owner = require_user_id(user_id, context='legacy MCP migration owner')
    legacy_path = os.path.join(_CONFIG_DIR, MCP_CONFIG_FILENAME)
    if not os.path.exists(legacy_path):
        return False
    legacy = read_json(legacy_path, strict=True, max_bytes=4 * 1024 * 1024)
    if not isinstance(legacy, dict):
        raise JsonStoreReadError('legacy MCP configuration must be an object')
    directory = os.path.dirname(owner_path)
    os.makedirs(directory, mode=0o700, exist_ok=True)
    claim_path = os.path.join(directory, 'legacy-owner.json')
    def claim(current):
        if current is None:
            return {'owner_user_id': owner}
        if not isinstance(current, dict) or current.get('owner_user_id') != owner:
            raise PermissionError('legacy MCP configuration belongs to another owner')
        return current
    update_json_atomic(claim_path, claim, default=None, strict=True, mode=0o600)
    copied = {'value': False}
    def seed(current):
        if current is not None:
            return None
        copied['value'] = True
        return copy.deepcopy(legacy)
    update_json_atomic(owner_path, seed, default=None, strict=True, mode=0o600)
    return copied['value']


def list_configured_owners() -> list[int]:
    """Enumerate bounded declared owner stores for lifecycle composition."""
    directory = os.path.join(_CONFIG_DIR, 'mcp_servers')
    try:
        with os.scandir(directory) as entries:
            owners = []
            for count, entry in enumerate(entries):
                if count >= 4096:
                    raise RuntimeError('MCP configuration directory exceeds enumeration budget')
                stem, extension = os.path.splitext(entry.name)
                if extension == '.json' and stem.isdecimal() and len(stem) <= 20 and entry.is_file(follow_symlinks=False):
                    owner = require_user_id(stem, context='MCP configured owner')
                    if stem == str(owner):
                        owners.append(owner)
            return sorted(owners)
    except FileNotFoundError:
        return []


def _harden_config_permissions(path: str) -> None:
    """Best-effort migration: MCP env/header blocks often contain secrets."""
    if not os.path.exists(path):
        return
    try:
        os.chmod(path, 0o600)
    except OSError as e:
        logger.warning('[MCP:Config] Could not restrict %s to mode 0600: %s',
                       path, e)


def _locked_config_update(mutator, *, user_id):
    """Apply one strict, cross-process-safe config transaction."""
    path = _config_path(user_id)
    os.makedirs(os.path.dirname(path), exist_ok=True)

    def _mutate(current):
        if not isinstance(current, dict):
            raise JsonStoreReadError(
                f'MCP config is not a JSON object: {path}')
        return mutator(current)

    updated = update_json_atomic(
        path, _mutate, default={}, strict=True, indent=2, mode=0o600)
    if updated is not None:
        _harden_config_permissions(path)
        from lib.mcp.project_names import clear_cache
        clear_cache(user_id=user_id)
    return updated


def load_mcp_config(*, user_id) -> dict[str, MCPServerConfig]:
    """Load MCP server configurations from disk.

    Returns:
        Dict mapping server_name → MCPServerConfig.
        Empty dict if no config file exists.
    """
    path = _config_path(user_id)
    data = read_json(path, default=None, strict=True, max_bytes=4 * 1024 * 1024)
    if data is None:
        logger.debug('[MCP:Config] No config file at %s', path)
        return {}
    _harden_config_permissions(path)
    if not isinstance(data, dict):
        logger.warning('[MCP:Config] Config file is not a valid object, ignoring: %s',
                       path)
        return {}
    logger.info('[MCP:Config] Loaded %d server configs from %s', len(data), path)
    if not _migrate_stale_entries(data):
        return data

    # The probe above used an unlocked snapshot. Re-run the migration against
    # the latest config inside the write transaction so a concurrent server
    # add/remove cannot be overwritten by an automatic startup migration.
    outcome = {'latest': data}

    def _migrate_latest(latest):
        outcome['latest'] = latest
        if not _migrate_stale_entries(latest):
            return None
        return latest

    try:
        migrated = _locked_config_update(_migrate_latest, user_id=user_id)
        return migrated if migrated is not None else outcome['latest']
    except (JsonStoreReadError, OSError, TypeError, ValueError) as e:
        logger.error('[MCP:Config] Failed to persist config migration: %s',
                     e, exc_info=True)
        return data


def _migrate_stale_entries(config: dict[str, Any]) -> bool:
    """Rewrite any known-stale server entries in-place. Returns True if mutated."""
    res = _rust_bridge.call('mcp_migrate_stale_entries', {'config': config}, strict=False)
    if not res.get('changed'):
        return False
    migrated = res.get('config') or {}
    for m in res.get('migrations') or ():
        name = m['name']
        if name in migrated and isinstance(config.get(name), dict):
            config[name]['command'] = migrated[name]['command']
            config[name]['args'] = migrated[name]['args']
        logger.info(
            '[MCP:Config] Migrated %r: %r %s -> %r %s (env preserved)',
            name, m['old_cmd'], m['old_args'], m['new_cmd'], m['new_args'],
        )
    return True


def save_mcp_config(config: dict[str, MCPServerConfig], *, user_id) -> bool:
    """Save MCP server configurations to disk.

    Args:
        config: Dict mapping server_name → MCPServerConfig.

    Returns:
        True on success, False on failure.
    """
    if not isinstance(config, dict):
        logger.error('[MCP:Config] Refusing to save non-object config')
        return False
    try:
        candidate = copy.deepcopy(config)
        updated = _locked_config_update(lambda _current: candidate, user_id=user_id)
        path = _config_path(user_id)
        logger.info('[MCP:Config] Saved %d server configs to %s', len(config), path)
        return updated is not None
    except (JsonStoreReadError, OSError, TypeError, ValueError) as e:
        logger.error('[MCP:Config] Failed to save config: %s', e, exc_info=True)
        return False


def upsert_server(name: str, server_cfg: dict[str, Any], *, user_id) -> dict[str, MCPServerConfig]:
    """Add or update a single MCP server config.

    Args:
        name: Server name (used as namespace in tool names).
        server_cfg: Server configuration dict.

    Returns:
        The updated full config dict.
    """
    def _upsert(config):
        config[name] = copy.deepcopy(server_cfg)
        return config

    config = _locked_config_update(_upsert, user_id=user_id)
    logger.info('[MCP:Config] Upserted server %r', name)
    return config


def patch_server(name: str, changes: dict[str, Any], *, user_id) -> dict[str, MCPServerConfig] | None:
    """Atomically merge fields into one existing server row.

    Returns the updated full config, or ``None`` when the row did not exist.
    This avoids the stale ``load -> edit row -> upsert`` sequence used by
    toggle-style endpoints, which could otherwise erase a concurrent change
    to a different field on the same server.
    """
    outcome = {'found': False}
    patch = copy.deepcopy(changes)

    def _patch(config):
        current = config.get(name)
        if not isinstance(current, dict):
            return None
        outcome['found'] = True
        updated = copy.deepcopy(current)
        updated.update(patch)
        config[name] = updated
        return config

    config = _locked_config_update(_patch, user_id=user_id)
    if not outcome['found']:
        return None
    logger.info('[MCP:Config] Patched server %r fields=%s',
                name, sorted(patch))
    return config


def update_server(name: str, mutate, *, user_id) -> dict[str, Any] | None:
    """Atomically replace one existing server row with ``mutate(row)``.

    ``mutate`` receives a private copy of the row as it is inside the locked
    transaction, so a concurrent edit to anything it leaves alone survives
    (``patch_server`` replaces whole fields). It returns the new row, or
    ``None`` to keep the row unchanged. Returns the resulting row, or ``None``
    when the row does not exist.
    """
    outcome: dict[str, Any] = {'row': None}

    def _apply(config):
        current = config.get(name)
        if not isinstance(current, dict):
            return None
        updated = mutate(copy.deepcopy(current))
        if updated is None or updated == current:
            outcome['row'] = copy.deepcopy(current)
            return None
        config[name] = updated
        outcome['row'] = copy.deepcopy(updated)
        return config

    _locked_config_update(_apply, user_id=user_id)
    return outcome['row']


def remove_server(name: str, *, user_id) -> dict[str, MCPServerConfig]:
    """Remove a MCP server config.

    Returns:
        The updated full config dict.
    """
    outcome = {'config': {}}

    def _remove(config):
        outcome['config'] = config
        if name not in config:
            return None
        del config[name]
        return config

    config = _locked_config_update(_remove, user_id=user_id)
    if config is not None:
        logger.info('[MCP:Config] Removed server %r', name)
        return config
    logger.warning('[MCP:Config] Server %r not found in config', name)
    return outcome['config']
