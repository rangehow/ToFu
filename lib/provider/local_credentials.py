"""Declared local CLI credentials: one-click import of a key a vendor CLI wrote."""

from __future__ import annotations

from dataclasses import dataclass
import json
import os
import re
import shutil
import subprocess
import threading
import time

from lib.log import get_logger
from lib.tool_results import _rust_bridge
from tofu_extensions import bundle_directories

logger = get_logger(__name__)

LOCAL_CREDENTIAL_CONTRACT = 'tofu.local-credential/v1'
LOCAL_CREDENTIAL_KIND = 'local_credentials'
LOGIN_LINK_WAIT_S = 8.0


class LocalCredentialError(Exception):
    """No usable local credential. ``reason`` is a stable machine code without secret text."""

    def __init__(self, reason: str):
        super().__init__(reason)
        self.reason = reason


@dataclass(frozen=True)
class LocalCredentialSource:
    template_key: str
    config_path: str
    format: str
    field: str
    token_pattern: re.Pattern
    cli_command: tuple[str, ...]
    login_url_pattern: re.Pattern | None


def _parse(raw, source: str) -> LocalCredentialSource:
    parsed = _rust_bridge.call(
        'prov_parse_local_credential',
        {'raw': raw, 'source': source},
        sanitize=True,
    )
    link = parsed.get('login_url_pattern')
    return LocalCredentialSource(
        template_key=str(parsed['template_key']),
        config_path=str(parsed['config_path']),
        format=str(parsed['format']),
        field=str(parsed['field']),
        token_pattern=re.compile(str(parsed['token_pattern'])),
        cli_command=tuple(parsed['cli_command']),
        login_url_pattern=re.compile(link, re.IGNORECASE) if link else None,
    )


def local_credential_source(template_key: str) -> LocalCredentialSource | None:
    """The first installed bundle's declaration for ``template_key``, else None."""
    for directory in bundle_directories(LOCAL_CREDENTIAL_KIND):
        for path in sorted(directory.glob('*.json')):
            try:
                source = _parse(json.loads(path.read_text(encoding='utf-8')), str(path))
            except (OSError, ValueError, re.error) as exc:
                logger.warning('[LocalCredentials] skipping %s: %s', path, exc)
                continue
            if source.template_key == template_key:
                return source
    return None


def read_local_key(source: LocalCredentialSource | None) -> str:
    """Read and validate the key; raise ``LocalCredentialError`` with a stable reason."""
    if source is None:
        raise LocalCredentialError('not_declared')
    path = os.path.expanduser(source.config_path)
    if not os.path.isfile(path):
        raise LocalCredentialError('cli_config_missing')
    try:
        with open(path, encoding='utf-8') as handle:
            if source.format == 'yaml':
                import yaml
                data = yaml.safe_load(handle)
            else:
                data = json.load(handle)
    except Exception:
        logger.warning('local credential import: unreadable CLI config at %s', path)
        raise LocalCredentialError('cli_config_unreadable') from None
    token = str(data.get(source.field) or '').strip() if isinstance(data, dict) else ''
    if not source.token_pattern.fullmatch(token):
        raise LocalCredentialError('authorization_invalid')
    return token


def detect_local_key(source: LocalCredentialSource | None) -> dict:
    try:
        read_local_key(source)
    except LocalCredentialError:
        return {'available': False}
    return {'available': True}


def secret_envelope(api_key: str) -> str:
    """Wrap the key in the canonical credential-secret envelope JSON."""
    return str(_rust_bridge.call('prov_secret_envelope', {'api_key': api_key}))


def cli_installed(source: LocalCredentialSource | None) -> bool:
    return bool(source and source.cli_command and shutil.which(source.cli_command[0]))


def kick_cli_login(source: LocalCredentialSource | None, timeout_s: float = LOGIN_LINK_WAIT_S) -> dict:
    if not cli_installed(source):
        return {'started': False, 'installed': False, 'login_url': ''}
    captured: list[str] = []

    def _run() -> None:
        try:
            proc = subprocess.Popen(
                list(source.cli_command), stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                stdin=subprocess.DEVNULL, text=True, start_new_session=True)
        except Exception:
            logger.warning('local credential login kick: failed to spawn %s',
                           source.cli_command[0], exc_info=True)
            return
        deadline = time.monotonic() + timeout_s
        try:
            assert proc.stdout is not None
            for line in proc.stdout:
                match = source.login_url_pattern.search(line or '') if source.login_url_pattern else None
                if match:
                    captured.append(match.group(0).rstrip())
                if time.monotonic() > deadline or captured:
                    break
        except Exception:
            logger.warning('local credential login kick: read failed', exc_info=True)

    worker = threading.Thread(target=_run, daemon=True)
    worker.start()
    worker.join(timeout_s + 2.0)
    return {'started': True, 'installed': True, 'login_url': captured[0] if captured else ''}


__all__ = [
    'LOCAL_CREDENTIAL_CONTRACT', 'LOCAL_CREDENTIAL_KIND', 'LocalCredentialError',
    'LocalCredentialSource', 'cli_installed', 'detect_local_key', 'kick_cli_login',
    'local_credential_source', 'read_local_key', 'secret_envelope',
]
