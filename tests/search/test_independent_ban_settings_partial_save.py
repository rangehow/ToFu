"""Independent Settings partial-save regression: a legitimate ban must not vanish.

This is an audit-only executable reproduction, not a production fix. It uses a
scratch config root and a Quart application context; no network, credentials,
production state or real banned domain is involved. The strict xfail states the
intended behavior, not the defect; use --runxfail to reproduce the red test on
pinned main. Earlier checkpoints retain the original observational evidence.
"""
from __future__ import annotations

import asyncio
import json
import socket
from pathlib import Path

import pytest
from quart import Quart

pytestmark = pytest.mark.unit


@pytest.mark.xfail(strict=True, reason='old pin loses an omitted operator-ban list')
def test_partial_search_save_preserves_an_operator_ban(monkeypatch, tmp_path):
    def no_net(*_a, **_k):
        raise AssertionError('this audit must not use a socket or DNS')
    monkeypatch.setattr(socket.socket, 'connect', no_net)
    monkeypatch.setattr(socket.socket, 'connect_ex', no_net)
    monkeypatch.setattr(socket, 'getaddrinfo', no_net)

    # runtime_path_policy reads TOFU_DATA_DIR once at import. Put this scratch
    # root in place before importing the application/config owners.
    monkeypatch.setenv('TOFU_DATA_DIR', str(tmp_path))
    monkeypatch.setenv('TOFU_PROJECT_PATH', str(tmp_path))
    monkeypatch.delenv('TOFU_PROJECT_ROOT', raising=False)

    import lib
    import routes.config as config_route
    from lib.search import saved_domain_lists, search_settings
    from lib.search.url_access import blocked_url_message

    store = tmp_path / 'isolated-config' / 'server_config.json'
    store.parent.mkdir(parents=True, exist_ok=True)
    monkeypatch.setattr(config_route, '_SERVER_CONFIG_PATH', str(store))
    monkeypatch.setattr(lib, '_SERVER_CONFIG_PATH', str(store))
    rule = 'good.example.test/private'
    store.write_text(json.dumps({'search': {
        'skip_domains': [rule],
        'skip_domains_schema': saved_domain_lists.SKIP_DOMAINS_SCHEMA,
    }}), encoding='utf-8')
    lib.reload_config()
    monkeypatch.setattr(search_settings, '_CONFIG_FILE', str(store))

    before = {
        'saved': json.loads(store.read_text())['search']['skip_domains'],
        'effective': search_settings.apply_updates({})['effective']['skip_domains'],
        'refuses': blocked_url_message(
            'https://good.example.test/private/doc') is not None,
    }
    assert before == {'saved': [rule], 'effective': [rule], 'refuses': True}

    # Isolate unrelated dispatcher/router side effects; exercise the real save
    # body and its real atomic persistence in a Quart application context.
    monkeypatch.setattr(lib, 'reload_config', lambda: None)

    async def save():
        app = Quart(__name__)
        async with app.app_context():
            response, status = config_route.apply_server_config(
                {'search': {'gateway': {'enabled': False}}})
            return response, status

    response, status = asyncio.run(save())
    assert status == 200

    saved = json.loads(store.read_text())['search']
    # Rebind as a fresh reader process would, then use the real URL hook.
    monkeypatch.setattr(lib, 'SKIP_DOMAINS', saved_domain_lists.saved_skip_domains(saved))
    after = {
        'saved': saved.get('skip_domains'),
        'effective_bans': sorted(lib.SKIP_DOMAINS),
        'refuses': blocked_url_message(
            'https://good.example.test/private/doc') is not None,
    }

    # Desired contract: omitted means preserve, [] means explicit clear.
    # Old pin incorrectly returns {None, [], False}; --runxfail reports red.
    assert after == {'saved': [rule], 'effective_bans': [rule], 'refuses': True}
