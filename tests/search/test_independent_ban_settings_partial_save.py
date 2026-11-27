"""Independent Settings partial-save regression: a legitimate ban must not vanish.

This is an audit-only executable reproduction, not a production fix. It uses a
scratch config root and a Quart application context; no network, credentials,
production state or real banned domain is involved. Pinned-main behavior is
intentionally asserted as a defect so the checkpoint remains reproducible.
"""
from __future__ import annotations

import asyncio
import json
import socket
from pathlib import Path

import pytest
from quart import Quart

pytestmark = pytest.mark.unit


def test_partial_search_save_drops_an_operator_ban_on_pinned_main(monkeypatch, tmp_path):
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
    from lib.config_dir import config_path
    from lib.search import saved_domain_lists, search_settings
    from lib.search.url_access import blocked_url_message

    store = Path(config_path('server_config.json'))
    store.parent.mkdir(parents=True, exist_ok=True)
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
    lib.SKIP_DOMAINS = saved_domain_lists.saved_skip_domains(saved)
    after = {
        'saved': saved.get('skip_domains'),
        'effective_bans': sorted(lib.SKIP_DOMAINS),
        'refuses': blocked_url_message(
            'https://good.example.test/private/doc') is not None,
    }

    # Known pinned-main defect reported to the coordinator. A correct owner fix
    # must preserve `skip_domains` here and make this assertion fail, so the
    # audit checkpoint is updated against the fixed pin in a separate review.
    assert after == {'saved': None, 'effective_bans': [], 'refuses': False}
