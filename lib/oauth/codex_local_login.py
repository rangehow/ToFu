"""Codex-managed login adapter, delegating file validation & JWT parsing to Rust."""
from __future__ import annotations

import os
from pathlib import Path
import time

from lib.oauth._rust_bridge import call as call_rust


def _read_file_login(*, expected_account_id: str = '', environment=None,
                     home: Path | None = None, command_settings=None,
                     command_verified: bool = False) -> dict:
    environment = os.environ if environment is None else environment
    return call_rust('codex_read_file_login', {
        'expected_account_id': str(expected_account_id or ''),
        'codex_home': environment.get('CODEX_HOME') or None,
        'home_dir': str(home or Path.home()),
        'command_settings': dict(command_settings) if command_settings else None,
        'command_verified': bool(command_verified),
        'expected_uid': None if os.name == 'nt' else os.getuid(),
        'is_windows': os.name == 'nt',
        'now': time.time(),
    }, sanitize=True)


def read_local_login(*, expected_account_id: str = '', environment=None,
                     home: Path | None = None, refresh: bool = False) -> dict:
    """Automatically follow the installed Codex command, not a guessed path."""
    from lib.oauth.codex_command_login import command_context, renew_command_login

    flight_started = time.monotonic()
    context = command_context(environment=environment, home=home, retry_failed=refresh,
                              flight_started=flight_started)
    if (issue := context.get('shared_login_issue')):
        if issue == 'codex_command_missing':
            return _read_file_login(expected_account_id=expected_account_id,
                                    environment=environment, home=home)
        return {'shared_login_issue': issue}
    root = Path(context['codex_home'])
    snapshot = _read_file_login(expected_account_id=expected_account_id,
                                environment={'CODEX_HOME': str(root)},
                                command_settings=context['settings'], command_verified=True)
    if refresh and snapshot.get('shared_login_issue') == 'codex_access_expired':
        renewed = renew_command_login(root, expected_account_id=snapshot['account_id'],
                                      settings=context['settings'], environment=environment,
                                      home=home, flight_started=flight_started)
        if renewed.get('shared_login_issue'):
            return {'shared_login_issue': renewed['shared_login_issue'],
                    'account_id': snapshot.get('account_id', '')}
        snapshot = _read_file_login(expected_account_id=expected_account_id or snapshot['account_id'],
                                    environment={'CODEX_HOME': str(root)},
                                    command_settings=renewed['settings'], command_verified=True)
    return snapshot
