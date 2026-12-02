"""Tofu node control protocol v1 backed by Rust wire/pairing/tier engine."""
from __future__ import annotations

from dataclasses import dataclass
from functools import lru_cache
import json
import os
from pathlib import Path
import shutil
import sys

from lib.server_boot._tail_bridge import call as _tail_call

_REPO_ROOT = Path(__file__).resolve().parents[2]
_RELEASE_DIR = _REPO_ROOT / 'packages' / 'tofu-node' / 'target' / 'release'


class PairingInputError(ValueError):
    def __init__(self, code: str):
        self.code = code
        super().__init__('pairing_input:%s' % code)


@dataclass(frozen=True)
class PairingLink:
    server_url: str
    secret: str
    candidates: tuple[str, ...]


@dataclass(frozen=True)
class LegacyConnectLine:
    server_url: str
    secret: str


class RustNodeBinaryError(RuntimeError):
    pass


def _call_dw(op: str, payload: dict, *, sanitize: bool = False):
    try:
        return _tail_call(op, payload, sanitize=sanitize, strict=not sanitize)
    except RuntimeError as exc:
        if getattr(exc, 'error_type', None) == 'PairingInputError':
            raise PairingInputError(exc.extra['code']) from None
        raise


@lru_cache(maxsize=1)
def node_contract() -> dict:
    return json.loads((_REPO_ROOT / 'contracts/desktop_node_v1.schema.json').read_text())


def _tier(op: str, **kw):
    return _call_dw('desktop_wire.tier_info', {'contract': node_contract(), 'op': op, **kw}, sanitize=True)


def tier_order() -> tuple[str, ...]:
    return tuple(_tier('order'))


def default_tiers() -> dict:
    return _tier('default')


def required_tier(cmd_type: str, params=None) -> str | None:
    return _tier('required', cmd_type=cmd_type, params=params)


def granted_tiers(capabilities) -> dict:
    return _tier('granted', capabilities=capabilities)


def tiers_from_permissions(permissions) -> dict:
    return _tier('from_permissions', permissions=permissions)


def tier_refusal(cmd_type: str, params, tiers: dict, *, node_label: str = 'this device') -> str | None:
    return _tier('refusal', cmd_type=cmd_type, params=params, tiers=tiers, node_label=node_label)


def _http_base(value: str) -> str:
    return _call_dw('desktop_wire.http_base', {'value': value or ''})


def build_pairing_link(server_url: str, secret: str, via=()) -> str:
    return _call_dw('desktop_wire.build_pairing_link', {
        'contract': node_contract(), 'server_url': server_url, 'secret': secret, 'via': list(via),
    })


def parse_pairing_link(text: str) -> PairingLink:
    res = _call_dw('desktop_wire.parse_pairing_link', {'contract': node_contract(), 'text': text or ''})
    return PairingLink(res['server_url'], res['secret'], tuple(res['candidates']))


def fingerprint(node_id: str, credential_id: str) -> str:
    return _call_dw('desktop_wire.fingerprint', {'node_id': node_id, 'credential_id': credential_id})


def headless_join_command(link: str) -> str:
    return _call_dw('desktop_wire.headless_join_command', {'link': link})


def parse_join_input(text: str):
    res = _call_dw('desktop_wire.parse_join_input', {'contract': node_contract(), 'text': text or ''})
    if res['kind'] == 'pairing_link':
        return PairingLink(res['server_url'], res['secret'], tuple(res['candidates']))
    return LegacyConnectLine(res['server_url'], res['secret'])


def attachment_id(url: str) -> str:
    return _call_dw('desktop_wire.attachment_id', {'url': url})


def migrate_attachments(cfg: dict) -> bool:
    res = _call_dw('desktop_wire.migrate_attachments', {'contract': node_contract(), 'cfg': cfg}, sanitize=True)
    if res['changed']:
        cfg.update(res['updates'])
    return bool(res['changed'])


def _is_executable_file(path: str | os.PathLike[str]) -> bool:
    return os.path.isfile(path) and os.access(path, os.X_OK)


def _node_binary_names() -> tuple[str, ...]:
    return ('tofu-node.exe',) if sys.platform == 'win32' else ('tofu-node',)


def _release_binary_names() -> tuple[str, ...]:
    return ('tofu-node.exe', 'tofu.exe') if sys.platform == 'win32' else ('tofu-node', 'tofu')


def _bundled_node_candidates() -> list[Path]:
    if not getattr(sys, 'frozen', False):
        return []
    dirs: list[Path] = []
    if meipass := getattr(sys, '_MEIPASS', None):
        dirs.append(Path(meipass))
    exe_dir = Path(sys.executable).resolve().parent
    for d in (exe_dir, exe_dir / '_internal'):
        if d not in dirs:
            dirs.append(d)
    return [d / name for d in dirs for name in _node_binary_names()]


def _repo_node_candidates() -> list[Path]:
    return [_RELEASE_DIR / name for name in _release_binary_names()]


def node_binary(explicit: str | os.PathLike[str] | None = None) -> str | None:
    if explicit is not None and (raw := os.fspath(explicit).strip()):
        candidate = Path(raw).expanduser()
        if _is_executable_file(candidate):
            return str(candidate)
        raise RustNodeBinaryError(f'explicit tofu-node binary is not an executable file: {raw!r}')
    for candidate in _bundled_node_candidates():
        if _is_executable_file(candidate):
            return str(candidate)
    for name in _node_binary_names():
        if (packaged := shutil.which(name)) and _is_executable_file(packaged):
            return packaged
    for candidate in _repo_node_candidates():
        if _is_executable_file(candidate):
            return str(candidate)
    return None


def node_command(*args: str, binary: str | os.PathLike[str] | None = None) -> list[str] | None:
    resolved = node_binary(binary)
    return None if resolved is None else _call_dw('desktop_wire.build_node_command', {'resolved': resolved, 'args': list(args)})


def permission_flags(permissions) -> list[str]:
    return _tier('permission_flags', permissions=permissions)


__all__ = [
    'LegacyConnectLine', 'PairingInputError', 'PairingLink', 'RustNodeBinaryError',
    'attachment_id', 'build_pairing_link', 'default_tiers', 'fingerprint',
    'granted_tiers', 'headless_join_command', 'migrate_attachments', 'node_binary',
    'node_command', 'node_contract', 'parse_join_input', 'parse_pairing_link',
    'permission_flags', 'required_tier', 'tier_order', 'tier_refusal', 'tiers_from_permissions',
]
