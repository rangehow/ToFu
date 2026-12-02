"""Desktop Agent — thin config shim delegating to Rust ``tofu-node config``.

All per-host identity resolution, attachment route-renewal, legacy migration,
computer-control filtering, and ``--root`` merging live in
``packages/tofu-node/src/config.rs`` on the shared ``desktop_agent.json`` lock.
"""
from __future__ import annotations

import copy
import os

from lib.desktop_agent.host_identity import _run_node_json, _simulate_args
from lib.json_store import JsonStoreReadError, update_json_atomic
from lib.log import get_logger

logger = get_logger(__name__)

_DEFAULT_CONFIG = {
    'agent_id': '',
    'agent_ids': {},
    'host_facts': {},
    'predecessors': {},
    'host_attachments': {},
    'share_roots': [],
    'attachments': [],
    'remote_server': {},
    'computer_control': {},
}


def config_path() -> str:
    return os.environ.get('TOFU_DESKTOP_CONFIG') or os.path.expanduser('~/.tofu/desktop_agent.json')


def node_identity() -> dict:
    """``{'node_id', 'predecessor'}`` of this host, resolved by Rust ``tofu-node``."""
    return _run_node_json('config', 'identity', '--json', *_simulate_args())


def clear_predecessor() -> None:
    _run_node_json('config', 'identity', '--clear-predecessor', '--json', *_simulate_args())


def attachments() -> list[dict]:
    return list(_run_node_json('config', 'attachments', '--raw', '--json', *_simulate_args()).get('attachments') or [])


def save_attachment(record: dict, *, renew_route: bool = False) -> dict:
    args = ['config', 'save-attachment', '--stdin', '--json', *_simulate_args()]
    if renew_route:
        args.append('--renew-route')
    return _run_node_json(*args, stdin_obj=dict(record))


def update_attachment(attachment_id: str, *, expected_secret=None, **fields) -> dict | None:
    payload: dict = {'fields': fields}
    if expected_secret is not None:
        payload['expected_secret'] = expected_secret
    return _run_node_json(
        'config', 'update-attachment', str(attachment_id), '--stdin', '--json', *_simulate_args(),
        stdin_obj=payload,
    ).get('attachment')


def remove_attachment(attachment_id: str) -> bool:
    return bool(
        _run_node_json(
            'config', 'remove-service', str(attachment_id), '--json', *_simulate_args(),
        ).get('removed')
    )


def load_computer_control() -> tuple[bool, dict[str, bool]]:
    data = _run_node_json('config', 'computer-control', '--json')
    return bool(data.get('enabled')), dict(data.get('perms') or {})


def save_computer_control(enabled, perms) -> dict:
    """Persist tray computer-control state atomically (explicit user actions only)."""
    state = {
        'enabled': bool(enabled),
        'perms': {str(k): bool(v) for k, v in (perms or {}).items()},
    }

    def _mutate(cfg):
        cfg['computer_control'] = state
        return cfg

    _update_config(_mutate)
    return state


def merge_cli_roots(existing_roots, cli_specs) -> list[dict]:
    return list(
        _run_node_json(
            'config', 'merge-roots', '--stdin', '--json',
            stdin_obj={'existing': list(existing_roots or []), 'specs': list(cli_specs or [])},
        ).get('roots') or []
    )


def load_config() -> dict:
    """Read the agent config snapshot merged over defaults via Rust ``tofu-node``."""
    return dict(_run_node_json('config', 'show', '--json').get('config') or _DEFAULT_CONFIG)


def save_config(cfg: dict) -> dict:
    return _run_node_json('config', 'save', '--stdin', '--json', stdin_obj=copy.deepcopy(cfg))


def update_config(mutator):
    """Locked field-update primitive for desktop UI lifecycle callers."""
    return _update_config(mutator)


def _update_config(mutator):
    path = config_path()
    parent = os.path.dirname(path)
    if parent:
        os.makedirs(parent, mode=0o700, exist_ok=True)
        try:
            os.chmod(parent, 0o700)
        except OSError as exc:
            logger.warning('[Agent] could not restrict config directory: %s', exc)

    def _mutate(current):
        if not isinstance(current, dict):
            raise JsonStoreReadError(f'desktop agent config is not a JSON object: {path}')
        cfg = copy.deepcopy(_DEFAULT_CONFIG)
        cfg.update(current)
        return mutator(cfg)

    return update_json_atomic(path, _mutate, default={}, strict=True, indent=2, mode=0o600)
